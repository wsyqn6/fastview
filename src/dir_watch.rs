//! 目录监听：用 `ReadDirectoryChangesW` 在后台线程等待当前目录的图片增删改名
//!
//! 线程阻塞在重叠 IO 的完成事件上，不做定时轮询；通知经容量 1 的异步通道
//! 送给主线程，连续变化自动合并。`Watcher` 析构时唤醒线程并等待退出。

use std::path::Path;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::OsString;
    use std::mem::{offset_of, size_of, zeroed};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::ptr;
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};

    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Threading::{
        CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
    };

    /// 16 KB 变更缓冲，足够一次装下常见批量文件操作
    const BUFFER_WORDS: usize = 2048;

    /// 后台目录监听句柄；析构时停止线程并关闭内核对象
    pub struct Watcher {
        dir: HANDLE,
        io_event: HANDLE,
        stop: HANDLE,
        thread: Option<JoinHandle<()>>,
    }

    impl Drop for Watcher {
        fn drop(&mut self) {
            unsafe {
                SetEvent(self.stop);
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            unsafe {
                CloseHandle(self.dir);
                CloseHandle(self.io_event);
                CloseHandle(self.stop);
            }
        }
    }

    /// 监听 `dir` 下直接子项的图片文件名变化；失败返回 `None`
    pub fn watch(dir: &Path) -> Option<(Watcher, async_channel::Receiver<()>)> {
        let dir_handle = open_dir(dir)?;
        let io_event = unsafe { create_event(false, true) };
        let stop = unsafe { create_event(true, false) };
        if io_event.is_null() || stop.is_null() {
            unsafe {
                close(io_event, stop);
                CloseHandle(dir_handle);
            }
            return None;
        }

        let (tx, rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (dir_raw, io_raw, stop_raw) = (dir_handle as usize, io_event as usize, stop as usize);
        let spawned = thread::Builder::new()
            .name("fastview-dir-watch".into())
            .spawn(move || watch_loop(dir_raw, io_raw, stop_raw, tx, ready_tx));
        let thread = match spawned {
            Ok(thread) => thread,
            Err(_) => {
                unsafe {
                    close(io_event, stop);
                    CloseHandle(dir_handle);
                }
                return None;
            }
        };
        if !matches!(ready_rx.recv(), Ok(true)) {
            let _ = thread.join();
            unsafe {
                close(io_event, stop);
                CloseHandle(dir_handle);
            }
            return None;
        }
        Some((
            Watcher {
                dir: dir_handle,
                io_event,
                stop,
                thread: Some(thread),
            },
            rx,
        ))
    }

    fn open_dir(dir: &Path) -> Option<HANDLE> {
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(handle)
    }

    unsafe fn create_event(manual_reset: bool, initial: bool) -> HANDLE {
        unsafe {
            CreateEventW(
                ptr::null(),
                i32::from(manual_reset),
                i32::from(initial),
                ptr::null(),
            )
        }
    }

    unsafe fn close(io_event: HANDLE, stop: HANDLE) {
        unsafe {
            if !io_event.is_null() {
                CloseHandle(io_event);
            }
            if !stop.is_null() {
                CloseHandle(stop);
            }
        }
    }

    /// 监听线程主循环：挂起重叠读取，等待完成或停止事件
    fn watch_loop(
        dir: usize,
        io_event: usize,
        stop: usize,
        tx: async_channel::Sender<()>,
        ready: mpsc::SyncSender<bool>,
    ) {
        let dir = dir as HANDLE;
        let io_event = io_event as HANDLE;
        let stop = stop as HANDLE;
        let mut buffer = [0u64; BUFFER_WORDS];
        let mut registered = false;
        loop {
            let mut overlapped: OVERLAPPED = unsafe { zeroed() };
            overlapped.hEvent = io_event;
            unsafe {
                ResetEvent(io_event);
            }
            let armed = unsafe {
                ReadDirectoryChangesW(
                    dir,
                    buffer.as_mut_ptr().cast(),
                    (BUFFER_WORDS * size_of::<u64>()) as u32,
                    0,
                    FILE_NOTIFY_CHANGE_FILE_NAME,
                    ptr::null_mut(),
                    &mut overlapped,
                    None,
                )
            };
            if armed == 0 {
                if !registered {
                    let _ = ready.send(false);
                }
                break;
            }
            if !registered {
                registered = true;
                let _ = ready.send(true);
            }

            let handles = [io_event, stop];
            let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if wait != WAIT_OBJECT_0 {
                unsafe {
                    cancel(dir, &overlapped);
                }
                break;
            }
            let mut transferred = 0u32;
            let ok = unsafe { GetOverlappedResult(dir, &overlapped, &mut transferred, 0) };
            if ok == 0 {
                break;
            }
            if transferred == 0 || buffer_has_image_change(&buffer, transferred as usize) {
                let _ = tx.try_send(());
            }
        }
    }

    unsafe fn cancel(dir: HANDLE, overlapped: &OVERLAPPED) {
        unsafe {
            CancelIoEx(dir, overlapped);
            let mut ignored = 0u32;
            GetOverlappedResult(dir, overlapped, &mut ignored, 1);
        }
    }

    fn buffer_has_image_change(words: &[u64], bytes: usize) -> bool {
        let total = std::mem::size_of_val(words);
        let raw = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), total) };
        has_image_change(raw, bytes)
    }

    fn has_image_change(buffer: &[u8], bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let Some(data) = buffer.get(..bytes.min(buffer.len())) else {
            return true;
        };
        let header = offset_of!(FILE_NOTIFY_INFORMATION, FileName);
        let mut offset = 0usize;
        loop {
            let Some(next) = read_u32(data, offset) else {
                return true;
            };
            let Some(name_bytes) = read_u32(data, offset.saturating_add(8)) else {
                return true;
            };
            if entry_is_image(data, offset, header, name_bytes as usize) {
                return true;
            }
            if next == 0 {
                return false;
            }
            let Some(next_offset) = offset.checked_add(next as usize) else {
                return true;
            };
            if next_offset <= offset {
                return true;
            }
            offset = next_offset;
        }
    }

    fn entry_is_image(data: &[u8], offset: usize, header: usize, name_bytes: usize) -> bool {
        let start = offset.saturating_add(header);
        let len = name_bytes / 2 * 2;
        let Some(raw) = start.checked_add(len).and_then(|end| data.get(start..end)) else {
            return true;
        };
        let (pairs, _) = raw.as_chunks::<2>();
        let wide: Vec<u16> = pairs.iter().map(|pair| u16::from_ne_bytes(*pair)).collect();
        let name = OsString::from_wide(&wide);
        crate::folder::is_image(Path::new(&name))
    }

    fn read_u32(data: &[u8], offset: usize) -> Option<u32> {
        let end = offset.checked_add(4)?;
        let slice = data.get(offset..end)?;
        Some(u32::from_ne_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }
}

