//! Windows 文件关联：安装版由安装器注册，便携版启动时静默自愈
//!
//! 只写 HKCU，不碰 UserChoice / 默认程序。安装目录存在 `fastview.installed` 时
//! 应用不再写注册表（安装器负责写、卸载器负责清），没有标记的便携版照旧登记。

use std::path::Path;

use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, REG_SZ, RegCloseKey, RegCreateKeyW, RegDeleteTreeW, RegDeleteValueW,
    RegOpenKeyW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

const PROG_ID: &str = "FastView.Image.1";
const FRIENDLY_NAME: &str = "FastView Image";
const DESCRIPTION: &str = "Fast, lightweight image viewer";
const CAPABILITIES_KEY: &str = "FastView";
const CAPABILITIES_PATH: &str = "Software\\FastView\\Capabilities";
const REGISTERED_APPS_PATH: &str = "Software\\RegisteredApplications";
const INSTALLED_MARKER: &str = "fastview.installed";
const DEFAULT_APPS_URI: &str = "ms-settings:defaultapps?registeredAppUser=FastView";
/// `RegDeleteTreeW` 删除不存在的键时返回该值，视为成功
const ERROR_FILE_NOT_FOUND: u32 = 2;

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

/// `"<exe>" "%1"`：路径带空格也可正确接收
fn command_for(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.to_string_lossy())
}

fn progids_path(ext: &str) -> String {
    format!("Software\\Classes\\.{ext}\\OpenWithProgids")
}

fn file_associations_path() -> String {
    format!("{CAPABILITIES_PATH}\\FileAssociations")
}

/// 通知 Explorer 立即刷新“打开方式”，无需注销或重启
fn notify_shell() {
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
}

fn create_key(path: &str) -> Result<HKEY, String> {
    let path = wide(path);
    let mut key = HKEY::default();
    let status = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), &mut key) };
    if status.0 != 0 {
        return Err(format!("create key failed: {}", status.0));
    }
    Ok(key)
}

fn set_value(key: HKEY, name: &str, value: &str) -> Result<(), String> {
    let name = wide(name);
    let value = wide(value);
    // REG_SZ 数据含结尾 NUL；必须用 RegSetValueExW（RegSetValueW 会建子键）
    let bytes = unsafe { std::slice::from_raw_parts(value.as_ptr().cast::<u8>(), value.len() * 2) };
    let status = unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(bytes)) };
    if status.0 != 0 {
        Err(format!("set value failed: {}", status.0))
    } else {
        Ok(())
    }
}

fn set_value_in(path: &str, name: &str, value: &str) -> Result<(), String> {
    let key = create_key(path)?;
    let result = set_value(key, name, value);
    unsafe {
        let _ = RegCloseKey(key);
    };
    result
}

fn open_key(path: &str) -> Option<HKEY> {
    let path = wide(path);
    let mut key = HKEY::default();
    let status = unsafe { RegOpenKeyW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), &mut key) };
    (status.0 == 0).then_some(key)
}

fn read_value(key: HKEY, name: &str) -> Option<String> {
    let name = wide(name);
    let mut size = 0u32;
    let status = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            None,
            None,
            Some(&mut size),
        )
    };
    if status.0 != 0 || size == 0 {
        return None;
    }
    let mut buffer = vec![0u16; size as usize / 2 + 1];
    let status = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            None,
            Some(buffer.as_mut_ptr().cast::<u8>()),
            Some(&mut size),
        )
    };
    if status.0 != 0 {
        return None;
    }
    let mut len = (size as usize / 2).min(buffer.len());
    while len > 0 && buffer[len - 1] == 0 {
        len -= 1;
    }
    Some(String::from_utf16_lossy(&buffer[..len]))
}

fn read_value_in(path: &str, name: &str) -> Option<String> {
    let key = open_key(path)?;
    let value = read_value(key, name);
    unsafe {
        let _ = RegCloseKey(key);
    }
    value
}

