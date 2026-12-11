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
    /// 相对原始尺寸的分频（1/denom），用于判断是否需要补更清晰的一档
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

/// 选出仍能覆盖 `need_px` 的最大分频（分频越大解码越快）
///
/// 允许 7% 的插值放大：相邻档位的像素量差 4 倍，为几个百分点把整图
/// 解一遍不划算（实测 2160px 源、need 1149px 时，1/2 档插值放大仅 6.4%）。
pub fn pick_denom(width: u32, need_px: u32) -> u32 {
    const UPSAMPLE_TOLERANCE: f32 = 1.07;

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
    Ok(Preview {
        buffer,
        denom,
        backend,
    })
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
