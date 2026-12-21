//! 统一缩略图：EXIF 内嵌图 → 系统 Shell 缩略图，共享 CPU 缓存与同路径单飞

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::SystemTime;

/// 缩略图长边
pub const EDGE: u32 = 160;
/// CPU 缩略图缓存预算（160px BGRA 约 0.1 MB/张）
pub const CACHE_BUDGET: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Exif,
    Shell,
    Decode,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exif => "exif",
            Self::Shell => "shell",
            Self::Decode => "decode",
        }
    }
}

pub struct Thumb {
    pub image: image::RgbaImage,
    pub source: Source,
}

impl Thumb {
    pub fn width(&self) -> u32 {
        self.image.width()
    }

    pub fn height(&self) -> u32 {
        self.image.height()
    }

    pub fn from_preview(preview: crate::decode::Preview, source: Source) -> Self {
        Self {
            image: preview.buffer,
            source,
        }
    }
}

pub struct ThumbCache {
    state: Mutex<State>,
    budget_bytes: usize,
}

const MAX_ENTRIES: usize = 512;

#[derive(Default)]
struct State {
    entries: HashMap<PathBuf, Entry>,
    inflight: HashMap<PathBuf, Arc<Inflight>>,
    bytes: usize,
    tick: u64,
}

/// 文件大小 + 修改时间：文件被覆盖或替换后缓存自动失效
type Fingerprint = Option<(u64, Option<SystemTime>)>;

fn fingerprint(path: &Path) -> Fingerprint {
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.len(), meta.modified().ok()))
}

struct Entry {
    /// `None` 为负缓存：EXIF 与 Shell 都取不到，避免反复请求
    value: Option<Arc<Thumb>>,
    /// 是否已经查过 EXIF；Shell-only 的负结果不能挡住之后的 EXIF 尝试
    checked_exif: bool,
    fingerprint: Fingerprint,
    bytes: usize,
    tick: u64,
}

struct Inflight {
    checked_exif: bool,
    result: Mutex<Option<Option<Arc<Thumb>>>>,
    ready: Condvar,
}

impl Inflight {
    fn new(checked_exif: bool) -> Self {
        Self {
            checked_exif,
            result: Mutex::new(None),
            ready: Condvar::new(),
        }
    }
}

enum Claim {
    Wait(Arc<Inflight>),
    Compute(Arc<Inflight>),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl ThumbCache {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            state: Mutex::new(State::default()),
            budget_bytes,
        }
    }

    pub fn get(&self, path: &Path, meta: Option<&crate::decode::ImageMeta>) -> Option<Arc<Thumb>> {
        self.get_checked(path, meta.is_some(), || fetch_thumbnail(path, meta))
    }

    fn get_with<F>(&self, path: &Path, fetch: F) -> Option<Arc<Thumb>>
    where
        F: FnOnce() -> Option<Thumb>,
    {
        self.get_checked(path, true, fetch)
    }

    /// 查缓存 / 单飞；`check_exif` 表示本次允许并期望尝试 EXIF 内嵌图
    fn get_checked<F>(&self, path: &Path, check_exif: bool, fetch: F) -> Option<Arc<Thumb>>
    where
        F: FnOnce() -> Option<Thumb>,
    {
        let mut fetch = Some(fetch);
        loop {
            let fp = fingerprint(path);
            let claim = {
                let mut state = lock(&self.state);
                state.tick = state.tick.wrapping_add(1);
                let tick = state.tick;
                if let Some(entry) = state.entries.get_mut(path) {
                    let usable = entry.fingerprint == fp
                        && (entry.value.is_some() || entry.checked_exif || !check_exif);
                    if usable {
                        entry.tick = tick;
                        return entry.value.clone();
                    }
                }
                if let Some(stale) = state.entries.remove(path) {
                    state.bytes = state.bytes.saturating_sub(stale.bytes);
                }
                if let Some(flight) = state.inflight.get(path) {
                    Claim::Wait(Arc::clone(flight))
                } else {
                    let flight = Arc::new(Inflight::new(check_exif));
                    state
                        .inflight
                        .insert(path.to_path_buf(), Arc::clone(&flight));
                    Claim::Compute(flight)
                }
            };
            match claim {
                Claim::Wait(flight) => {
                    let result = wait_inflight(&flight);
                    // Shell-only 任务没查过 EXIF：负结果不能直接交给需要 EXIF 的调用方
                    if result.is_none() && check_exif && !flight.checked_exif {
                        continue;
                    }
                    return result;
                }
                Claim::Compute(flight) => {
                    let fetch = fetch.take()?;
                    let result = fetch().map(Arc::new);
                    {
                        let mut state = lock(&self.state);
                        state.tick = state.tick.wrapping_add(1);
                        let tick = state.tick;
                        let bytes = result
                            .as_ref()
                            .map_or(0, |thumb| thumb.image.as_raw().len());
                        if let Some(old) = state.entries.remove(path) {
                            state.bytes = state.bytes.saturating_sub(old.bytes);
                        }
                        state.bytes = state.bytes.saturating_add(bytes);
                        state.entries.insert(
                            path.to_path_buf(),
                            Entry {
                                value: result.clone(),
                                checked_exif: check_exif,
                                fingerprint: fp,
                                bytes,
                                tick,
                            },
                        );
                        evict(&mut state, self.budget_bytes);
                        state.inflight.remove(path);
                        let mut slot = lock(&flight.result);
                        *slot = Some(result.clone());
                        flight.ready.notify_all();
                    }
                    return result;
                }
            }
        }
    }
}