fn delete_tree(path: &str) -> Result<(), String> {
    let path = wide(path);
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr())) };
    if status.0 != 0 && status.0 != ERROR_FILE_NOT_FOUND {
        return Err(format!("delete key failed: {}", status.0));
    }
    Ok(())
}

fn delete_value_in(path: &str, name: &str) {
    let Some(key) = open_key(path) else {
        return;
    };
    let name = wide(name);
    unsafe {
        let _ = RegDeleteValueW(key, PCWSTR(name.as_ptr()));
        let _ = RegCloseKey(key);
    }
}

/// 安装器在安装目录写入的标记：存在时应用不写关联，由安装器/卸载器全权负责
fn has_installed_marker(exe: &Path) -> bool {
    exe.parent()
        .is_some_and(|dir| dir.join(INSTALLED_MARKER).is_file())
}

/// 当前进程是否为安装版（用 `--register-assoc` 显式调用时也返回 true）
pub fn is_installed() -> bool {
    std::env::current_exe()
        .ok()
        .is_some_and(|exe| has_installed_marker(&exe))
}

/// 注册表内容已与当前 exe 一致时跳过写入
fn is_current(command: &str, icon: &str) -> bool {
    let root = format!("Software\\Classes\\{PROG_ID}");
    if read_value_in(&root, "") != Some(FRIENDLY_NAME.to_string())
        || read_value_in(&format!("{root}\\DefaultIcon"), "") != Some(icon.to_string())
        || read_value_in(&format!("{root}\\shell\\open\\command"), "") != Some(command.to_string())
        || read_value_in(&format!("{root}\\shell\\FastView\\command"), "")
            != Some(command.to_string())
        || read_value_in(CAPABILITIES_PATH, "ApplicationName") != Some(CAPABILITIES_KEY.to_string())
        || read_value_in(CAPABILITIES_PATH, "ApplicationDescription")
            != Some(DESCRIPTION.to_string())
        || read_value_in(REGISTERED_APPS_PATH, CAPABILITIES_KEY)
            != Some(CAPABILITIES_PATH.to_string())
    {
        return false;
    }
    let files = file_associations_path();
    crate::folder::EXTENSIONS.iter().all(|ext| {
        read_value_in(&progids_path(ext), PROG_ID).as_deref() == Some("")
            && read_value_in(&files, &format!(".{ext}")).as_deref() == Some(PROG_ID)
    })
}

/// 注册 HKCU 候选关联 + 默认应用能力；不写扩展名默认值，不接管系统默认程序
pub fn register() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| format!("current_exe: {error}"))?;
    let command = command_for(&exe);
    let icon = format!("\"{}\",0", exe.to_string_lossy());
    if is_current(&command, &icon) {
        return Ok(());
    }

    let root = format!("Software\\Classes\\{PROG_ID}");
    set_value_in(&root, "", FRIENDLY_NAME)?;
    set_value_in(&format!("{root}\\DefaultIcon"), "", &icon)?;
    set_value_in(&format!("{root}\\shell\\open\\command"), "", &command)?;
    set_value_in(&format!("{root}\\shell\\FastView\\command"), "", &command)?;
    for ext in crate::folder::EXTENSIONS {
        set_value_in(&progids_path(ext), PROG_ID, "")?;
    }
    // 让 FastView 出现在「设置 > 默认应用」，并支持 ms-settings 深链定位
    set_value_in(CAPABILITIES_PATH, "ApplicationName", CAPABILITIES_KEY)?;
    set_value_in(CAPABILITIES_PATH, "ApplicationDescription", DESCRIPTION)?;
    let files = file_associations_path();
    for ext in crate::folder::EXTENSIONS {
        set_value_in(&files, &format!(".{ext}"), PROG_ID)?;
    }
    set_value_in(REGISTERED_APPS_PATH, CAPABILITIES_KEY, CAPABILITIES_PATH)?;
    notify_shell();
    Ok(())
}

