//! 图像管道：探测 → 选档 → 缩放解码 → 方向归一
//!
//! 设计要点（详见 AGENTS.md「图像管道」）：
//! - 只按「当前需要的设备像素」解码，不整图解码；
//! - JPEG 走 WIC DCT 缩放，`image` 不能解的格式（HEIC/AVIF）走 WIC 缩放器，其余 `image` 兜底；
//! - EXIF 方向在解码后统一应用，避免各后端行为不一致。

mod fallback;
#[cfg(windows)]
mod wic;

use std::path::Path;

use image::metadata::Orientation;

/// WIC 支持的最大分频；JPEG 的 DCT 缩放只能是 1/2ⁿ
const MAX_DENOM: u32 = 8;
/// gpui atlas 单边上限，超过则纹理分配失败
const ATLAS_LIMIT: u32 = 16384;

/// 用户旋转（顺时针），在 EXIF 方向归一之后应用
///
/// 与 EXIF 分开：EXIF 是图片自带属性，用户旋转只是当前查看状态，
/// 因此旋转角要进缓存键，同一张图的不同角度各存一份纹理。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Rotation {
    #[default]
    None,
    Cw90,
    Cw180,
    Cw270,
}

impl Rotation {
    /// 是否交换宽高
    pub fn swaps_axes(self) -> bool {
        matches!(self, Self::Cw90 | Self::Cw270)
    }

    /// 一步旋转；`clockwise` 为 false 时逆时针
    pub fn step(self, clockwise: bool) -> Self {
        let turns = match self {
            Self::None => 0,
            Self::Cw90 => 1,
            Self::Cw180 => 2,
            Self::Cw270 => 3,
        };
        let turns = if clockwise { turns + 1 } else { turns + 3 } % 4;
        match turns {
            1 => Self::Cw90,
            2 => Self::Cw180,
            3 => Self::Cw270,
            _ => Self::None,
        }
    }
}

/// 解码策略：同时决定「选档依据」和「走哪条解码后端」
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalePlan {
    /// JPEG：解码器自带 DCT 缩放，档位越大解码越快
    Dct,
    /// WIC 能整帧解码但不能 DCT 缩放（HEIC/AVIF）：缩放只省纹理与上传
    WicScaler,
    /// 只能整图解码：档位仅受 atlas 上限约束
    Whole,
}

/// 图片元信息（尺寸为「存储尺寸」，未应用方向）
#[derive(Clone, Copy, Debug)]
pub struct ImageMeta {
    pub storage: (u32, u32),
    pub orientation: Orientation,
    /// 解码能力，决定档位与后端
    pub plan: ScalePlan,
}

impl ImageMeta {
    /// 应用方向后的显示尺寸
    pub fn display_size(&self) -> (u32, u32) {
        if swaps_axes(self.orientation) {
            (self.storage.1, self.storage.0)
        } else {
            self.storage
        }
    }

    /// 放大后能否补更清晰的档位
    ///
    /// `Whole` 已一次解到上限，再补只会重复整图解码；其余方案都能按 denom 重解。
    pub fn scalable(&self) -> bool {
        self.plan != ScalePlan::Whole
    }
}

/// 应用 EXIF 方向与用户旋转后的显示尺寸
pub fn display_size(meta: &ImageMeta, rotation: Rotation) -> (u32, u32) {
    let (width, height) = meta.display_size();
    if rotation.swaps_axes() {
        (height, width)
    } else {
        (width, height)
    }
}

/// 一张按需解码的预览图（BGRA，自上而下）
pub struct Preview {
    pub buffer: image::RgbaImage,
    /// 解码时用的 1/2ⁿ 档位；纹理实际尺寸会被缩到显示尺寸，见 `width()`
    pub denom: u32,
    pub backend: &'static str,
}

impl Preview {
    pub fn width(&self) -> u32 {
        self.buffer.width()
    }

    pub fn height(&self) -> u32 {
        self.buffer.height()
    }

    pub fn byte_len(&self) -> usize {
        self.buffer.as_raw().len()
    }
}