#[cfg(windows)]
pub use imp::{Watcher, watch};

#[cfg(not(windows))]
pub struct Watcher;

#[cfg(not(windows))]
pub fn watch(_dir: &Path) -> Option<(Watcher, async_channel::Receiver<()>)> {
    None
}

#[cfg(all(test, windows))]
mod tests {
    use super::watch;
    use crate::test_util::TempDir;
    use std::time::{Duration, Instant};

    fn wait_notified(rx: &async_channel::Receiver<()>, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if rx.try_recv().is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn drain(rx: &async_channel::Receiver<()>) {
        while rx.try_recv().is_ok() {}
    }

    #[test]
    fn watch_reports_image_changes_and_ignores_other_files() {
        let dir = TempDir::new("watch");
        let (_watcher, rx) = watch(dir.path()).expect("watch temp dir");

        std::fs::write(dir.path().join("note.txt"), b"x").expect("write note");
        std::thread::sleep(Duration::from_millis(120));
        assert!(rx.try_recv().is_err());

        std::fs::write(dir.path().join("photo.jpg"), b"x").expect("write image");
        assert!(wait_notified(&rx, Duration::from_secs(2)));
        drain(&rx);

        std::fs::rename(dir.path().join("photo.jpg"), dir.path().join("renamed.png"))
            .expect("rename image");
        assert!(wait_notified(&rx, Duration::from_secs(2)));
        drain(&rx);

        std::fs::remove_file(dir.path().join("renamed.png")).expect("remove image");
        assert!(wait_notified(&rx, Duration::from_secs(2)));
    }
}