fn wait_inflight(flight: &Inflight) -> Option<Arc<Thumb>> {
    let mut slot = lock(&flight.result);
    while slot.is_none() {
        slot = flight
            .ready
            .wait(slot)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    slot.as_ref().and_then(|value| value.clone())
}

fn evict(state: &mut State, budget_bytes: usize) {
    while state.bytes > budget_bytes {
        let Some(oldest) = state
            .entries
            .iter()
            .filter(|(_, entry)| entry.bytes > 0)
            .min_by_key(|(_, entry)| entry.tick)
            .map(|(path, _)| path.clone())
        else {
            break;
        };
        if let Some(removed) = state.entries.remove(&oldest) {
            state.bytes = state.bytes.saturating_sub(removed.bytes);
        }
    }
    while state.entries.len() > MAX_ENTRIES {
        let Some(oldest) = state
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.tick)
            .map(|(path, _)| path.clone())
        else {
            break;
        };
        if let Some(removed) = state.entries.remove(&oldest) {
            state.bytes = state.bytes.saturating_sub(removed.bytes);
        }
    }
}

fn fetch_thumbnail(path: &Path, meta: Option<&crate::decode::ImageMeta>) -> Option<Thumb> {
    select_source(
        || {
            meta.and_then(|meta| crate::decode::thumbnail(path, meta, EDGE))
                .map(|preview| Thumb::from_preview(preview, Source::Exif))
        },
        || shell_thumbnail(path),
    )
}

fn select_source<E, S>(exif: E, shell: S) -> Option<Thumb>
where
    E: FnOnce() -> Option<Thumb>,
    S: FnOnce() -> Option<Thumb>,
{
    exif().or_else(shell)
}

#[cfg(windows)]
fn shell_thumbnail(path: &Path) -> Option<Thumb> {
    let raw = crate::shell::thumbnail(path, EDGE).ok()?;
    let image = image::RgbaImage::from_raw(raw.width, raw.height, raw.bgra)?;
    Some(Thumb {
        image,
        source: Source::Shell,
    })
}

