//! 目录监听（应用侧）：把后台通知去抖后刷新当前目录列表与缩略图
//!
//! `ReadDirectoryChangesW` 线程只在文件变化时醒来；主线程用异步通道等待通知，
//! 静止时零唤醒、零轮询。zip 临时解压目录不监听。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui::{Context, Window};

use super::Spike;
use crate::{dir_watch, folder};

/// 连续文件操作合并窗口：复制/重命名一批文件只刷新一次
const DEBOUNCE: Duration = Duration::from_millis(120);

impl Spike {
    /// 按当前来源切换监听目录；传入 `None` 停止监听
    pub(super) fn sync_dir_watch(&mut self, desired: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.watch_dir == desired {
            return;
        }
        self.stop_dir_watch();
        let Some(dir) = desired else {
            return;
        };
        let Some((watcher, rx)) = dir_watch::watch(&dir) else {
            crate::spike_log!("[SPIKE] dir watch failed: {}", dir.display());
            return;
        };
        self.dir_watcher = Some(watcher);
        self.watch_dir = Some(dir);
        self.watch_gen = self.watch_gen.wrapping_add(1);
        let generation = self.watch_gen;
        cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                let current = this.read_with(cx, |this, _| this.watch_gen == generation);
                if !matches!(current, Ok(true)) {
                    break;
                }
                cx.background_executor().timer(DEBOUNCE).await;
                while rx.try_recv().is_ok() {}
                let alive = this
                    .update_in(cx, |this, window, cx| {
                        if this.watch_gen != generation {
                            return false;
                        }
                        this.refresh_watched_dir(window, cx);
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
            // 线程自行退出（如目录被删除）：清掉失效句柄，下次可重新监听
            let _ = this.update(cx, |this, _| {
                if this.watch_gen == generation {
                    this.dir_watcher = None;
                    this.watch_dir = None;
                }
            });
        })
        .detach();
    }

    fn stop_dir_watch(&mut self) {
        if self.dir_watcher.is_none() && self.watch_dir.is_none() {
            return;
        }
        self.watch_gen = self.watch_gen.wrapping_add(1);
        self.dir_watcher = None;
        self.watch_dir = None;
    }

    /// 重新扫描被监听的目录，保持当前图片不变（除非它已被删除/改名）
    fn refresh_watched_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.archive.is_some() {
            return;
        }
        let Some(dir) = self.watch_dir.clone() else {
            return;
        };
        let scan_started = std::time::Instant::now();
        let Some(files) = folder::Folder::scan_files(&dir) else {
            return;
        };
        crate::perf_log!(
            "dir-scan",
            scan_started.elapsed(),
            Some(crate::perf::DIR_SCAN_MS),
            "{} files · {}",
            files.len(),
            dir.display()
        );
        if files.is_empty() {
            self.clear_refreshed_folder(window, cx);
            return;
        }
        if self.folder.is_none() {
            self.adopt_refreshed_files(dir, files, window, cx);
            return;
        }

        let next = {
            let Some(folder) = self.folder.as_mut() else {
                return;
            };
            let (changed, present) = folder.replace_files(files);
            if !changed {
                return;
            }
            let dir = folder.dir.clone();
            let index = folder.index;
            let next = if present {
                None
            } else {
                folder.current().map(Path::to_path_buf)
            };
            self.last_index = (Some(dir), index);
            next
        };
        self.reset_thumbs_after_list_change(window);
        cx.notify();
        if let Some(next) = next {
            self.open_path(next, window, cx, false);
        }
    }

    fn clear_refreshed_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_folder = self.folder.take().is_some();
        if !had_folder && self.thumbs.is_empty() {
            return;
        }
        self.last_index = (None, 0);
        self.reset_thumbs_after_list_change(window);
        if had_folder {
            cx.notify();
        }
    }

    /// 目录从无图恢复为有图：保留仍在列表里的当前图，否则打开第一张
    fn adopt_refreshed_files(
        &mut self,
        dir: PathBuf,
        files: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.image.as_ref().map(|image| image.path.clone());
        let present = current
            .as_ref()
            .and_then(|path| files.iter().position(|entry| entry == path));
        let index = present.unwrap_or(0);
        let next = present.is_none().then(|| files[index].clone());
        self.folder = Some(folder::Folder { dir, files, index });
        if let Some(folder) = self.folder.as_ref() {
            self.last_index = (Some(folder.dir.clone()), folder.index);
        }
        self.reset_thumbs_after_list_change(window);
        cx.notify();
        if let Some(next) = next {
            self.open_path(next, window, cx, false);
        }
    }

    /// 列表变化后回收已消失文件的缩略图纹理，并作废在途的缩略图任务
    fn reset_thumbs_after_list_change(&mut self, window: &mut Window) {
        let keep: HashSet<PathBuf> = self
            .folder
            .as_ref()
            .map(|folder| folder.files.iter().cloned().collect())
            .unwrap_or_default();
        let removed: Vec<PathBuf> = self
            .thumbs
            .keys()
            .filter(|path| !keep.contains(*path))
            .cloned()
            .collect();
        for path in removed {
            if let Some(image) = self.thumbs.remove(&path) {
                let _ = window.drop_image(image);
            }
        }
        self.thumb_failed.retain(|path| keep.contains(path));
        self.thumb_gen = self.thumb_gen.wrapping_add(1);
        self.thumb_pending.clear();
        self.thumb_loading = false;
        self.thumb_wanted = (0, 0);
        self.thumb_scrolled = None;
    }
}