/// 启动时静默注册；安装版跳过（安装器已写），失败只记日志
pub fn register_silent() {
    if is_installed() {
        return;
    }
    if let Err(error) = register() {
        crate::spike_log!("[SPIKE] file association failed: {error}");
    }
}

/// 只删本程序写入的键/值，保留默认程序与其他 ProgID
pub fn unregister() -> Result<(), String> {
    let root = format!("Software\\Classes\\{PROG_ID}");
    delete_tree(&root)?;
    for ext in crate::folder::EXTENSIONS {
        delete_value_in(&progids_path(ext), PROG_ID);
    }
    delete_tree(CAPABILITIES_PATH)?;
    delete_value_in(REGISTERED_APPS_PATH, CAPABILITIES_KEY);
    notify_shell();
    Ok(())
}

/// 是否已登记到「默认应用」列表（便携版注册后或安装器写入后为 true）
pub fn registered() -> bool {
    read_value_in(REGISTERED_APPS_PATH, CAPABILITIES_KEY).as_deref() == Some(CAPABILITIES_PATH)
        && read_value_in(CAPABILITIES_PATH, "ApplicationName").is_some()
}

/// 打开 Windows「默认应用」设置并定位到 FastView；Win11 不允许静默设默认
pub fn open_default_apps_settings() -> bool {
    let verb = wide("open");
    let uri = wide(DEFAULT_APPS_URI);
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(uri.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    result.0 as isize > 32
}

fn run_cli(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(error) => {
            crate::spike_log!("[SPIKE] assoc cli failed: {error}");
            1
        }
    }
}

/// 处理安装器/卸载器使用的关联命令行；不是这些参数时返回 `None`
pub fn handle_cli() -> Option<i32> {
    match std::env::args_os().nth(1)?.to_string_lossy().as_ref() {
        "--register-assoc" => Some(run_cli(register())),
        "--unregister-assoc" => Some(run_cli(unregister())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_quotes_exe_and_keeps_placeholder() {
        let exe = Path::new(r"C:\Program Files\FastView\fastview.exe");
        assert_eq!(
            command_for(exe),
            r#""C:\Program Files\FastView\fastview.exe" "%1""#
        );
    }

    #[test]
    fn extensions_match_folder_scan_with_leading_dot() {
        let path = progids_path("jpg");
        assert_eq!(path, "Software\\Classes\\.jpg\\OpenWithProgids");
        assert!(crate::folder::EXTENSIONS.contains(&"jpg"));
    }

    #[test]
    fn capabilities_paths_are_stable() {
        assert_eq!(CAPABILITIES_PATH, "Software\\FastView\\Capabilities");
        assert_eq!(
            file_associations_path(),
            "Software\\FastView\\Capabilities\\FileAssociations"
        );
        assert_eq!(REGISTERED_APPS_PATH, "Software\\RegisteredApplications");
        assert_eq!(
            DEFAULT_APPS_URI,
            "ms-settings:defaultapps?registeredAppUser=FastView"
        );
    }

    #[test]
    fn registry_named_values_roundtrip_without_creating_subkeys() {
        let root = format!("Software\\FastViewAssocTest-{}", std::process::id());
        let _ = delete_tree(&root);
        set_value_in(&root, "Named", "value").expect("set named value");
        set_value_in(&root, "Empty", "").expect("set empty value");
        assert_eq!(read_value_in(&root, "Named").as_deref(), Some("value"));
        assert_eq!(read_value_in(&root, "Empty").as_deref(), Some(""));
        assert_eq!(read_value_in(&root, ""), None);
        assert_eq!(read_value_in(&format!("{root}\\Named"), ""), None);
        delete_tree(&root).expect("cleanup test key");
    }

    #[test]
    fn installed_marker_is_detected_next_to_exe() {
        let dir =
            std::env::temp_dir().join(format!("fastview-assoc-marker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let exe = dir.join("fastview.exe");
        assert!(!has_installed_marker(&exe));
        std::fs::write(dir.join(INSTALLED_MARKER), b"installed").expect("write marker");
        assert!(has_installed_marker(&exe));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