/// 只读文件头拿尺寸与方向，耗时在毫秒级
///
/// 先让 `image` 猜格式（快且能拿到 JPEG 方向）；它解不了的格式
/// （HEIC/HEIF/AVIF）再交给 WIC，并区分「缺系统编解码器」与「格式不认识」。
pub fn probe(path: &Path) -> Result<ImageMeta, String> {
    let image_err = match probe_image(path) {
        Ok(meta) => return Ok(meta),
        Err(err) => err,
    };

    #[cfg(windows)]
    match wic::probe(path) {
        Ok((storage, orientation)) => {
            return Ok(ImageMeta {
                storage,
                orientation,
                plan: ScalePlan::WicScaler,
            });
        }
        Err(wic::ProbeError::MissingCodec) => return Err(codec_hint(path)),
        // WIC 也打不开：保留 `image` 的报错，它更贴近用户实际格式
        Err(wic::ProbeError::Unavailable(_)) => {}
    }

    Err(image_err)
}

fn probe_image(path: &Path) -> Result<ImageMeta, String> {
    use image::ImageDecoder;

    let reader = image::ImageReader::open(path)
        .map_err(|err| format!("无法打开文件：{err}"))?
        .with_guessed_format()
        .map_err(|err| format!("无法识别格式：{err}"))?;
    // 只有 JPEG 的 WIC 后端能 DCT 缩放；其余格式全解码，选档无意义
    let plan = match reader.format() {
        Some(image::ImageFormat::Jpeg) => ScalePlan::Dct,
        _ => ScalePlan::Whole,
    };
    let mut decoder = reader
        .into_decoder()
        .map_err(|err| format!("解码器初始化失败：{err}"))?;

    let storage = decoder.dimensions();
    if storage.0 == 0 || storage.1 == 0 {
        return Err("图片尺寸为 0".into());
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    Ok(ImageMeta {
        storage,
        orientation,
        plan,
    })
}

/// 缺编解码器时给出可操作的提示，而不是笼统的「无法识别格式」
#[cfg(windows)]
fn codec_hint(path: &Path) -> String {
    let extension = path
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let package = match extension.as_str() {
        "heic" | "heif" => "HEIF 图像扩展",
        "avif" => "AV1 视频扩展",
        _ => "对应的系统编解码器",
    };
    format!("缺少系统编解码器，请安装「{package}」")
}

/// 允许的插值放大比例：相邻档位的像素量差 4 倍，为几个百分点把整图
/// 解一遍不划算（实测 2160px 源、need 1149px 时，1/2 档插值放大仅 6.4%）。
pub const UPSAMPLE_TOLERANCE: f32 = 1.07;

/// 选出仍能覆盖 `need_px` 的最大分频（分频越大解码越快）
pub fn pick_denom(width: u32, need_px: u32) -> u32 {
    let need = need_px.max(1) as f32;
    let mut denom = MAX_DENOM;
    while denom > 1 {
        if (width / denom) as f32 * UPSAMPLE_TOLERANCE >= need {
            return denom;
        }
        denom /= 2;
    }
    1
}

/// 目标纹理宽度：按 256 量化
///
/// 缩放与窗口拖动会让需求宽度每帧微变，量化后同一档不会被反复重解，
/// 代价是纹理最多多存 256 px（约 1.2 倍以内的过采样）。
pub fn target_width(need_px: u32, source_width: u32) -> u32 {
    need_px
        .max(1)
        .div_ceil(256)
        .saturating_mul(256)
        .min(source_width.max(1))
}

/// 过采样超过这个倍数才值得再缩一次（缩放器开销随目标尺寸增长）
const SHRINK_RATIO: f32 = 1.25;

/// 占位缩略图的上限长边：内嵌缩略图常见 120~160 px，个别文件会到 1024
pub const THUMB_SIDE: u32 = 512;

/// 取内嵌缩略图作为启动占位；没有内嵌缩略图（或解不出来）返回 `None`
///
/// 这个结果只用于「先出个画面」，不进缓存、不参与补档；方向要与正式解码一致，
/// 否则占位和真图会横竖颠倒。
pub fn thumbnail(path: &Path, meta: &ImageMeta, max_side: u32) -> Option<Preview> {
    #[cfg(windows)]
    {
        let (bgra, width, height) = wic::thumbnail(path, max_side)?;
        let buffer = image::RgbaImage::from_raw(width, height, bgra)?;
        Some(Preview {
            buffer: normalize(buffer, meta.orientation),
            denom: 1,
            backend: "thumb",
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (path, meta, max_side);
        None
    }
}

/// Fit 模式下图片显示宽度对应的设备像素
///
/// 选档必须以「图片在视口里的实际显示尺寸」为准：竖图在宽窗口、全屏、
/// 用户改过窗口比例时，显示宽度都远小于视口宽度，按视口宽度选档会白解
/// 一档甚至两档（实测 32MP 竖图全屏 1/1 = 147 MB，实际只需 1/2 = 35 MB）。
pub fn fit_need_px(
    meta: &ImageMeta,
    rotation: Rotation,
    viewport: (f32, f32),
    scale_factor: f32,
) -> u32 {
    let (width, height) = display_size(meta, rotation);
    let (view_w, view_h) = viewport;
    let scale = scale_factor.max(0.1);

    // 逻辑尺寸取整到 1 px 以上，避免极小图出现除零
    let base_w = (width as f32 / scale).max(1.0);
    let base_h = (height as f32 / scale).max(1.0);
    let fit = (view_w / base_w).min(view_h / base_h).min(1.0);
    (width as f32 * fit).round().max(1.0) as u32
}

/// 按显示宽度对应的源尺寸选档（EXIF 与用户旋转都可能交换宽高）
///
/// 能按视口缩放的方案（DCT / WIC 缩放器）优先贴合视口；
/// 两种方案都必须再叠加 atlas 上限，否则超长图会分配失败。
pub fn pick_denom_for(meta: &ImageMeta, rotation: Rotation, need_px: u32) -> u32 {
    let atlas = atlas_denom(meta.storage);
    match meta.plan {
        // 非缩放格式：档位只由 atlas 上限决定，与视口无关
        ScalePlan::Whole => atlas,
        ScalePlan::Dct | ScalePlan::WicScaler => {
            let swaps = swaps_axes(meta.orientation) ^ rotation.swaps_axes();
            let source_width = if swaps {
                meta.storage.1
            } else {
                meta.storage.0
            };
            pick_denom(source_width, need_px).max(atlas)
        }
    }
}

/// 单边不超过 gpui atlas 上限的最小 1/2ⁿ 分频
fn atlas_denom((w, h): (u32, u32)) -> u32 {
    let mut denom = 1;
    while w / denom > ATLAS_LIMIT || h / denom > ATLAS_LIMIT {
        denom *= 2;
    }
    denom
}

/// 按目标宽度解码一张预览
///
/// `need_px` 是希望覆盖的设备像素宽度；实际分辨率会吸附到 WIC 支持的分频。
pub fn load_preview(
    path: &Path,
    meta: &ImageMeta,
    need_px: u32,
    rotation: Rotation,
) -> Result<Preview, String> {
    let (sw, sh) = meta.storage;
    // 选档用原始需求（不量化）：量化会把临界档往上顶一档，白解一次
    let denom = pick_denom_for(meta, rotation, need_px);
    let tw = (sw / denom).max(1);
    let th = (sh / denom).max(1);

    // 按方案选后端：Whole 直接全解码，省掉一次注定失败的 COM 初始化
    #[cfg(windows)]
    let wic_result = match meta.plan {
        ScalePlan::Whole => None,
        ScalePlan::Dct => Some(wic::decode_dct(path, tw, th)),
        ScalePlan::WicScaler => Some(wic::decode_scaled(path, tw, th)),
    };
    #[cfg(not(windows))]
    let wic_result: Option<Result<wic::Decoded, String>> = None;

    let (bgra, width, height, backend) = match wic_result {
        Some(Ok(decoded)) => decoded,
        _ => {
            let (data, w, h) = fallback::decode_scaled(path, tw, th)?;
            (data, w, h, "image")
        }
    };

    let buffer = image::RgbaImage::from_raw(width, height, bgra)
        .ok_or_else(|| "像素缓冲尺寸不匹配".to_string())?;
    let buffer = normalize(buffer, meta.orientation);
    // 用户旋转在 EXIF 归一之后做；imageops 的 rotate90 是顺时针
    let buffer = match rotation {
        Rotation::None => buffer,
        Rotation::Cw90 => image::imageops::rotate90(&buffer),
        Rotation::Cw180 => image::imageops::rotate180(&buffer),
        Rotation::Cw270 => image::imageops::rotate270(&buffer),
    };
    // 1/2ⁿ 只能按「不小于显示尺寸」吸附，常留下 1.3~2.4 倍过采样；
    // 缩到显示尺寸后纹理与上传都按实际像素算，画质也优于 GPU 一次双线性降采样。
    let buffer = if meta.scalable() {
        shrink_to_need(buffer, need_px)
    } else {
        buffer
    };
    Ok(Preview {
        buffer,
        denom,
        backend,
    })
}

/// 过采样明显时缩到「256 对齐的需求宽度」；`Whole` 方案纹理只有一份，不再降采样
fn shrink_to_need(buffer: image::RgbaImage, need_px: u32) -> image::RgbaImage {
    let (width, height) = (buffer.width(), buffer.height());
    // 缓存键就是纹理宽度：缩到 256 对齐的宽度，窗口小幅变化才能复用同一张
    let need = target_width(need_px, width).max(1);
    if width as f32 <= need as f32 * SHRINK_RATIO {
        return buffer;
    }

    let target_h = ((need as f32 * height as f32 / width as f32).round() as u32).max(1);
    #[cfg(windows)]
    if let Ok((data, scaled_w, scaled_h)) =
        wic::scale_bgra(buffer.as_raw(), width, height, need, target_h)
        && let Some(scaled) = image::RgbaImage::from_raw(scaled_w, scaled_h, data)
    {
        return scaled;
    }

    // 非 Windows 或缩放失败：退回 image 的重采样（慢但结果正确）
    image::imageops::resize(
        &buffer,
        need,
        target_h,
        image::imageops::FilterType::Triangle,
    )
}

fn swaps_axes(orientation: Orientation) -> bool {
    matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    )
}

/// 按 EXIF 方向重排像素（BGRA 与 RGBA 通道顺序无关，可直接借用 imageops）
///
/// 5/7 的顺序与 `image` 的 `apply_orientation` 保持一致：**先旋转，再水平翻转**。
fn normalize(buffer: image::RgbaImage, orientation: Orientation) -> image::RgbaImage {
    use image::imageops;

    match orientation {
        Orientation::NoTransforms => buffer,
        Orientation::FlipHorizontal => imageops::flip_horizontal(&buffer),
        Orientation::Rotate180 => imageops::rotate180(&buffer),
        Orientation::FlipVertical => imageops::flip_vertical(&buffer),
        Orientation::Rotate90 => imageops::rotate90(&buffer),
        Orientation::Rotate270 => imageops::rotate270(&buffer),
        Orientation::Rotate90FlipH => imageops::flip_horizontal(&imageops::rotate90(&buffer)),
        Orientation::Rotate270FlipH => imageops::flip_horizontal(&imageops::rotate270(&buffer)),
    }
}

#[cfg(test)]
mod tests {
    use super::{ImageMeta, Rotation, ScalePlan, pick_denom, pick_denom_for};

    #[test]
    fn picks_largest_denom_covering_viewport() {
        assert_eq!(pick_denom(8000, 1440), 4);
        assert_eq!(pick_denom(3840, 1440), 2);
        assert_eq!(pick_denom(4000, 1440), 2);
    }

    #[test]
    fn tolerance_avoids_denom_jump() {
        // 实测：1928px 需求只比 1/2 档的 1920 多 8px，不值得为此解全图
        assert_eq!(pick_denom(3840, 1928), 2);
        // 旋转 90° 后源宽 2160，need 1149：1/2 档放大 6.4%，落在 7% 容差内
        assert_eq!(pick_denom(2160, 1149), 2);
        // 超出 7% 容差则必须升档
        assert_eq!(pick_denom(3840, 2100), 1);
        assert_eq!(pick_denom(2160, 1200), 1);
    }

    #[test]
    fn full_size_when_zoomed_in() {
        assert_eq!(pick_denom(3840, 3840), 1);
        assert_eq!(pick_denom(3840, 9999), 1);
    }

    #[test]
    fn rotation_cycles_both_ways() {
        assert_eq!(Rotation::None.step(true), Rotation::Cw90);
        assert_eq!(Rotation::Cw90.step(true), Rotation::Cw180);
        assert_eq!(Rotation::Cw180.step(true), Rotation::Cw270);
        assert_eq!(Rotation::Cw270.step(true), Rotation::None);
        assert_eq!(Rotation::None.step(false), Rotation::Cw270);
        assert_eq!(Rotation::Cw270.step(false), Rotation::Cw180);
    }

    #[test]
    fn quarter_turn_swaps_axes() {
        assert!(!Rotation::None.swaps_axes());
        assert!(Rotation::Cw90.swaps_axes());
        assert!(!Rotation::Cw180.swaps_axes());
        assert!(Rotation::Cw270.swaps_axes());
    }

    #[test]
    fn quarter_turn_picks_denom_by_source_height() {
        let meta = ImageMeta {
            storage: (4000, 2000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::Dct,
        };
        assert_eq!(pick_denom_for(&meta, Rotation::None, 1000), 4);
        assert_eq!(pick_denom_for(&meta, Rotation::Cw90, 1000), 2);
    }

    #[test]
    fn whole_plan_always_full_size() {
        let meta = ImageMeta {
            storage: (3840, 2160),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::Whole,
        };
        // 非缩放格式：视口多小都全解码，不触发多级补档
        assert!(!meta.scalable());
        assert_eq!(pick_denom_for(&meta, Rotation::None, 200), 1);
        assert_eq!(pick_denom_for(&meta, Rotation::Cw90, 4000), 1);
    }

    #[test]
    fn whole_plan_capped_by_atlas() {
        let meta = ImageMeta {
            storage: (20000, 2000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::Whole,
        };
        // 20000 超过 atlas 上限，必须降到 1/2 才能上传
        assert_eq!(pick_denom_for(&meta, Rotation::None, 200), 2);
    }

    #[test]
    fn wic_scaler_fits_viewport_but_respects_atlas() {
        let meta = ImageMeta {
            storage: (4000, 3000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::WicScaler,
        };
        // 缩放器只省纹理：视口小就选大 denom，放大后可再补档
        assert!(meta.scalable());
        assert_eq!(pick_denom_for(&meta, Rotation::None, 1000), 4);

        // 超长图放大到原始尺寸时，atlas 上限仍把 denom 抬到 2
        let panorama = ImageMeta {
            storage: (20000, 2000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::WicScaler,
        };
        assert_eq!(pick_denom_for(&panorama, Rotation::None, 20000), 2);
        // 视口更小时继续降档，不受 atlas 限制
        assert_eq!(pick_denom_for(&panorama, Rotation::None, 200), 8);
    }

    #[test]
    fn dct_plan_still_capped_by_atlas() {
        let meta = ImageMeta {
            storage: (20000, 2000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::Dct,
        };
        assert_eq!(pick_denom_for(&meta, Rotation::None, 20000), 2);
    }

    #[test]
    fn fit_need_follows_displayed_size() {
        use super::{ImageMeta, ScalePlan, fit_need_px};
        use image::metadata::Orientation;

        let portrait = ImageMeta {
            storage: (5256, 7008),
            orientation: Orientation::NoTransforms,
            plan: ScalePlan::Dct,
        };
        // 宽窗口：竖图被高度约束，需求宽度只有 480，按视口宽 975 选档会白解两档
        assert_eq!(
            fit_need_px(&portrait, Rotation::None, (975.0, 640.0), 1.0),
            480
        );
        // 高窗口：竖图铺满高度
        assert_eq!(
            fit_need_px(&portrait, Rotation::None, (975.0, 1600.0), 1.0),
            975
        );

        // 横图在宽窗口铺满宽度
        let landscape = ImageMeta {
            storage: (7008, 4672),
            ..portrait
        };
        assert_eq!(
            fit_need_px(&landscape, Rotation::None, (1440.0, 1200.0), 1.0),
            1440
        );
        // HiDPI 按物理像素算
        assert_eq!(
            fit_need_px(&landscape, Rotation::None, (960.0, 640.0), 1.5),
            1440
        );
        // 小图不放大
        let small = ImageMeta {
            storage: (100, 80),
            ..portrait
        };
        assert_eq!(
            fit_need_px(&small, Rotation::None, (1440.0, 900.0), 1.0),
            100
        );
    }

    #[test]
    fn target_width_quantizes_up_and_clamps() {
        use super::target_width;

        assert_eq!(target_width(1440, 7008), 1536);
        assert_eq!(target_width(1281, 7008), 1536);
        assert_eq!(target_width(7007, 7008), 7008);
        assert_eq!(target_width(9999, 5256), 5256);
        // 小图不能被量化放大到 256
        assert_eq!(target_width(100, 32), 32);
    }

    #[test]
    fn preview_is_shrunk_to_target_width() {
        let dir = crate::test_util::TempDir::new("shrink");
        let path = dir.path().join("wide.jpg");
        image::RgbImage::from_pixel(2000, 1200, image::Rgb([10, 20, 30]))
            .save(&path)
            .expect("写出 JPEG");

        let meta = super::probe(&path).expect("探测");
        // 需要 700：1/2 档 1000 px 过采样 1.43 倍，缩到 256 对齐的 768
        let preview = super::load_preview(&path, &meta, 700, Rotation::None).expect("解码");
        assert_eq!(preview.denom, 2);
        assert_eq!((preview.width(), preview.height()), (768, 461));

        // 需要 300：1/4 档 500 px 已是能覆盖的最小档，量化目标 512 反而要放大，保持原样
        let preview = super::load_preview(&path, &meta, 300, Rotation::None).expect("解码");
        assert_eq!(preview.denom, 4);
        assert_eq!((preview.width(), preview.height()), (500, 300));
    }

    #[test]
    fn thumbnail_missing_returns_none() {
        let dir = crate::test_util::TempDir::new("thumb");
        let path = dir.path().join("plain.jpg");
        // image 写出的 JPEG 没有 APP1 缩略图，正好验证「没有就跳过」
        image::RgbImage::from_pixel(320, 200, image::Rgb([7, 8, 9]))
            .save(&path)
            .expect("写出 JPEG");

        let meta = super::probe(&path).expect("探测");
        assert!(super::thumbnail(&path, &meta, super::THUMB_SIDE).is_none());
    }

    #[test]
    fn ico_is_probed_and_decoded_by_image() {
        let dir = crate::test_util::TempDir::new("ico");
        let png = dir.path().join("payload.png");
        image::RgbaImage::from_pixel(32, 16, image::Rgba([200, 30, 40, 255]))
            .save(&png)
            .expect("写出 PNG 载荷");
        let payload = std::fs::read(&png).expect("读取 PNG 载荷");

        // 单条目 ICO：6 字节目录头 + 16 字节目录项 + PNG 载荷
        let mut ico = Vec::with_capacity(22 + payload.len());
        ico.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
        ico.extend_from_slice(&[32, 16, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        ico.extend_from_slice(&22u32.to_le_bytes());
        ico.extend_from_slice(&payload);

        let path = dir.path().join("icon.ico");
        std::fs::write(&path, ico).expect("写出 ICO");

        let meta = super::probe(&path).expect("探测 ICO");
        assert_eq!(meta.storage, (32, 16));
        assert_eq!(meta.plan, ScalePlan::Whole);

        let preview = super::load_preview(&path, &meta, 32, Rotation::None).expect("解码 ICO");
        assert_eq!((preview.width(), preview.height()), (32, 16));
    }
}
