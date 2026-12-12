//! WIC 后端：HEIF/AVIF 探测与缩放解码
//!
//! - JPEG 走 DCT 缩放（1/2ⁿ），解码成本随目标分辨率下降，这是「渐进式查看」的基础；
//! - HEIC/AVIF 没有 DCT：整帧解码后交给 `IWICBitmapScaler` 降采样，只省纹理与上传；
//! - 方向、色彩管理都不在这里处理，统一由 `mod.rs` 负责。WIC **不会**应用 HEIF 的
//!   `irot`/`imir`，方向必须从 `/heifProps/Orientation` 读出后再自己旋转。

use std::path::Path;

use image::metadata::Orientation;
use windows::Win32::Foundation::{GENERIC_READ, WINCODEC_ERR_COMPONENTNOTFOUND};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory2, GUID_WICPixelFormat32bppBGRA, IWICBitmapFrameDecode,
    IWICBitmapScaler, IWICBitmapSource, IWICBitmapSourceTransform, IWICFormatConverter,
    IWICImagingFactory, IWICPalette, WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant,
    WICBitmapPaletteTypeCustom, WICBitmapTransformRotate0, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::{VT_UI2, VT_UI4};
use windows::core::{HSTRING, Interface};

/// 解码结果：BGRA 像素 + 实际尺寸 + 后端名（日志用）
pub type Decoded = (Vec<u8>, u32, u32, &'static str);

/// 探测失败的原因
///
/// 缺编解码器要给出安装提示；其余情况回落到 `image` 的报错，
/// 因为「无法识别格式」对用户比一串 HRESULT 更有意义。
pub enum ProbeError {
    MissingCodec,
    Unavailable(String),
}

impl ProbeError {
    fn into_message(self) -> String {
        match self {
            Self::MissingCodec => "缺少系统编解码器".to_string(),
            Self::Unavailable(message) => message,
        }
    }
}

fn err(error: windows::core::Error) -> String {
    format!("WIC: {error}")
}

fn probe_error(error: windows::core::Error) -> ProbeError {
    if error.code() == WINCODEC_ERR_COMPONENTNOTFOUND {
        ProbeError::MissingCodec
    } else {
        ProbeError::Unavailable(err(error))
    }
}

/// 工厂 + 首帧；后续操作共用同一次 open
struct Frame {
    factory: IWICImagingFactory,
    frame: IWICBitmapFrameDecode,
}

fn open(path: &Path) -> Result<Frame, ProbeError> {
    crate::com::ensure().map_err(ProbeError::Unavailable)?;

    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory2, None, CLSCTX_INPROC_SERVER)
                .map_err(probe_error)?;
        let wide = HSTRING::from(path.to_string_lossy().as_ref());
        let decoder = factory
            .CreateDecoderFromFilename(&wide, None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .map_err(probe_error)?;
        let frame = decoder.GetFrame(0).map_err(probe_error)?;
        Ok(Frame { factory, frame })
    }
}

/// 只读容器信息拿存储尺寸与方向，不解码像素
///
/// HEIC 的方向以 `irot`/`imir` 为准并暴露为 `/heifProps/Orientation`，
/// EXIF 274 可能缺失或保持 1，因此先查 HEIF 属性再回退 EXIF。
pub fn probe(path: &Path) -> Result<((u32, u32), Orientation), ProbeError> {
    let opened = open(path)?;

    unsafe {
        let mut width = 0u32;
        let mut height = 0u32;
        opened
            .frame
            .GetSize(&mut width, &mut height)
            .map_err(probe_error)?;
        if width == 0 || height == 0 {
            return Err(ProbeError::Unavailable("WIC: 图片尺寸为 0".into()));
        }
        let orientation = read_orientation(&opened.frame).unwrap_or(Orientation::NoTransforms);
        Ok(((width, height), orientation))
    }
}

