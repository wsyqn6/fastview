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
use std::time::Duration;

use image::AnimationDecoder;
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
///
/// 纹理就是该档位的完整像素：尺寸由 `level` 唯一确定，不再按显示需求二次缩图，
/// 因此「同一 need → 同一张纹理」，缓存与补档都不会在宽度上抖动。
/// 解码档位：纹理宽度恒为「显示宽 / 2ⁿ」
///
/// 档位由 WIC 的 DCT 缩放能力决定（JPEG 只能 1/2ⁿ 解码），是纹理分辨率的
/// 最小粒度。`n` 越大纹理越小；下界由 atlas 单边上限决定（超长图档位更粗）。
/// 同一 need 永远对应唯一档位，因此它同时也是缓存键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tier(pub u32);

impl Tier {
    /// 能覆盖 `need_px` 的最大档位（纹理最小，允许 7% 上采样）
    pub fn covering(meta: &ImageMeta, rotation: Rotation, need_px: u32) -> Self {
        Self(pick_level_for(meta, rotation, need_px))
    }

    /// 该档位的纹理宽度（显示宽 / 2ⁿ，至少 1 px）
    pub fn width(self, meta: &ImageMeta, rotation: Rotation) -> u32 {
        let (width, _) = display_size(meta, rotation);
        (width / self.0.max(1)).max(1)
    }

    /// 更清晰一档（n 减半，最小 1）
    pub fn clearer(self) -> Self {
        Self((self.0 / 2).max(1))
    }
}

pub struct Preview {
    pub buffer: image::RgbaImage,
    /// 该纹理对应的档位（缓存键与补档判据都用它）
    pub tier: Tier,
    pub backend: &'static str,
}

/// 动图一帧：已交换成 BGRA，可直接进纹理
pub struct AnimationFrame {
    pub buffer: image::RgbaImage,
    pub delay: Duration,
}

/// 低于这个延时的帧按 100 ms 处理（GIF 里常见 0~10 ms 的坏帧）
const MIN_FRAME_DELAY_MS: u32 = 20;
const DEFAULT_FRAME_DELAY: Duration = Duration::from_millis(100);
/// 帧数与总字节上限：超出的截断成短循环，避免超大 GIF 吃掉整块内存
const MAX_ANIM_FRAMES: usize = 240;
const MAX_ANIM_BYTES: usize = 48 * 1024 * 1024;

/// 该文件是否可能有多帧（目前只认 GIF）
pub fn is_animated(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
}

/// 解出全部帧并缩到显示宽度；单帧图或解不出来时返回 `None`，按静态图处理
pub fn animation(path: &Path, need_px: u32) -> Option<Vec<AnimationFrame>> {
    let file = std::fs::File::open(path).ok()?;
    let decoder = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file)).ok()?;

    let mut frames = Vec::new();
    let mut bytes = 0usize;
    for frame in decoder.into_frames() {
        let Ok(frame) = frame else {
            break;
        };
        let delay = frame_delay(frame.delay());
        let mut buffer = frame.into_buffer();
        // gpui 的 RenderImage 吃 BGRA
        for pixel in buffer.as_mut().as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let buffer = shrink_frame(buffer, need_px);
        bytes += buffer.as_raw().len();
        frames.push(AnimationFrame { buffer, delay });
        if frames.len() >= MAX_ANIM_FRAMES || bytes >= MAX_ANIM_BYTES {
            break;
        }
    }
    (frames.len() >= 2).then_some(frames)
}

/// GIF 延时以 10 ms 为单位；0 与极小值按 100 ms 兜底，否则动画会闪成一片
fn frame_delay(delay: image::Delay) -> Duration {
    let (num, den) = delay.numer_denom_ms();
    if den == 0 {
        return DEFAULT_FRAME_DELAY;
    }
    let ms = num / den;
    if ms < MIN_FRAME_DELAY_MS {
        DEFAULT_FRAME_DELAY
    } else {
        Duration::from_millis(ms as u64)
    }
}

