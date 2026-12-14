//! 已解码图片的 LRU 缓存
//!
//! 缓存的是**已上传的纹理**（`Arc<RenderImage>`）：命中时不解码、不重新上传，
//! 下一帧直接绘制。代价是纹理不能随 `RenderImage` 销毁自动回收，
//! 淘汰时必须把 `Arc` 交回调用方去 `window.drop_image`。
//!
//! 这里刻意不碰 `Window`：回收责任转成返回值，逻辑才能单测。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::RenderImage;

use crate::decode::{ImageMeta, Rotation, Tier};

/// 单张图缓存的所有档位
struct Cached {
    meta: ImageMeta,
    /// (用户旋转, 档位) -> 纹理；档位 = 显示宽 / 纹理宽，恒为 1/2ⁿ
    levels: HashMap<(Rotation, Tier), Level>,
    last_used: u64,
}

struct Level {
    texture: Arc<RenderImage>,
    width: u32,
    bytes: usize,
}

pub struct ImageCache {
    entries: HashMap<PathBuf, Cached>,
    budget: usize,
    bytes: usize,
    tick: u64,
}

impl ImageCache {
    pub fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            budget,
            bytes: 0,
            tick: 0,
        }
    }

    /// 已知元信息时省掉一次 probe
    pub fn meta(&self, path: &Path) -> Option<ImageMeta> {
        self.entries.get(path).map(|cached| cached.meta)
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.entries.contains_key(path)
    }

    /// 当前占用 / 预算 / 图片条目数，供调试日志输出
    pub fn usage(&self) -> (usize, usize, usize) {
        (self.bytes, self.budget, self.entries.len())
    }

    /// 查指定档位；命中会刷新 LRU
    pub fn get(&mut self, path: &Path, rotation: Rotation, tier: Tier) -> Option<Arc<RenderImage>> {
        self.tick += 1;
        let tick = self.tick;
        let cached = self.entries.get_mut(path)?;
        cached.last_used = tick;
        cached
            .levels
            .get(&(rotation, tier))
            .map(|level| Arc::clone(&level.texture))
    }

    /// 找目标档位、或比它更清晰的已缓存档（只向更清晰借，绝不用糊图上屏）
    ///
    /// 返回 (实际档位, 纹理宽度, 纹理)；全未命中返回 `None`，由调用方解码。
    /// 「切回放大过的图立即显示」靠这一步：fit 需要 1/4，但缓存里只有 1/1 时，
    /// 直接用 1/1 上屏，不重解。
    pub fn available(
        &mut self,
        path: &Path,
        rotation: Rotation,
        tier: Tier,
    ) -> Option<(Tier, u32, Arc<RenderImage>)> {
        self.tick += 1;
        let tick = self.tick;
        let cached = self.entries.get_mut(path)?;
        cached.last_used = tick;
        let mut probe = tier;
        loop {
            if let Some(level) = cached.levels.get(&(rotation, probe)) {
                return Some((probe, level.width, Arc::clone(&level.texture)));
            }
            if probe.0 <= 1 {
                return None;
            }
            probe = probe.clearer();
        }
    }

    /// 写入一个档位，返回需要回收的纹理
    ///
    /// `keep` 是当前正在显示的图，淘汰时永不选中它。
    /// 非 0° 旋转档只留最新角度：旋转可即时重建，存四个角度会吃满预算。
    pub fn insert(
        &mut self,
        path: PathBuf,
        meta: ImageMeta,
        rotation: Rotation,
        tier: Tier,
        texture: Arc<RenderImage>,
        keep: &Path,
    ) -> Vec<Arc<RenderImage>> {
        self.tick += 1;

        let bytes = texture_bytes(&texture);
        let width = texture.size(0).width.0.max(0) as u32;
        let tick = self.tick;
        let cached = self.entries.entry(path).or_insert_with(|| Cached {
            meta,
            levels: HashMap::new(),
            last_used: 0,
        });
        cached.meta = meta;
        cached.last_used = tick;

        let mut dropped = Vec::new();
        // 淘汰同图的其它旋转角度，0° 基准保留（切图/预取仍按 0° 命中）
        if rotation != Rotation::None {
            let stale: Vec<(Rotation, Tier)> = cached
                .levels
                .keys()
                .filter(|(r, _)| *r != Rotation::None && *r != rotation)
                .copied()
                .collect();
            for key in stale {
                if let Some(level) = cached.levels.remove(&key) {
                    self.bytes = self.bytes.saturating_sub(level.bytes);
                    dropped.push(level.texture);
                }
            }
        }

        // 同档位替换：旧纹理也要交回去回收
        if let Some(old) = cached.levels.insert(
            (rotation, tier),
            Level {
                texture,
                width,
                bytes,
            },
        ) {
            self.bytes = self.bytes.saturating_sub(old.bytes);
            dropped.push(old.texture);
        }
        self.bytes += bytes;

        dropped.extend(self.evict(keep));
        dropped
    }

    /// 淘汰到预算以内，跳过 `keep`
    fn evict(&mut self, keep: &Path) -> Vec<Arc<RenderImage>> {
        if self.bytes <= self.budget {
            return Vec::new();
        }

        let mut victims: Vec<(PathBuf, u64)> = self
            .entries
            .iter()
            .filter(|(path, _)| path.as_path() != keep)
            .map(|(path, cached)| (path.clone(), cached.last_used))
            .collect();
        victims.sort_by_key(|(_, last_used)| *last_used);

        let mut dropped = Vec::new();
        for (path, _) in victims {
            if self.bytes <= self.budget {
                break;
            }
            let Some(cached) = self.entries.remove(&path) else {
                continue;
            };
            for (_, level) in cached.levels {
                self.bytes = self.bytes.saturating_sub(level.bytes);
                dropped.push(level.texture);
            }
        }
        dropped
    }
}

