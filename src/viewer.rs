//! 图片解码与查看状态
//!
//! 解码走 `crate::image` 的分级管道：按当前需要的设备像素选档，不整图解码。
//! 分块渲染、缓存、翻页后续再补。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{Bounds, Pixels, Point, RenderImage, Size, point, px, size};

use crate::decode::{AnimationFrame, Preview, Rotation};

/// 缩放上下限（逻辑像素 / 图片逻辑像素）
const MIN_ZOOM: f32 = 0.02;
const MAX_ZOOM: f32 = 32.0;
/// 平移时至少保留这么多图片可见，避免拖丢
const KEEP_VISIBLE: f32 = 24.0;

/// 动图播放状态
///
/// 帧纹理不进图片缓存：它们每帧都要换，进缓存会一直触发淘汰；
/// 生命周期由 `LoadedImage` 独占，换图 / 旋转时统一 `drop_image` 回收。
pub struct Animation {
    pub frames: Vec<Arc<RenderImage>>,
    pub delays: Vec<Duration>,
    /// 当前帧下标；`LoadedImage.image` 始终等于 `frames[index]`
    pub index: usize,
}

/// 已上屏的图片
///
/// 纹理可能是低分辨率预览，`pixel_size` 始终是原始显示尺寸，
/// 因此布局与缩放百分比不受预览档位影响。
pub struct LoadedImage {
    pub path: PathBuf,
    pub image: Arc<RenderImage>,
    /// 解码时的元信息；动图不进缓存，旋转等操作靠它取尺寸与方案
    pub meta: crate::decode::ImageMeta,
    /// 显示尺寸（已应用 EXIF 方向与用户旋转，设备像素）
    pub pixel_size: (u32, u32),
    /// 纹理宽度（设备像素）；低于显示需求说明该补更清晰的一档
    pub tex_width: u32,
    /// 当前纹理的档位；占位缩略图不是档位（None 表示不参与换档，也不进缓存）
    pub tier: Option<crate::decode::Tier>,
    /// 当前纹理已应用的用户旋转（切图时重置）
    pub rotation: Rotation,
    /// 是否支持缩放解码；false 时纹理已是全尺寸，禁止补档
    pub scalable: bool,
    /// 动图播放状态；静态图为 `None`
    pub animation: Option<Animation>,
}

/// 换档决策：保持 / 换缓存里已有的纹理 / 解码一档
///
/// 决策本身是纯函数，调用方只负责把 `Present`、`Decode` 兑现成上屏或后台任务。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Hold,
    /// 目标档已在缓存（降档，或升档命中），零解码
    Present(crate::decode::Tier),
    /// 需要后台解出该档
    Decode(crate::decode::Tier),
}

impl LoadedImage {
    /// 图片的逻辑尺寸（扣掉 HiDPI 缩放比）
    pub fn logical_size(&self, scale_factor: f32) -> Size<Pixels> {
        size(
            px(self.pixel_size.0 as f32 / scale_factor),
            px(self.pixel_size.1 as f32 / scale_factor),
        )
    }

    pub fn file_name(&self) -> String {
        crate::folder::file_name(&self.path)
    }

    /// 覆盖 `need_px` 的最省档位（纹理最小、允许 7% 上采样）
    pub fn target(&self, need_px: u32) -> crate::decode::Tier {
        crate::decode::Tier::covering(&self.meta, self.rotation, need_px)
    }

    /// 换档决策（唯一入口）
    ///
    /// - 升档：当前档已覆盖不了需求（need 超出 7% 容差）；
    /// - 降档：当前纹理粗了一倍以上（`need × 2 ≤ 纹理宽`），且更粗的一档够用。
    ///
    /// 两个门限之间是死区：`[纹理宽 / 2, 纹理宽 × 1.07]`，边界不会来回切。
    /// 降档只在缓存命中时兑现，绝不解码。
    pub fn step(&self, need_px: u32) -> Step {
        // 占位缩略图、动图、非缩放格式一次到位，不参与换档
        let (Some(tier), true) = (self.tier, self.scalable) else {
            return Step::Hold;
        };
        let want = self.target(need_px);
        if want < tier {
            Step::Decode(want)
        } else if want > tier && need_px.saturating_mul(2) <= self.tex_width {
            Step::Present(want)
        } else {
            Step::Hold
        }
    }
}