/// 帧宽超过需求 25% 以上时用 WIC 缩放；GIF 帧通常够小，只有大尺寸才走这里
fn shrink_frame(buffer: image::RgbaImage, need_px: u32) -> image::RgbaImage {
    let (width, height) = (buffer.width(), buffer.height());
    let target = target_width(need_px, width);
    if target >= width || (width as f32) <= target as f32 * SHRINK_RATIO {
        return buffer;
    }
    let th = ((height as f64 * target as f64 / width as f64).round() as u32).max(1);
    #[cfg(windows)]
    if let Ok((data, w, h)) = wic::scale_bgra(buffer.as_raw(), width, height, target, th)
        && let Some(out) = image::RgbaImage::from_raw(w, h, data)
    {
        return out;
    }
    buffer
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

/// 选出仍能覆盖 `need_px` 的最大分频（1/2ⁿ，不设上限）
///
/// 与 `MAX_DENOM` 无关：超过 1/8 的档位由解码后再缩图得到（见 `load_preview`），
/// 这样「需求 → 档位」是一个纯函数，纹理宽度只可能是原图宽的 1/2ⁿ。
pub fn pick_level(width: u32, need_px: u32) -> u32 {
    let need = need_px.max(1) as f32;
    let width = width.max(1);
    let mut level = 1u32;
    while level < width {
        let next = level * 2;
        let next_width = width / next;
        if next_width == 0 || (next_width as f32) * UPSAMPLE_TOLERANCE < need {
            break;
        }
        level = next;
    }
    level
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
            tier: Tier(level_of(meta, Rotation::None, width)),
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
/// 能按视口缩放的方案（DCT / WIC 缩放器）优先贴合需求；
/// 两种方案都必须再叠加 atlas 上限，否则超长图会分配失败。
pub fn pick_level_for(meta: &ImageMeta, rotation: Rotation, need_px: u32) -> u32 {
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
            pick_level(source_width, need_px).max(atlas)
        }
    }
}

/// `need_px` 对应的目标纹理宽度（原图宽 / 档位）
///
/// 补档与「是否需要补档」都用它比较，保证两边口径完全一致。
pub fn level_width(meta: &ImageMeta, rotation: Rotation, need_px: u32) -> u32 {
    Tier::covering(meta, rotation, need_px).width(meta, rotation)
}