/// JPEG 的 DCT 缩放：解码器直接按 1/2ⁿ 出图
pub fn decode_dct(path: &Path, tw: u32, th: u32) -> Result<Decoded, String> {
    let opened = open(path).map_err(ProbeError::into_message)?;

    unsafe {
        // 只有实现 IWICBitmapSourceTransform 的格式才能 DCT 缩放；
        // 不支持的格式返回全尺寸会撑爆 gpui 的纹理上限，必须走 `image` 兜底
        let transform = opened
            .frame
            .cast::<IWICBitmapSourceTransform>()
            .map_err(|_| "WIC: 该格式不支持缩放解码".to_string())?;
        let (buffer, width, height) = copy_transformed(&transform, tw, th)?;
        Ok((buffer, width, height, "wic"))
    }
}

/// 无 DCT 的缩放：整帧解码 → 转 BGRA → `IWICBitmapScaler` 降采样
///
/// 解码成本与视口无关，收益只在纹理与上传；缩放器不支持放大，目标尺寸先夹到源尺寸。
pub fn decode_scaled(path: &Path, tw: u32, th: u32) -> Result<Decoded, String> {
    let opened = open(path).map_err(ProbeError::into_message)?;

    unsafe {
        // 部分格式（含 HEIF 扩展的某些版本）也实现了 transform，能用就不必走缩放器
        if let Ok(transform) = opened.frame.cast::<IWICBitmapSourceTransform>()
            && let Ok((buffer, width, height)) = copy_transformed(&transform, tw, th)
        {
            return Ok((buffer, width, height, "wic"));
        }

        let (buffer, width, height) = scale_frame(&opened.factory, &opened.frame, tw, th)?;
        Ok((buffer, width, height, "wic-scaler"))
    }
}

unsafe fn copy_transformed(
    transform: &IWICBitmapSourceTransform,
    tw: u32,
    th: u32,
) -> Result<(Vec<u8>, u32, u32), String> {
    unsafe {
        let mut width = tw.max(1);
        let mut height = th.max(1);
        let _ = transform.GetClosestSize(&mut width, &mut height);
        let stride = width * 4;
        let mut buffer = vec![0u8; (stride * height) as usize];
        transform
            .CopyPixels(
                std::ptr::null(),
                width,
                height,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapTransformRotate0,
                stride,
                &mut buffer,
            )
            .map_err(err)?;
        Ok((buffer, width, height))
    }
}

/// 把已解出的 BGRA 缓冲缩到目标尺寸，用 WIC 的 Fant 插值（质量优于一次双线性）
pub fn scale_bgra(
    buffer: &[u8],
    width: u32,
    height: u32,
    tw: u32,
    th: u32,
) -> Result<(Vec<u8>, u32, u32), String> {
    crate::com::ensure()?;

    unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory2, None, CLSCTX_INPROC_SERVER).map_err(err)?;
        let bitmap = factory
            .CreateBitmapFromMemory(
                width,
                height,
                &GUID_WICPixelFormat32bppBGRA,
                width * 4,
                buffer,
            )
            .map_err(err)?;
        let scaler: IWICBitmapScaler = factory.CreateBitmapScaler().map_err(err)?;
        let (target_w, target_h) = (tw.clamp(1, width), th.clamp(1, height));
        scaler
            .Initialize(&bitmap, target_w, target_h, WICBitmapInterpolationModeFant)
            .map_err(err)?;

        let stride = target_w * 4;
        let mut output = vec![0u8; (stride * target_h) as usize];
        scaler
            .CopyPixels(std::ptr::null(), stride, &mut output)
            .map_err(err)?;
        Ok((output, target_w, target_h))
    }
}