/// 把解码结果转成可上屏、可缓存的纹理
pub fn texture(preview: Preview) -> Arc<RenderImage> {
    Arc::new(RenderImage::new(vec![image::Frame::new(preview.buffer)]))
}

/// 把动图帧转成纹理序列（首帧交给调用方上屏）
pub fn animation(frames: Vec<AnimationFrame>) -> Animation {
    let delays = frames.iter().map(|frame| frame.delay).collect();
    let frames = frames
        .into_iter()
        .map(|frame| Arc::new(RenderImage::new(vec![image::Frame::new(frame.buffer)])))
        .collect();
    Animation {
        frames,
        delays,
        index: 0,
    }
}

/// 复用已解码纹理的像素做 90° 旋转，省掉重新解码文件
///
/// 字节是 BGRA，但旋转只搬像素不动通道，借用 `RgbaImage` 即可。
/// `as_bytes()` 需拷贝一份（8MB 级），仍远快于整图解码。
pub fn rotate_texture(source: &RenderImage, clockwise: bool) -> Option<RenderImage> {
    let size = source.size(0);
    let (w, h) = (size.width.0.max(0) as u32, size.height.0.max(0) as u32);
    let bytes = source.as_bytes(0)?;
    let buffer = image::RgbaImage::from_raw(w, h, bytes.to_vec())?;
    let rotated = if clockwise {
        image::imageops::rotate90(&buffer)
    } else {
        image::imageops::rotate270(&buffer)
    };
    Some(RenderImage::new(vec![image::Frame::new(rotated)]))
}

/// 缩放方式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    /// 适应窗口，窗口变化时自动重算
    Fit,
    /// 100%（1 图片像素 = 1 设备像素）
    Original,
    /// 填满窗口
    Fill,
    /// 自由缩放（滚轮 / 快捷键）
    Manual,
}

/// 查看状态：缩放与平移
pub struct ViewState {
    pub mode: ViewMode,
    /// 仅 `Manual` 模式使用；其余模式由窗口与图片尺寸推导
    pub zoom: f32,
    /// 图片中心相对视口中心的偏移（逻辑像素）
    pub offset: Point<Pixels>,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            mode: ViewMode::Fit,
            zoom: 1.0,
            offset: point(px(0.0), px(0.0)),
        }
    }
}

impl ViewState {
    /// 当前生效的缩放比
    pub fn scale(&self, view: Size<Pixels>, base: Size<Pixels>) -> f32 {
        let base_w: f32 = base.width.into();
        let base_h: f32 = base.height.into();
        if base_w <= 0.0 || base_h <= 0.0 {
            return 1.0;
        }

        let view_w: f32 = view.width.into();
        let view_h: f32 = view.height.into();
        let fit = (view_w / base_w).min(view_h / base_h);

        match self.mode {
            // 适应只负责装下，不负责放大；放大交给「填充」
            ViewMode::Fit => fit.min(1.0),
            ViewMode::Fill => (view_w / base_w).max(view_h / base_h),
            ViewMode::Original => 1.0,
            ViewMode::Manual => self.zoom,
        }
    }

    /// 切换缩放方式并复位平移
    pub fn set_mode(&mut self, mode: ViewMode, view: Size<Pixels>, base: Size<Pixels>) {
        self.mode = mode;
        self.offset = point(px(0.0), px(0.0));
        if mode == ViewMode::Manual {
            self.zoom = self.scale(view, base);
        }
    }

