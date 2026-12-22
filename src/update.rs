//! 更新检测：WinHTTP 拉取 GitHub 最新 release，只提示不自动下载
//!
//! 全程后台执行且带短超时，离线或网络不通时静默失败，不影响看图。

use serde_json::Value;

/// 发布页地址（无新版本或检查失败时的兜底入口）
pub const RELEASES_URL: &str = "https://github.com/wsyqn6/fastview/releases/latest";
const API_URL: &str = "https://api.github.com/repos/wsyqn6/fastview/releases/latest";
const MAX_BODY: usize = 64 * 1024;

/// 检测到的新版本
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
}

/// 更新检测状态（供浮层渲染）
#[derive(Clone, Debug, Default)]
pub enum State {
    #[default]
    Idle,
    Checking,
    UpToDate(String),
    Available(UpdateInfo),
    Failed(String),
}

impl State {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available(_))
    }
}

/// 检查是否有新版本；失败原因只用于日志与提示
pub fn check() -> Result<Option<UpdateInfo>, String> {
    let body = http_get(API_URL)?;
    let json: Value =
        serde_json::from_slice(&body).map_err(|err| format!("更新信息解析失败：{err}"))?;
    let version = json
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let version = version
        .strip_prefix('v')
        .or_else(|| version.strip_prefix('V'))
        .unwrap_or(version)
        .to_string();
    if version.is_empty() {
        return Err("更新信息缺少版本号".into());
    }
    let url = json
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or(RELEASES_URL)
        .to_string();

    Ok(is_newer(&version, env!("CARGO_PKG_VERSION")).then_some(UpdateInfo { version, url }))
}

/// 版本比较：只比数字段；同数字的正式版高于预发布版
pub fn is_newer(latest: &str, current: &str) -> bool {
    let (latest_nums, latest_pre) = split_version(latest);
    let (current_nums, current_pre) = split_version(current);
    let len = latest_nums.len().max(current_nums.len());
    for i in 0..len {
        let a = latest_nums.get(i).copied().unwrap_or(0);
        let b = current_nums.get(i).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    current_pre && !latest_pre
}

fn split_version(version: &str) -> (Vec<u32>, bool) {
    let bare = version
        .strip_prefix('v')
        .or_else(|| version.strip_prefix('V'))
        .unwrap_or(version);
    let (core, pre) = bare.split_once('-').unwrap_or((bare, ""));
    let nums = core
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect();
    (nums, !pre.is_empty())
}

#[cfg(windows)]
fn http_get(url: &str) -> Result<Vec<u8>, String> {
    use std::ffi::c_void;

    use windows::Win32::Networking::WinHttp::{
        INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect, WinHttpOpen,
        WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReceiveResponse, WinHttpSendRequest,
        WinHttpSetTimeouts,
    };
    use windows::core::{HSTRING, PCWSTR, w};

    /// 句柄守卫：任一步失败都能按栈序释放，避免泄漏 WinHTTP 会话
    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }

    let Some(rest) = url.strip_prefix("https://") else {
        return Err("仅支持 HTTPS 更新地址".into());
    };
    let Some((host, path)) = rest.split_once('/') else {
        return Err("更新地址格式错误".into());
    };
    let agent = HSTRING::from(format!("FastView/{}", env!("CARGO_PKG_VERSION")));
    let host = HSTRING::from(host);
    let path = HSTRING::from(path);
    let headers: Vec<u16> = format!(
        "User-Agent: FastView/{}\r\nAccept: application/vnd.github+json\r\n",
        env!("CARGO_PKG_VERSION")
    )
    .encode_utf16()
    .collect();

    unsafe {
        let session = WinHttpOpen(
            &agent,
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            None::<&PCWSTR>,
            None::<&PCWSTR>,
            0,
        );
        if session.is_null() {
            return Err("WinHTTP 初始化失败".into());
        }
        let _session = Handle(session);
        WinHttpSetTimeouts(session, 3000, 3000, 3000, 3000).map_err(|e| e.to_string())?;

        let connect = WinHttpConnect(session, &host, INTERNET_DEFAULT_HTTPS_PORT, 0);
        if connect.is_null() {
            return Err("无法连接更新服务器".into());
        }
        let _connect = Handle(connect);

        let request = WinHttpOpenRequest(
            connect,
            w!("GET"),
            &path,
            None::<&PCWSTR>,
            None::<&PCWSTR>,
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return Err("创建更新请求失败".into());
        }
        let _request = Handle(request);
        WinHttpSendRequest(request, Some(&headers), None, 0, 0, 0).map_err(|e| e.to_string())?;
        WinHttpReceiveResponse(request, std::ptr::null_mut()).map_err(|e| e.to_string())?;

        let mut code = [0u16; 8];
        let mut len = size_of_val(&code) as u32;
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE,
            None::<&PCWSTR>,
            Some(code.as_mut_ptr().cast()),
            &mut len,
            std::ptr::null_mut(),
        )
        .map_err(|e| e.to_string())?;
        let status: i32 = String::from_utf16_lossy(&code[..(len as usize / 2)])
            .trim()
            .parse()
            .unwrap_or(0);
        if status != 200 {
            return Err(format!("更新服务器返回 {status}"));
        }
        read_body(request)
    }
}

#[cfg(windows)]
fn read_body(request: *mut std::ffi::c_void) -> Result<Vec<u8>, String> {
    use windows::Win32::Networking::WinHttp::{WinHttpQueryDataAvailable, WinHttpReadData};

    unsafe {
        let mut body = Vec::new();
        loop {
            let mut available = 0u32;
            WinHttpQueryDataAvailable(request, &mut available).map_err(|e| e.to_string())?;
            if available == 0 {
                break;
            }
            let take = available.min((MAX_BODY - body.len()) as u32) as usize;
            if take == 0 {
                break;
            }
            let mut chunk = vec![0u8; take];
            let mut read = 0u32;
            WinHttpReadData(request, chunk.as_mut_ptr().cast(), take as u32, &mut read)
                .map_err(|e| e.to_string())?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read as usize]);
        }
        Ok(body)
    }
}

#[cfg(not(windows))]
fn http_get(_url: &str) -> Result<Vec<u8>, String> {
    Err("仅 Windows 支持更新检测".into())
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn compares_numeric_versions() {
        assert!(is_newer("0.7.0", "0.6.0"));
        assert!(is_newer("1.0.0", "0.99.9"));
        assert!(is_newer("v0.6.1", "0.6.0"));
        assert!(!is_newer("0.6.0", "0.6.0"));
        assert!(!is_newer("0.5.9", "0.6.0"));
    }

    #[test]
    fn release_is_newer_than_prerelease() {
        assert!(is_newer("0.6.0", "0.6.0-beta.1"));
        assert!(!is_newer("0.6.0-rc.1", "0.6.0"));
        assert!(is_newer("0.6.1-beta.1", "0.6.0"));
    }

    /// 实机联网自测：cargo test -- --ignored
    #[test]
    #[ignore = "需要访问 GitHub API"]
    fn live_check_reaches_github() {
        let result = super::check();
        assert!(result.is_ok(), "live check failed: {result:?}");
    }
}