#[cfg(not(windows))]
fn shell_thumbnail(_path: &Path) -> Option<Thumb> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_thumb(value: u8) -> Thumb {
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([value; 4]));
        Thumb {
            image,
            source: Source::Exif,
        }
    }

    #[test]
    fn cache_hit_skips_fetch() {
        let cache = ThumbCache::new(1024);
        let path = Path::new("a.jpg");
        let mut calls = 0;
        let first = cache.get_with(path, || {
            calls += 1;
            Some(fake_thumb(1))
        });
        let second = cache.get_with(path, || {
            calls += 1;
            Some(fake_thumb(9))
        });
        assert_eq!(calls, 1);
        assert_eq!(first.map(|t| t.image.get_pixel(0, 0).0[0]), Some(1));
        assert_eq!(second.map(|t| t.image.get_pixel(0, 0).0[0]), Some(1));
    }

    #[test]
    fn negative_result_is_cached() {
        let cache = ThumbCache::new(1024);
        let path = Path::new("bad.jpg");
        let mut calls = 0;
        let first = cache.get_with(path, || {
            calls += 1;
            None
        });
        let second = cache.get_with(path, || {
            calls += 1;
            Some(fake_thumb(2))
        });
        assert!(first.is_none());
        assert!(second.is_none());
        assert_eq!(calls, 1);
    }

    #[test]
    fn shell_only_negative_does_not_block_exif_retry() {
        let cache = ThumbCache::new(1024);
        let path = Path::new("shell_miss.jpg");
        let first = cache.get_checked(path, false, || None);
        assert!(first.is_none());
        let mut calls = 0;
        let retry = cache.get_checked(path, true, || {
            calls += 1;
            Some(fake_thumb(5))
        });
        assert_eq!(retry.map(|t| t.image.get_pixel(0, 0).0[0]), Some(5));
        assert_eq!(calls, 1);
    }

    #[test]
    fn checked_negative_stays_cached() {
        let cache = ThumbCache::new(1024);
        let path = Path::new("bad2.jpg");
        assert!(cache.get_checked(path, true, || None).is_none());
        let mut calls = 0;
        let second = cache.get_checked(path, true, || {
            calls += 1;
            Some(fake_thumb(6))
        });
        assert!(second.is_none());
        assert_eq!(calls, 0);
    }

    #[test]
    fn positive_shell_result_reused_with_meta() {
        let cache = ThumbCache::new(1024);
        let path = Path::new("shell_hit.jpg");
        let first = cache.get_checked(path, false, || Some(fake_thumb(1)));
        assert!(first.is_some());
        let mut calls = 0;
        let second = cache.get_checked(path, true, || {
            calls += 1;
            Some(fake_thumb(9))
        });
        assert_eq!(second.map(|t| t.image.get_pixel(0, 0).0[0]), Some(1));
        assert_eq!(calls, 0);
    }

    #[test]
    fn refetches_when_file_changes() {
        let dir = crate::test_util::TempDir::new("thumb-fp");
        let path = dir.path().join("a.jpg");
        std::fs::write(&path, b"one").expect("write");
        let cache = ThumbCache::new(1024);
        let mut calls = 0;
        let first = cache.get_with(&path, || {
            calls += 1;
            Some(fake_thumb(1))
        });
        assert_eq!(first.map(|t| t.image.get_pixel(0, 0).0[0]), Some(1));
        std::fs::write(&path, b"much-longer-content").expect("rewrite");
        let second = cache.get_with(&path, || {
            calls += 1;
            Some(fake_thumb(2))
        });
        assert_eq!(second.map(|t| t.image.get_pixel(0, 0).0[0]), Some(2));
        assert_eq!(calls, 2);
    }

    #[test]
    fn waiter_retries_exif_after_shell_only_miss() {
        let cache = Arc::new(ThumbCache::new(1024));
        let path = PathBuf::from("race.jpg");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let first_cache = Arc::clone(&cache);
        let first_path = path.clone();
        let first = std::thread::spawn(move || {
            first_cache.get_checked(&first_path, false, || {
                let _ = started_tx.send(());
                std::thread::sleep(std::time::Duration::from_millis(40));
                None
            })
        });
        started_rx.recv().expect("first started");
        let mut exif_calls = 0;
        let second = cache.get_checked(&path, true, || {
            exif_calls += 1;
            Some(fake_thumb(8))
        });
        assert!(first.join().expect("first thread").is_none());
        assert_eq!(second.map(|t| t.image.get_pixel(0, 0).0[0]), Some(8));
        assert_eq!(exif_calls, 1);
    }

    #[test]
    fn budget_evicts_least_recently_used() {
        let image = fake_thumb(0);
        let item_bytes = image.image.as_raw().len();
        let cache = ThumbCache::new(item_bytes * 2);
        let a = Path::new("a.jpg");
        let b = Path::new("b.jpg");
        let c = Path::new("c.jpg");
        cache.get_with(a, || Some(fake_thumb(1)));
        cache.get_with(b, || Some(fake_thumb(2)));
        // 刷新 a，之后 b 才是最早未用的
        cache.get_with(a, || Some(fake_thumb(9)));
        cache.get_with(c, || Some(fake_thumb(3)));
        let mut a_calls = 0;
        cache.get_with(a, || {
            a_calls += 1;
            Some(fake_thumb(1))
        });
        let mut b_calls = 0;
        cache.get_with(b, || {
            b_calls += 1;
            Some(fake_thumb(2))
        });
        assert_eq!(a_calls, 0);
        assert_eq!(b_calls, 1);
    }

    #[test]
    fn exif_preferred_without_shell() {
        let shell_called = std::cell::Cell::new(false);
        let thumb = select_source(
            || Some(fake_thumb(1)),
            || {
                shell_called.set(true);
                Some(fake_thumb(2))
            },
        );
        assert_eq!(thumb.map(|t| t.image.get_pixel(0, 0).0[0]), Some(1));
        assert!(!shell_called.get());
    }

    #[test]
    fn shell_fallback_when_exif_missing() {
        let thumb = select_source(|| None, || Some(fake_thumb(2)));
        assert_eq!(thumb.map(|t| t.image.get_pixel(0, 0).0[0]), Some(2));
    }

    #[test]
    fn concurrent_requests_share_one_fetch() {
        let cache = Arc::new(ThumbCache::new(1024));
        let path = Path::new("same.jpg");
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let cache = Arc::clone(&cache);
            let barrier = Arc::clone(&barrier);
            let calls = Arc::clone(&calls);
            let path = path.to_path_buf();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                cache.get_with(&path, || {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    Some(fake_thumb(7))
                })
            }));
        }
        for handle in handles {
            let result = handle.join().expect("thread panicked");
            assert_eq!(result.map(|t| t.image.get_pixel(0, 0).0[0]), Some(7));
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