/// `RenderImage` 的像素字节数（gpui 统一按 RGBA/BGRA 4 字节存）
fn texture_bytes(texture: &RenderImage) -> usize {
    let size = texture.size(0);
    (size.width.0.max(0) as usize) * (size.height.0.max(0) as usize) * 4
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::{ImageMeta, ScalePlan};
    use gpui::RenderImage;
    use image::RgbaImage;

    fn meta(width: u32, height: u32) -> ImageMeta {
        ImageMeta {
            storage: (width, height),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::Dct,
        }
    }

    /// 造一张指定尺寸的纹理（内容无所谓，只算字节）
    fn texture(width: u32, height: u32) -> Arc<RenderImage> {
        let buffer = RgbaImage::from_raw(width, height, vec![0; (width * height * 4) as usize])
            .expect("尺寸与缓冲一致");
        Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]))
    }

    #[test]
    fn hit_returns_same_texture() {
        let mut cache = ImageCache::new(64 * 1024 * 1024);
        let path = PathBuf::from("a.jpg");
        let texture = texture(64, 64);
        let tier = Tier(4);

        assert!(cache.get(&path, Rotation::None, tier).is_none());
        cache.insert(
            path.clone(),
            meta(256, 256),
            Rotation::None,
            tier,
            Arc::clone(&texture),
            &path,
        );

        let hit = cache.get(&path, Rotation::None, tier).expect("应当命中");
        assert!(Arc::ptr_eq(&hit, &texture));
        // 其它角度互不影响
        assert!(cache.get(&path, Rotation::Cw90, tier).is_none());
    }

    #[test]
    fn available_borrows_clearer_tier_only() {
        let mut cache = ImageCache::new(64 * 1024 * 1024);
        let path = PathBuf::from("a.jpg");
        cache.insert(
            path.clone(),
            meta(8000, 8000),
            Rotation::None,
            Tier(1),
            texture(8000, 8000),
            &path,
        );
        cache.insert(
            path.clone(),
            meta(8000, 8000),
            Rotation::None,
            Tier(2),
            texture(4000, 4000),
            &path,
        );

        // 目标 1/4 未缓存：借更清晰的 1/2 上屏，不重解
        let (tier, width, _) = cache
            .available(&path, Rotation::None, Tier(4))
            .expect("应当命中更清晰的一档");
        assert_eq!((tier, width), (Tier(2), 4000));
        // 目标 1/1 精确命中
        let (tier, width, _) = cache
            .available(&path, Rotation::None, Tier(1))
            .expect("应当命中");
        assert_eq!((tier, width), (Tier(1), 8000));
        // 只缓存了 1/4 时，要 1/2 不能拿糊图顶替
        let mut cache = ImageCache::new(64 * 1024 * 1024);
        cache.insert(
            path.clone(),
            meta(8000, 8000),
            Rotation::None,
            Tier(4),
            texture(2000, 2000),
            &path,
        );
        assert!(cache.available(&path, Rotation::None, Tier(2)).is_none());
        // 角度隔离
        assert!(cache.available(&path, Rotation::Cw90, Tier(4)).is_none());
    }

    #[test]
    fn evicts_least_recently_used_and_keeps_current() {
        // 预算只够 2 张 64×64（各 16 KB）
        let mut cache = ImageCache::new(40 * 1024);
        let a = PathBuf::from("a.jpg");
        let b = PathBuf::from("b.jpg");
        let c = PathBuf::from("c.jpg");

        cache.insert(
            a.clone(),
            meta(64, 64),
            Rotation::None,
            Tier(1),
            texture(64, 64),
            &a,
        );
        cache.insert(
            b.clone(),
            meta(64, 64),
            Rotation::None,
            Tier(1),
            texture(64, 64),
            &b,
        );
        // 摸一下 a（档位 1），让 b 变成最久未用
        assert!(cache.get(&a, Rotation::None, Tier(1)).is_some());

        let dropped = cache.insert(
            c.clone(),
            meta(64, 64),
            Rotation::None,
            Tier(1),
            texture(64, 64),
            &c,
        );

        assert_eq!(dropped.len(), 1, "应当淘汰一张");
        assert!(cache.contains(&a), "刚用过的 a 应保留");
        assert!(cache.contains(&c), "新插入的 c 必须保留");
        assert!(!cache.contains(&b), "最久未用的 b 应被淘汰");
    }

    #[test]
    fn never_evicts_the_kept_path() {
        // 预算连一张都放不下
        let mut cache = ImageCache::new(1024);
        let current = PathBuf::from("current.jpg");

        let dropped = cache.insert(
            current.clone(),
            meta(64, 64),
            Rotation::None,
            Tier(1),
            texture(64, 64),
            &current,
        );

        assert!(cache.contains(&current), "当前显示的图不能被淘汰");
        // 超预算时其它项会被清空，但 keep 保留
        assert!(dropped.is_empty());
    }

    #[test]
    fn replacing_same_width_returns_old_texture() {
        let mut cache = ImageCache::new(64 * 1024 * 1024);
        let path = PathBuf::from("a.jpg");
        let first = texture(32, 32);

        cache.insert(
            path.clone(),
            meta(64, 64),
            Rotation::None,
            Tier(2),
            first,
            &path,
        );
        let dropped = cache.insert(
            path.clone(),
            meta(64, 64),
            Rotation::None,
            Tier(2),
            texture(32, 32),
            &path,
        );

        assert_eq!(dropped.len(), 1, "旧纹理需要回收，否则 atlas 泄漏");
    }

    #[test]
    fn sizes_match_render_image() {
        let texture = texture(100, 50);
        assert_eq!(texture_bytes(&texture), 100 * 50 * 4);
    }

    #[test]
    fn rotation_keeps_base_and_drops_old_angle() {
        let mut cache = ImageCache::new(64 * 1024 * 1024);
        let path = PathBuf::from("a.jpg");
        let m = meta(64, 64);

        cache.insert(
            path.clone(),
            m,
            Rotation::None,
            Tier(2),
            texture(32, 32),
            &path,
        );
        cache.insert(
            path.clone(),
            m,
            Rotation::Cw90,
            Tier(2),
            texture(32, 32),
            &path,
        );
        // 换到 180°：90° 应被淘汰，0° 基准保留
        let dropped = cache.insert(
            path.clone(),
            m,
            Rotation::Cw180,
            Tier(2),
            texture(32, 32),
            &path,
        );

        assert_eq!(dropped.len(), 1, "旧旋转角度需回收");
        assert!(
            cache.get(&path, Rotation::None, Tier(2)).is_some(),
            "0° 基准保留"
        );
        assert!(
            cache.get(&path, Rotation::Cw90, Tier(2)).is_none(),
            "90° 被淘汰"
        );
        assert!(
            cache.get(&path, Rotation::Cw180, Tier(2)).is_some(),
            "新角度在缓存"
        );
    }
}