    /// 以光标为锚点缩放
    pub fn zoom_at(
        &mut self,
        factor: f32,
        cursor: Point<Pixels>,
        view: Size<Pixels>,
        base: Size<Pixels>,
    ) {
        let old = self.scale(view, base);
        let new = (old * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        if (new - old).abs() < f32::EPSILON {
            return;
        }

        let view_w: f32 = view.width.into();
        let view_h: f32 = view.height.into();
        let cursor_x: f32 = cursor.x.into();
        let cursor_y: f32 = cursor.y.into();
        let cx = cursor_x - view_w / 2.0;
        let cy = cursor_y - view_h / 2.0;
        let ox: f32 = self.offset.x.into();
        let oy: f32 = self.offset.y.into();

        // 光标下的图片坐标在缩放前后保持不动
        let img_x = (cx - ox) / old;
        let img_y = (cy - oy) / old;

        self.zoom = new;
        self.mode = ViewMode::Manual;
        self.offset = point(px(cx - img_x * new), px(cy - img_y * new));
        self.clamp_offset(view, base);
    }

    /// 双击切换：「适应」⇄「100%」，以光标为锚点
    ///
    /// 小图在适应模式下本来就是 100%（`Fit` 不放大），此时改切「填充」，
    /// 保证双击总有可见反馈；放大状态一律回到适应。
    pub fn toggle_fit_original(
        &mut self,
        cursor: Point<Pixels>,
        view: Size<Pixels>,
        base: Size<Pixels>,
    ) {
        if self.mode != ViewMode::Fit {
            self.set_mode(ViewMode::Fit, view, base);
            return;
        }
        let old = self.scale(view, base);
        if old >= 1.0 - f32::EPSILON {
            self.set_mode(ViewMode::Fill, view, base);
            return;
        }
        // 光标下的图片点保持不动，直接放大到 1:1
        self.zoom_at(1.0 / old, cursor, view, base);
        // 图太大、1:1 触到缩放上限时留在 Manual，避免语义与实际比例不符
        if (self.zoom - 1.0).abs() <= 1e-3 {
            self.mode = ViewMode::Original;
        }
    }

    /// 把图片中的某个点移到视口中心（minimap 点击 / 拖动用）
    pub fn center_on(&mut self, target: Point<Pixels>, view: Size<Pixels>, base: Size<Pixels>) {
        let scale = self.scale(view, base);
        let base_w: f32 = base.width.into();
        let base_h: f32 = base.height.into();
        let x: f32 = target.x.into();
        let y: f32 = target.y.into();

        // image_bounds 原点 = view/2 - base*scale/2 + offset，
        // 让 target 落在视口中心时对 offset 求解即可。
        self.offset = point(
            px((base_w / 2.0 - x) * scale),
            px((base_h / 2.0 - y) * scale),
        );
        self.clamp_offset(view, base);
    }

    /// 平移
    pub fn pan(&mut self, delta: Point<Pixels>, view: Size<Pixels>, base: Size<Pixels>) {
        self.offset = point(self.offset.x + delta.x, self.offset.y + delta.y);
        self.clamp_offset(view, base);
    }

    /// 限制平移范围，保证图片不会完全拖出视口
    fn clamp_offset(&mut self, view: Size<Pixels>, base: Size<Pixels>) {
        let zoom = self.scale(view, base);
        let view_w: f32 = view.width.into();
        let view_h: f32 = view.height.into();
        let img_w: f32 = base.width.into();
        let img_h: f32 = base.height.into();
        let img_w = img_w * zoom;
        let img_h = img_h * zoom;

        let max_x = ((img_w - KEEP_VISIBLE) / 2.0).max(0.0);
        let max_y = ((img_h - KEEP_VISIBLE) / 2.0).max(0.0);
        // 图片比视口小时不许拖走，保持居中
        let max_x = if img_w <= view_w { 0.0 } else { max_x };
        let max_y = if img_h <= view_h { 0.0 } else { max_y };

        let x: f32 = self.offset.x.into();
        let y: f32 = self.offset.y.into();
        self.offset = point(px(x.clamp(-max_x, max_x)), px(y.clamp(-max_y, max_y)));
    }

    /// 图片在视口内的绘制区域（视口坐标）
    pub fn image_bounds(&self, view: Size<Pixels>, base: Size<Pixels>) -> Bounds<Pixels> {
        let zoom = self.scale(view, base);
        let img_w: f32 = base.width.into();
        let img_h: f32 = base.height.into();
        let img_w = img_w * zoom;
        let img_h = img_h * zoom;
        let view_w: f32 = view.width.into();
        let view_h: f32 = view.height.into();
        let ox: f32 = self.offset.x.into();
        let oy: f32 = self.offset.y.into();

        Bounds::new(
            point(
                px((view_w - img_w) / 2.0 + ox),
                px((view_h - img_h) / 2.0 + oy),
            ),
            size(px(img_w), px(img_h)),
        )
    }

    /// 显示百分比（100% = 1 图片像素对 1 设备像素）
    pub fn percent(&self, view: Size<Pixels>, base: Size<Pixels>) -> f32 {
        self.scale(view, base) * 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::{LoadedImage, Step, ViewMode, ViewState, point, px, size};

    /// 造一张已上屏的图：4000 宽的 JPEG，纹理宽度对应唯一档位
    fn loaded(tex_width: u32) -> LoadedImage {
        let side = tex_width.max(1);
        let buffer = image::RgbaImage::from_pixel(side, side, image::Rgba([0, 0, 0, 255]));
        let meta = crate::decode::ImageMeta {
            storage: (4000, 3000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: crate::decode::ScalePlan::Dct,
        };
        LoadedImage {
            path: std::path::PathBuf::from("a.jpg"),
            image: std::sync::Arc::new(gpui::RenderImage::new(vec![image::Frame::new(buffer)])),
            tier: Some(crate::decode::Tier::of_width(
                &meta,
                crate::decode::Rotation::None,
                tex_width,
            )),
            meta,
            pixel_size: (4000, 3000),
            tex_width,
            rotation: crate::decode::Rotation::None,
            scalable: true,
            animation: None,
        }
    }

    #[test]
    fn step_upgrades_past_tolerance() {
        // 1/4 档（1000px）覆盖到 1070：其间保持不动
        let image = loaded(1000);
        assert_eq!(image.target(1000).width(&image.meta, image.rotation), 1000);
        assert_eq!(image.step(1000), Step::Hold);
        assert_eq!(image.step(1070), Step::Hold);
        // 超过 7% 容差 → 解 1/2 档
        assert_eq!(image.step(1080), Step::Decode(image.target(1080)));
        assert_eq!(image.target(1080).width(&image.meta, image.rotation), 2000);
        // 已经 1/1：无论怎么放大都没有更大的档
        let full = loaded(4000);
        assert_eq!(full.step(4000), Step::Hold);
        assert_eq!(full.step(12000), Step::Hold);
    }

    #[test]
    fn step_downgrades_only_after_halving() {
        // 1/2 档（2000px）：需求降到 1000 才换回 1/4，中间 7% 是死区
        let image = loaded(2000);
        assert_eq!(image.step(2000), Step::Hold);
        assert_eq!(image.step(1070), Step::Hold);
        assert_eq!(image.step(1001), Step::Hold);
        assert_eq!(image.step(1000), Step::Present(image.target(1000)));
        // 降档目标就是覆盖需求的最省档（1/4 → 1000px）
        assert_eq!(image.target(1000).width(&image.meta, image.rotation), 1000);
    }

    #[test]
    fn step_ignores_placeholder_and_fixed_size() {
        // 占位缩略图（tier=None）不参与换档，等正式结果上屏
        let mut image = loaded(1000);
        image.tier = None;
        image.scalable = false;
        assert_eq!(image.step(4000), Step::Hold);
        // 非缩放格式（ICO 等）一次到底
        let mut image = loaded(1000);
        image.scalable = false;
        assert_eq!(image.step(4000), Step::Hold);
    }

    #[test]
    fn step_tolerates_tiny_size_mismatch() {
        // 解码器若少还几 px，不能因为「目标比当前大 1px」就反复重解
        let image = loaded(999);
        assert_eq!(image.step(1000), Step::Hold);
    }

    fn viewport() -> gpui::Size<gpui::Pixels> {
        size(px(400.0), px(400.0))
    }

    fn large_image() -> gpui::Size<gpui::Pixels> {
        size(px(1000.0), px(1000.0))
    }

    fn manual_zoom() -> ViewState {
        ViewState {
            mode: ViewMode::Manual,
            zoom: 2.0,
            ..ViewState::default()
        }
    }

    #[test]
    fn fit_never_upscales_small_image() {
        let view = ViewState::default();
        let small = size(px(100.0), px(100.0));
        assert_eq!(view.scale(viewport(), small), 1.0);
    }

    #[test]
    fn double_click_toggles_fit_and_original() {
        let mut view = ViewState::default();
        let vp = viewport();
        let img = large_image();
        // 适应：1000px 图装进 400px 视口
        assert!((view.scale(vp, img) - 0.4).abs() < 1e-4);

        // 双击右下角 → 100%，光标下的图片点保持不动
        view.toggle_fit_original(point(px(400.0), px(400.0)), vp, img);
        assert_eq!(view.mode, ViewMode::Original);
        assert!((view.scale(vp, img) - 1.0).abs() < 1e-4);
        let bounds = view.image_bounds(vp, img);
        let px_x: f32 = (point(px(400.0), px(400.0)).x - bounds.origin.x).into();
        assert!((px_x - 1000.0).abs() < 0.5, "光标应仍指向图片右边界");

        // 再双击 → 回到适应且复位平移
        view.toggle_fit_original(point(px(400.0), px(400.0)), vp, img);
        assert_eq!(view.mode, ViewMode::Fit);
        let (x, y): (f32, f32) = (view.offset.x.into(), view.offset.y.into());
        assert_eq!((x, y), (0.0, 0.0));
    }

    #[test]
    fn double_click_on_small_image_toggles_fill() {
        let mut view = ViewState::default();
        let small = size(px(100.0), px(100.0));
        // 小图适应后已是 100%，双击改为填充才有反馈
        assert_eq!(view.scale(viewport(), small), 1.0);

        view.toggle_fit_original(point(px(200.0), px(200.0)), viewport(), small);
        assert_eq!(view.mode, ViewMode::Fill);
        assert!((view.scale(viewport(), small) - 4.0).abs() < 1e-4);

        view.toggle_fit_original(point(px(200.0), px(200.0)), viewport(), small);
        assert_eq!(view.mode, ViewMode::Fit);
    }

    #[test]
    fn center_on_image_center_clears_offset() {
        let mut view = manual_zoom();
        view.center_on(point(px(500.0), px(500.0)), viewport(), large_image());
        let offset: f32 = view.offset.x.into();
        assert_eq!(offset, 0.0);
        let offset: f32 = view.offset.y.into();
        assert_eq!(offset, 0.0);
    }

    #[test]
    fn center_on_corner_is_clamped() {
        let mut view = manual_zoom();
        view.center_on(point(px(1000.0), px(1000.0)), viewport(), large_image());
        let x: f32 = view.offset.x.into();
        let y: f32 = view.offset.y.into();
        // 原始计算为 -1000，clamp 到 -988（KEEP_VISIBLE=24）
        assert_eq!((x, y), (-988.0, -988.0));
    }

    #[test]
    fn center_on_small_image_stays_centered() {
        let mut view = ViewState::default();
        let small = size(px(100.0), px(100.0));
        view.center_on(point(px(50.0), px(50.0)), viewport(), small);
        let x: f32 = view.offset.x.into();
        let y: f32 = view.offset.y.into();
        assert_eq!((x, y), (0.0, 0.0));
    }
}
