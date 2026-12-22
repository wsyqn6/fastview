//! 简单打印：系统打印对话框 + GDI `StretchDIBits`，把当前图片等比居中打到一页
//!
//! 模态 `PrintDlgW` 跑在独立线程，不阻塞 gpui 主线程；像素直接复用当前上屏纹理
//! （已应用 EXIF 方向与用户旋转），不额外解码。

#[cfg(windows)]
pub fn print_image(
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    title: &str,
    hwnd: isize,
) -> Result<(), String> {
    if width == 0
        || height == 0
        || pixels.len()
            != (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4)
    {
        return Err("打印像素尺寸不匹配".into());
    }
    let title = title.to_string();
    std::thread::spawn(move || {
        if let Err(err) = print_on_thread(&pixels, width, height, &title, hwnd) {
            crate::spike_log!("[SPIKE] print failed: {err}");
        }
    });
    Ok(())
}

#[cfg(not(windows))]
pub fn print_image(
    _pixels: Vec<u8>,
    _width: u32,
    _height: u32,
    _title: &str,
    _hwnd: isize,
) -> Result<(), String> {
    Err("仅 Windows 支持打印".into())
}

#[cfg(windows)]
struct PrintResources(windows::Win32::UI::Controls::Dialogs::PRINTDLGW);

#[cfg(windows)]
impl Drop for PrintResources {
    fn drop(&mut self) {
        use windows::Win32::Foundation::GlobalFree;
        use windows::Win32::Graphics::Gdi::DeleteDC;

        unsafe {
            if !self.0.hDC.is_invalid() {
                let _ = DeleteDC(self.0.hDC);
            }
            if !self.0.hDevMode.is_invalid() {
                let _ = GlobalFree(Some(self.0.hDevMode));
            }
            if !self.0.hDevNames.is_invalid() {
                let _ = GlobalFree(Some(self.0.hDevNames));
            }
        }
    }
}

#[cfg(windows)]
fn print_on_thread(
    pixels: &[u8],
    width: u32,
    height: u32,
    title: &str,
    hwnd: isize,
) -> Result<(), String> {
    use std::ffi::c_void;
    use std::mem::size_of;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, SRCCOPY, StretchDIBits,
    };
    use windows::Win32::Storage::Xps::{DOCINFOW, EndDoc, EndPage, StartDocW, StartPage};
    use windows::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, PD_HIDEPRINTTOFILE, PD_RETURNDC, PD_USEDEVMODECOPIESANDCOLLATE,
        PRINTDLGW, PrintDlgW,
    };
    use windows::core::HSTRING;

    let mut dlg = PRINTDLGW {
        lStructSize: size_of::<PRINTDLGW>() as u32,
        hwndOwner: HWND(hwnd as *mut c_void),
        Flags: PD_RETURNDC | PD_USEDEVMODECOPIESANDCOLLATE | PD_HIDEPRINTTOFILE,
        ..Default::default()
    };
    unsafe {
        if !PrintDlgW(&mut dlg).as_bool() {
            // 用户点取消时 CommDlgExtendedError 为 0，不算错误
            return if CommDlgExtendedError().0 == 0 {
                Ok(())
            } else {
                Err("无法打开打印对话框".into())
            };
        }
    }
    let res = PrintResources(dlg);
    let hdc = res.0.hDC;
    if hdc.is_invalid() {
        return Err("无法获取打印机设备上下文".into());
    }

    let (x, y, dst_w, dst_h) = fit_page(hdc, width, height);
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // 负数表示自上而下的 DIB，与 BGRA 缓冲顺序一致
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let doc_name = HSTRING::from(title);
    let doc = DOCINFOW {
        cbSize: size_of::<DOCINFOW>() as i32,
        lpszDocName: windows::core::PCWSTR(doc_name.as_ptr()),
        ..Default::default()
    };

    unsafe {
        if StartDocW(hdc, &doc) <= 0 {
            return Err("开始打印任务失败".into());
        }
        let started = StartPage(hdc) > 0
            && StretchDIBits(
                hdc,
                x,
                y,
                dst_w,
                dst_h,
                0,
                0,
                width as i32,
                height as i32,
                Some(pixels.as_ptr().cast()),
                &bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            ) > 0
            && EndPage(hdc) > 0;
        let finished = EndDoc(hdc) > 0;
        if !started || !finished {
            return Err("打印失败，请检查打印机状态".into());
        }
    }
    Ok(())
}

/// 按可打印区域等比缩放并居中，四周留约半英寸边距
#[cfg(windows)]
fn fit_page(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    width: u32,
    height: u32,
) -> (i32, i32, i32, i32) {
    use windows::Win32::Graphics::Gdi::{GetDeviceCaps, HORZRES, LOGPIXELSX, LOGPIXELSY, VERTRES};

    unsafe {
        let horz = GetDeviceCaps(Some(hdc), HORZRES).max(1);
        let vert = GetDeviceCaps(Some(hdc), VERTRES).max(1);
        let dpi = GetDeviceCaps(Some(hdc), LOGPIXELSX).min(GetDeviceCaps(Some(hdc), LOGPIXELSY));
        let margin = (dpi / 2).clamp(24, horz / 8);
        let avail_w = (horz - 2 * margin).max(1) as f32;
        let avail_h = (vert - 2 * margin).max(1) as f32;
        let scale = (avail_w / width as f32).min(avail_h / height as f32);
        let dst_w = ((width as f32 * scale).round() as i32).max(1);
        let dst_h = ((height as f32 * scale).round() as i32).max(1);
        ((horz - dst_w) / 2, (vert - dst_h) / 2, dst_w, dst_h)
    }
}