/// 反推一张纹理宽度属于哪个档位（缓存键用）
///
/// 纹理宽度恒为「原图宽 / 1/2ⁿ」，反推是精确的；占位缩略图这类非档位宽度
/// 会落进最近的档位，但它不参与补档，不会造成误判。
pub fn level_of(meta: &ImageMeta, rotation: Rotation, tex_width: u32) -> u32 {
    let (width, _) = display_size(meta, rotation);
    pick_level(width, tex_width.max(1))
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
/// `need_px` 是希望覆盖的设备像素宽度；实际纹理尺寸吸附到 1/2ⁿ 档位，
/// 只有超长图被 atlas 顶到 1/8 之后还有更小需求时，才在解码后再缩图。
pub fn load_preview(
    path: &Path,
    meta: &ImageMeta,
    tier: Tier,
    rotation: Rotation,
) -> Result<Preview, String> {
    let (sw, sh) = meta.storage;
    let level = tier.0.max(1);
    // WIC 的 DCT 缩放最多 1/8，更小的档位由缩图补上
    let decode_level = level.min(MAX_DENOM);
    let tw = (sw / decode_level).max(1);
    let th = (sh / decode_level).max(1);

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
    let buffer = if level > decode_level {
        shrink_by(buffer, level / decode_level)
    } else {
        buffer
    };
    Ok(Preview {
        buffer,
        tier,
        backend,
    })
}

/// 按整数倍缩小（只在 atlas 顶住档位、需求仍更小时用）
fn shrink_by(buffer: image::RgbaImage, factor: u32) -> image::RgbaImage {
    let (width, height) = (buffer.width(), buffer.height());
    let factor = factor.max(1);
    let target_w = (width / factor).max(1);
    let target_h = (height / factor).max(1);
    if target_w >= width || target_h >= height {
        return buffer;
    }

    #[cfg(windows)]
    if let Ok((data, scaled_w, scaled_h)) =
        wic::scale_bgra(buffer.as_raw(), width, height, target_w, target_h)
        && let Some(scaled) = image::RgbaImage::from_raw(scaled_w, scaled_h, data)
    {
        return scaled;
    }

    // 非 Windows 或缩放失败：退回 image 的重采样（慢但结果正确）
    image::imageops::resize(
        &buffer,
        target_w,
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
    use super::{ImageMeta, Rotation, ScalePlan, level_width, pick_level, pick_level_for};

    #[test]
    fn picks_largest_level_covering_viewport() {
        assert_eq!(pick_level(8000, 1440), 4);
        assert_eq!(pick_level(3840, 1440), 2);
        assert_eq!(pick_level(4000, 1440), 2);
    }

    #[test]
    fn tolerance_avoids_level_jump() {
        // 实测：1928px 需求只比 1/2 档的 1920 多 8px，不值得为此解全图
        assert_eq!(pick_level(3840, 1928), 2);
        // 旋转 90° 后源宽 2160，need 1149：1/2 档放大 6.4%，落在 7% 容差内
        assert_eq!(pick_level(2160, 1149), 2);
        // 超出 7% 容差则必须升档
        assert_eq!(pick_level(3840, 2100), 1);
        assert_eq!(pick_level(2160, 1200), 1);
    }

    #[test]
    fn full_size_when_zoomed_in() {
        assert_eq!(pick_level(3840, 3840), 1);
        assert_eq!(pick_level(3840, 9999), 1);
    }

    #[test]
    fn small_need_drops_below_eighth() {
        // 需求极小时档位继续翻倍（解码端仍只到 1/8，剩下的靠缩图）
        assert_eq!(pick_level(20000, 300), 64);
        assert_eq!(
            level_width(&panorama(20000, 2000), Rotation::None, 300),
            312
        );
    }

    fn panorama(width: u32, height: u32) -> ImageMeta {
        ImageMeta {
            storage: (width, height),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::Dct,
        }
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
        assert_eq!(pick_level_for(&meta, Rotation::None, 1000), 4);
        assert_eq!(pick_level_for(&meta, Rotation::Cw90, 1000), 2);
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
        assert_eq!(pick_level_for(&meta, Rotation::None, 200), 1);
        assert_eq!(pick_level_for(&meta, Rotation::Cw90, 4000), 1);
    }

    #[test]
    fn whole_plan_capped_by_atlas() {
        let meta = ImageMeta {
            storage: (20000, 2000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::Whole,
        };
        // 20000 超过 atlas 上限，必须降到 1/2 才能上传
        assert_eq!(pick_level_for(&meta, Rotation::None, 200), 2);
    }

    #[test]
    fn wic_scaler_fits_viewport_but_respects_atlas() {
        let meta = ImageMeta {
            storage: (4000, 3000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::WicScaler,
        };
        // 缩放器只省纹理：视口小就选大档位，放大后可再补档
        assert!(meta.scalable());
        assert_eq!(pick_level_for(&meta, Rotation::None, 1000), 4);

        // 超长图放大到原始尺寸时，atlas 上限仍把档位抬到 2
        let panorama = ImageMeta {
            storage: (20000, 2000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::WicScaler,
        };
        assert_eq!(pick_level_for(&panorama, Rotation::None, 20000), 2);
        // 视口更小时继续降档，不受 atlas 限制（1/8 之后由缩图补）
        assert_eq!(pick_level_for(&panorama, Rotation::None, 200), 64);
    }

    #[test]
    fn dct_plan_still_capped_by_atlas() {
        let meta = ImageMeta {
            storage: (20000, 2000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::Dct,
        };
        assert_eq!(pick_level_for(&meta, Rotation::None, 20000), 2);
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
    fn preview_is_exact_level_texture() {
        let dir = crate::test_util::TempDir::new("level");
        let path = dir.path().join("wide.jpg");
        image::RgbImage::from_pixel(2000, 1200, image::Rgb([10, 20, 30]))
            .save(&path)
            .expect("写出 JPEG");

        let meta = super::probe(&path).expect("探测");
        // 需要 700：1/2 档 1000 px 覆盖需求，纹理就是该档位本身，不做二次缩图
        let tier = super::Tier::covering(&meta, Rotation::None, 700);
        let preview = super::load_preview(&path, &meta, tier, Rotation::None).expect("解码");
        assert_eq!(preview.tier.0, 2);
        assert_eq!((preview.width(), preview.height()), (1000, 600));

        // 需要 300：1/4 档 500 px 覆盖需求
        let tier = super::Tier::covering(&meta, Rotation::None, 300);
        let preview = super::load_preview(&path, &meta, tier, Rotation::None).expect("解码");
        assert_eq!(preview.tier.0, 4);
        assert_eq!((preview.width(), preview.height()), (500, 300));

        // 同一个需要解两次必须得到同一尺寸纹理（缓存键因此确定）
        let tier = super::Tier::covering(&meta, Rotation::None, 700);
        let again = super::load_preview(&path, &meta, tier, Rotation::None).expect("解码");
        assert_eq!((again.width(), again.height()), (1000, 600));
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

    /// 用 image 自带的 GIF 编码器造样本，验证帧解析与通道交换
    fn write_gif(path: &std::path::Path, frames: usize, delay_ms: u32) {
        let file = std::fs::File::create(path).expect("创建 GIF");
        let mut encoder = image::codecs::gif::GifEncoder::new(std::io::BufWriter::new(file));
        encoder
            .set_repeat(image::codecs::gif::Repeat::Infinite)
            .expect("设置循环");
        for i in 0..frames {
            let pixel = image::Rgba([(i * 40) as u8, 10, 20, 255]);
            let buffer = image::RgbaImage::from_pixel(32, 24, pixel);
            encoder
                .encode_frame(image::Frame::from_parts(
                    buffer,
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(delay_ms, 1),
                ))
                .expect("写入帧");
        }
    }

    #[test]
    fn animated_gif_becomes_frames() {
        let dir = crate::test_util::TempDir::new("gif");
        let path = dir.path().join("anim.gif");
        write_gif(&path, 3, 50);

        assert!(super::is_animated(&path));
        let frames = super::animation(&path, 100).expect("应识别为动图");
        assert_eq!(frames.len(), 3);
        assert_eq!(
            (frames[0].buffer.width(), frames[0].buffer.height()),
            (32, 24)
        );
        assert_eq!(frames[0].delay, std::time::Duration::from_millis(50));
        // 帧颜色是 RGBA，进纹理前必须换成 BGRA
        assert_eq!(frames[1].buffer.get_pixel(0, 0).0, [20, 10, 40, 255]);
    }

    #[test]
    fn single_frame_gif_stays_static() {
        let dir = crate::test_util::TempDir::new("gif1");
        let path = dir.path().join("still.gif");
        write_gif(&path, 1, 50);
        assert!(super::animation(&path, 100).is_none());
    }

    #[test]
    fn tiny_delays_fall_back_to_default() {
        use std::time::Duration;
        // 0 与 10 ms 的帧按 100 ms 显示，否则动画会闪成一片
        assert_eq!(
            super::frame_delay(image::Delay::from_numer_denom_ms(0, 1)),
            Duration::from_millis(100)
        );
        assert_eq!(
            super::frame_delay(image::Delay::from_numer_denom_ms(10, 1)),
            Duration::from_millis(100)
        );
        assert_eq!(
            super::frame_delay(image::Delay::from_numer_denom_ms(30, 1)),
            Duration::from_millis(30)
        );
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

        let tier = super::Tier::covering(&meta, Rotation::None, 32);
        let preview = super::load_preview(&path, &meta, tier, Rotation::None).expect("解码 ICO");
        assert_eq!((preview.width(), preview.height()), (32, 16));
    }
}