/// 取内嵌缩略图（相机 JPEG 一般在 APP1 里存了一张 120~160 px 的小图）
///
/// 只解这一张小图，几毫秒就能出结果；没有内嵌缩略图的文件返回 `None`。
/// 长边超过 `max_side` 时用缩放器等比缩小，避免把 1024 px 的缩略图整块上传。
pub fn thumbnail(path: &Path, max_side: u32) -> Option<(Vec<u8>, u32, u32)> {
    let opened = open(path).ok()?;

    unsafe {
        let thumbnail = opened.frame.GetThumbnail().ok()?;
        let mut width = 0u32;
        let mut height = 0u32;
        thumbnail.GetSize(&mut width, &mut height).ok()?;
        if width == 0 || height == 0 {
            return None;
        }

        let converter: IWICFormatConverter = opened.factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &thumbnail,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None::<&IWICPalette>,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;

        let scale = (max_side as f32 / width.max(height) as f32).min(1.0);
        let (tw, th) = (
            ((width as f32 * scale).round() as u32).max(1),
            ((height as f32 * scale).round() as u32).max(1),
        );
        let source: IWICBitmapSource = if (tw, th) == (width, height) {
            converter.cast().ok()?
        } else {
            let scaler: IWICBitmapScaler = opened.factory.CreateBitmapScaler().ok()?;
            scaler
                .Initialize(&converter, tw, th, WICBitmapInterpolationModeFant)
                .ok()?;
            scaler.cast().ok()?
        };

        let stride = tw * 4;
        let mut buffer = vec![0u8; (stride * th) as usize];
        source
            .CopyPixels(std::ptr::null(), stride, &mut buffer)
            .ok()?;
        Some((buffer, tw, th))
    }
}

unsafe fn scale_frame(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
    tw: u32,
    th: u32,
) -> Result<(Vec<u8>, u32, u32), String> {
    unsafe {
        let mut source_width = 0u32;
        let mut source_height = 0u32;
        frame
            .GetSize(&mut source_width, &mut source_height)
            .map_err(err)?;
        let width = tw.clamp(1, source_width.max(1));
        let height = th.clamp(1, source_height.max(1));

        // 先统一成 32bppBGRA 再缩放：HEIF 解码器可能给 24bppBGR / 10bit，
        // 直接按 BGRA CopyPixels 不保证成功
        let converter: IWICFormatConverter = factory.CreateFormatConverter().map_err(err)?;
        converter
            .Initialize(
                frame,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None::<&IWICPalette>,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(err)?;

        let source: IWICBitmapSource = if (width, height) == (source_width, source_height) {
            converter.cast().map_err(err)?
        } else {
            let scaler: IWICBitmapScaler = factory.CreateBitmapScaler().map_err(err)?;
            scaler
                .Initialize(&converter, width, height, WICBitmapInterpolationModeFant)
                .map_err(err)?;
            scaler.cast().map_err(err)?
        };

        let stride = width * 4;
        let mut buffer = vec![0u8; (stride * height) as usize];
        source
            .CopyPixels(std::ptr::null(), stride, &mut buffer)
            .map_err(err)?;
        Ok((buffer, width, height))
    }
}

unsafe fn read_orientation(frame: &IWICBitmapFrameDecode) -> Option<Orientation> {
    unsafe {
        let reader = frame.GetMetadataQueryReader().ok()?;
        // HEIF 属性优先：EXIF 274 可能与 irot 不一致（有些编码器两处都写）
        for name in ["/heifProps/Orientation", "/ifd/{ushort=274}"] {
            let name = HSTRING::from(name);
            let mut value = PROPVARIANT::default();
            if reader.GetMetadataByName(&name, &mut value).is_err() {
                continue;
            }
            if let Some(orientation) = prop_uint(&value).and_then(Orientation::from_exif) {
                return Some(orientation);
            }
        }
        None
    }
}

unsafe fn prop_uint(value: &PROPVARIANT) -> Option<u8> {
    unsafe {
        let inner = &value.Anonymous.Anonymous;
        match inner.vt {
            vt if vt == VT_UI2 => Some(inner.Anonymous.uiVal as u8),
            vt if vt == VT_UI4 => Some(inner.Anonymous.ulVal as u8),
            _ => None,
        }
    }
}
