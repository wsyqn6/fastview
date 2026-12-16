//! 图片加载：打开、分级解码、上屏与缓存、预取、补档
//!
//! 所有解码都在后台执行，主线程只负责换纹理与回收过期纹理。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Context, PathPromptOptions, Pixels, RenderImage, Size, Window, px, size};

use super::Spike;
use super::theme::{THUMB_BAR_HEIGHT, TITLEBAR_HEIGHT};
use super::window_fit;
use crate::archive::{self, ExtractError};
use crate::decode::{self, ImageMeta, Preview, Rotation};
use crate::text::TextKey;
#[cfg(windows)]
use crate::win;
use crate::{folder, viewer};

/// 等启动预解码的上限：正常一次解码就够，超过就当它失败，别再卡着首图
const PRELOAD_WAIT: Duration = Duration::from_secs(3);

/// 后台 probe + 解码的结果
pub(super) struct Decoded {
    pub(super) meta: ImageMeta,
    pub(super) preview: Preview,
    /// 动图帧序列（仅 GIF 多帧、且未旋转时有）
    pub(super) animation: Option<Vec<decode::AnimationFrame>>,
    pub(super) elapsed: Duration,
}
/// 启动阶段提前解码的首图结果；窗口就绪后按路径与纹理尺寸匹配复用
pub(super) struct Preloaded {
    pub(super) path: PathBuf,
    pub(super) result: Result<Decoded, String>,
}

/// 启动预解码的两段结果：大图先送缩略图占位，再送正式解码
pub(super) enum PreloadMsg {
    Thumb(PathBuf, ImageMeta, Preview),
    Done(Preloaded),
}

/// 预取的相对序号：按翻页方向排优先级
///
/// 连翻时第二张才是「下一张很有可能」，反向一张只用来兜底回头。
fn prefetch_deltas(step: isize) -> Vec<isize> {
    match step {
        1 => vec![1, 2, -1],
        -1 => vec![-1, -2, 1],
        _ => vec![-1, 1],
    }
}

/// 启动预解码线程入口：先送内嵌缩略图，再送正式预览
///
/// 缩略图几毫秒就能拿到，大图解码要几百毫秒。这里不设像素门槛：
/// 小图的正式结果会与缩略图一起进队列，接收端确认「还没解完」才上占位。
pub(super) fn preload_task(path: PathBuf, need: Need, tx: std::sync::mpsc::Sender<PreloadMsg>) {
    let started = Instant::now();
    let meta = match decode::probe(&path) {
        Ok(meta) => meta,
        Err(message) => {
            let _ = tx.send(PreloadMsg::Done(Preloaded {
                path,
                result: Err(message),
            }));
            return;
        }
    };

    if let Some(preview) = decode::thumbnail(&path, &meta, decode::THUMB_SIDE) {
        let _ = tx.send(PreloadMsg::Thumb(path.clone(), meta, preview));
    }

    let (need_px, tier) = need.resolve(&meta, Rotation::None);
    let result = decode::load_preview(&path, &meta, tier, Rotation::None).map(|preview| {
        let animation = decode::is_animated(&path)
            .then(|| decode::animation(&path, need_px))
            .flatten();
        Decoded {
            meta,
            preview,
            animation,
            elapsed: started.elapsed(),
        }
    });
    let _ = tx.send(PreloadMsg::Done(Preloaded { path, result }));
}

/// 解码排队期间generation已变则跳过，省掉无用的后台占用
fn stale<C: gpui::AppContext>(this: &gpui::WeakEntity<Spike>, cx: &C, load_id: u64) -> bool {
    this.read_with(cx, |this, _| this.load_id != load_id)
        .unwrap_or(true)
}

fn size_diff(a: Size<Pixels>, b: Size<Pixels>) -> Pixels {
    let dx: f32 = (a.width - b.width).into();
    let dy: f32 = (a.height - b.height).into();
    px(dx.abs().max(dy.abs()))
}

/// 选档依据：`Fit` 按视口推算，补档 / 旋转复解直接给档位
///
/// 显示尺寸要 probe 之后才知道（竖图在宽窗口下远小于视口宽），
/// 而 probe 要 20~60 ms，不能放在 UI 线程，所以「怎么算」随任务一起进后台。
#[derive(Clone, Copy, Debug)]
pub(super) enum Need {
    Fit {
        viewport: (f32, f32),
        scale_factor: f32,
    },
    Tier(decode::Tier),
}

impl Need {
    /// 解析成（需求宽度, 目标档位）
    ///
    /// `Fit` 需要 probe 后才能算显示尺寸，因此这一步留在解码任务里；
    /// 其余入口已经知道档位，直接透传，避免二次选档。
    fn resolve(self, meta: &ImageMeta, rotation: Rotation) -> (u32, decode::Tier) {
        let (width, _) = decode::display_size(meta, rotation);
        match self {
            Self::Fit {
                viewport,
                scale_factor,
            } => {
                let need = decode::fit_need_px(meta, rotation, viewport, scale_factor);
                let need = need.clamp(1, width.max(1));
                (need, decode::Tier::covering(meta, rotation, need))
            }
            Self::Tier(tier) => (tier.width(meta, rotation).clamp(1, width.max(1)), tier),
        }
    }
}

/// 统一的后台解码：已有 meta 时跳过 probe，按档位解出纹理
pub(super) fn decode_sync(
    path: PathBuf,
    need: Need,
    rotation: Rotation,
    known_meta: Option<ImageMeta>,
) -> Result<Decoded, String> {
    let started = Instant::now();
    let meta = match known_meta {
        Some(meta) => meta,
        None => decode::probe(&path)?,
    };
    let (need_px, tier) = need.resolve(&meta, rotation);
    let preview = decode::load_preview(&path, &meta, tier, rotation)?;
    // 旋转后只转当前帧（动画帧不会跟着转），此时按静态图处理
    let animation = (rotation == Rotation::None && decode::is_animated(&path))
        .then(|| decode::animation(&path, need_px))
        .flatten();
    Ok(Decoded {
        meta,
        preview,
        animation,
        elapsed: started.elapsed(),
    })
}

/// gpui 后台执行器入口；启动预解码在 application() 之前跑，直接用 `decode_sync`
pub(super) async fn decode_task(
    path: PathBuf,
    need: Need,
    rotation: Rotation,
    known_meta: Option<ImageMeta>,
) -> Result<Decoded, String> {
    decode_sync(path, need, rotation, known_meta)
}

impl Spike {
    /// 打开文件对话框（系统原生），选中后在后台解码
    pub(super) fn open_file(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(self.text().t(TextKey::OpenPrompt).into()),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.open_source(path, window, cx))
                .ok();
        })
        .detach();
    }

    /// 单实例转发路径：当前只显示第一条，避免多张同时抢占同一张查看区
    pub(super) fn open_sources(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = paths.into_iter().next() {
            self.open_source(path, window, cx);
        }
    }

    /// 外部路径统一入口：图片、目录、zip 分流
    pub(super) fn open_source(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match folder::input_kind(&path) {
            folder::InputKind::Image => {
                // 包内翻页仍属于当前 zip，不能提前删掉临时目录
                if !self
                    .archive
                    .as_ref()
                    .is_some_and(|archive| archive.contains(&path))
                {
                    self.archive = None;
                }
                self.open_path(path, window, cx, true);
            }
            folder::InputKind::Directory => {
                self.archive = None;
                let Some(folder) = folder::Folder::scan_dir(&path) else {
                    let message = self.text().t(TextKey::NoImages);
                    self.show_error(message, cx);
                    return;
                };
                let first = folder
                    .current()
                    .expect("scanned folder has images")
                    .to_path_buf();
                self.open_path(first, window, cx, true);
            }
            folder::InputKind::Archive => self.open_archive(path, window, cx),
        }
    }

    /// zip 解压放到后台，完成后复用普通图片的打开流程
    fn open_archive(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(first) = self
            .archive
            .as_ref()
            .filter(|archive| archive.source == path)
            .map(|archive| archive.first.clone())
        {
            self.open_path(first, window, cx, true);
            return;
        }

        self.load_id = self.load_id.wrapping_add(1);
        self.loading = true;
        self.error = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { archive::extract_images(&path) })
                .await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(archive) => {
                    let first = archive.first.clone();
                    this.archive = Some(archive);
                    this.open_path(first, window, cx, true);
                }
                Err(ExtractError::NoImages) => {
                    let message = this.text().t(TextKey::NoImages);
                    this.show_error(message, cx);
                }
                Err(ExtractError::Failed(message)) => {
                    crate::spike_log!("[SPIKE] open archive failed: {message}");
                    let message = this.text().t(TextKey::ArchiveFailed);
                    this.show_error(message, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn show_error(&mut self, message: &str, cx: &mut Context<Self>) {
        self.loading = false;
        self.error = Some(message.to_string());
        cx.notify();
    }

    /// 首张图片纹理就绪打点；与 first frame 分开，便于区分解码和渲染成本
    fn log_first_image(&mut self, source: &str) {
        if self.first_image_logged {
            return;
        }
        self.first_image_logged = true;
        crate::spike_log!(
            "[SPIKE] first image ready after {} ms · {source}",
            self.started_at.elapsed().as_millis()
        );
    }

    /// 启动阶段预解码可能在窗口就绪后几十毫秒才结束，先接住接收端，
    /// 首个 `open_path` 会等它，避免同一张图再解一遍（实测多花 496 ms）
    pub(super) fn set_preload_source(
        &mut self,
        path: PathBuf,
        rx: std::sync::mpsc::Receiver<PreloadMsg>,
    ) {
        self.preload_rx = Some((path, rx));
    }

    /// 首图后的预取延后，避免和启动/首帧抢 CPU；切图仍立即预取
    fn maybe_prefetch(&mut self, first_image: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !first_image {
            self.prefetch_neighbors(window, cx);
            return;
        }
        let load_id = self.load_id;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.load_id == load_id {
                    this.prefetch_neighbors(window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// 解码结果上屏：预解码与常规后台解码共用，避免重复逻辑
    fn present_decoded(
        &mut self,
        path: PathBuf,
        decoded: Decoded,
        fit_window: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        source: &str,
    ) {
        let Decoded {
            meta,
            preview,
            animation,
            elapsed,
        } = decoded;
        let name = folder::file_name(&path).to_string();
        let display = meta.display_size();
        let level = preview.tier.0;
        let backend = preview.backend;
        let tex_size = (preview.width(), preview.height());
        let tex_mb = preview.byte_len() as f64 / 1_048_576.0;
        let first_image = !self.first_image_logged;

        self.view = Default::default();
        self.error = None;
        let tier = preview.tier;
        let texture = viewer::texture(preview);
        let animation = animation.map(viewer::animation);
        let animated = animation.is_some();
        let scalable = meta.scalable();
        self.present_with(
            path.clone(),
            meta,
            Rotation::None,
            Some(tier),
            texture,
            scalable && !animated,
            animation,
            window,
            cx,
        );
        if animated {
            self.start_animation(path, cx);
        }
        self.log_first_image(source);
        self.maybe_fit_window(fit_window, window, cx);
        crate::spike_log!(
            "[SPIKE] {name} → {}x{} level 1/{level} via {backend} in {} ms, texture {}x{} {tex_mb:.2} MB{} · {source}",
            display.0,
            display.1,
            elapsed.as_millis(),
            tex_size.0,
            tex_size.1,
            if animated { ", animated" } else { "" }
        );
        self.maybe_prefetch(first_image, window, cx);
    }

    pub(super) fn toggle_auto_window_size(&mut self, cx: &mut Context<Self>) {
        self.settings.auto_window_size = !self.settings.auto_window_size;
        self.window_fit_enabled = self.settings.auto_window_size;
        self.settings.save();
        cx.notify();
    }

    /// 仅在显式打开时调整窗口；用户改过尺寸后本会话不再自动调整
    fn maybe_fit_window(&mut self, fit: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !fit || !self.window_fit_enabled || window.is_fullscreen() {
            return;
        }
        let current = window.bounds().size;
        if let Some(last) = self.last_auto_size
            && size_diff(current, last) > px(2.0)
        {
            self.window_fit_enabled = false;
            return;
        }

        let Some(image) = self
            .image
            .as_ref()
            .map(|image| image.logical_size(window.scale_factor()))
        else {
            return;
        };
        let Some(work) = window
            .display(cx)
            .or_else(|| cx.primary_display())
            .map(|display| display.visible_bounds().size)
        else {
            return;
        };
        let chrome_height = TITLEBAR_HEIGHT
            + if self.show_thumbs {
                THUMB_BAR_HEIGHT
            } else {
                0.0
            };
        let chrome = px(chrome_height);
        let Some(target) =
            // 下限保证浮层与标题栏不会挤乱；系统最小尺寸仍允许手动缩到更小
            window_fit::target_size(image, work, chrome, size(px(560.0), px(480.0)))
        else {
            return;
        };
        self.last_auto_size = Some(target);
        if size_diff(current, target) <= px(2.0) {
            return;
        }
        window.resize(target);
        #[cfg(windows)]
        win::center_window(self.hwnd);
    }

    /// 后台分级解码并替换当前图片
    pub(super) fn open_path(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
        fit_window: bool,
    ) {
        self.load_id = self.load_id.wrapping_add(1);
        let load_id = self.load_id;
        self.loading = true;
        self.error = None;
        self.sharpen = None;
        self.sharpen_failed = None;
        self.sync_folder(&path, window, cx);
        self.note_step_direction();

        let view = self.view_size(window);
        let viewport = (f32::from(view.width), f32::from(view.height));
        let scale_factor = window.scale_factor();

        // 启动阶段预解码：还没结束就等它（线程早在进程启动时就跑了），
        // 直接丢掉再解一遍等于白花一次解码
        let waiting = match &self.preload_rx {
            Some((target, _)) if target == &path => self.preload_rx.take().map(|(_, rx)| rx),
            _ => None,
        };

        // 缓存命中：连 probe 都省掉；有够清晰的已解码纹理就直接复用，不白解一张粗档
        // 动图不走缓存：缓存里只有首帧，命中会变成静态图，反而破坏播放
        if !decode::is_animated(&path)
            && let Some(meta) = self.cache.meta(&path)
        {
            let need_px = self.fit_need_px(&meta, window);
            let tier = decode::Tier::covering(&meta, Rotation::None, need_px);
            if let Some((tier, width, texture)) = self.cache.available(&path, Rotation::None, tier)
            {
                crate::spike_log!(
                    "[SPIKE] {} hit cache {width}px ({}x{})",
                    folder::file_name(&path),
                    meta.storage.0,
                    meta.storage.1
                );
                self.loading = false;
                self.view = viewer::ViewState::default();
                let first_image = !self.first_image_logged;
                self.present_cached(path, meta, Rotation::None, tier, texture, window, cx);
                self.log_first_image("cache hit");
                self.maybe_fit_window(fit_window, window, cx);
                self.maybe_prefetch(first_image, window, cx);
                return;
            }
        }

        crate::spike_log!(
            "[SPIKE] loading {} (viewport {}x{} @{}x)",
            path.display(),
            viewport.0,
            viewport.1,
            scale_factor
        );
        cx.notify();

        cx.spawn(async move |this, cx| {
            // 排队期间已被更新的请求取代：直接跳过，不占后台解码线程
            if stale(&this, cx, load_id) {
                return;
            }

            // 预解码已在跑：等它的结果，比另起一次解码快一整次解码时间
            let mut preloaded = None;
            if let Some(rx) = waiting {
                let deadline = Instant::now() + PRELOAD_WAIT;
                // 缩略图先存着：队列里若已有正式结果，就没必要闪一张糊图
                let mut thumb = None;
                loop {
                    match rx.try_recv() {
                        Ok(PreloadMsg::Thumb(p, meta, preview)) => thumb = Some((p, meta, preview)),
                        Ok(PreloadMsg::Done(done)) => {
                            preloaded = Some(done);
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {
                            // 队列排空才说明正式结果还没到，此时占位才有价值；
                            // 小图的 Thumb 与 Done 会同时到达，走不到这个分支
                            if let Some((p, meta, preview)) = thumb.take()
                                && p == path
                            {
                                this.update_in(cx, |this, window, cx| {
                                    if this.load_id == load_id && this.image.is_none() {
                                        this.present_thumb(p, meta, preview, window, cx);
                                    }
                                })
                                .ok();
                            }
                            if Instant::now() >= deadline {
                                break;
                            }
                            cx.background_executor()
                                .timer(Duration::from_millis(5))
                                .await;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                    }
                }
            }
            let reused = preloaded.and_then(|preloaded| match preloaded.result {
                Ok(decoded) if preloaded.path == path => {
                    let need =
                        decode::fit_need_px(&decoded.meta, Rotation::None, viewport, scale_factor);
                    // 预解码那一档够不够覆盖最终视口：够就复用，省掉一次整图解码
                    let want = decode::Tier::covering(&decoded.meta, Rotation::None, need);
                    if decoded.preview.tier <= want {
                        Some(decoded)
                    } else {
                        crate::spike_log!("[SPIKE] preload too small, re-decoding");
                        None
                    }
                }
                Ok(_) => {
                    crate::spike_log!("[SPIKE] preload too small, re-decoding");
                    None
                }
                Err(message) => {
                    crate::spike_log!("[SPIKE] preload failed: {message}");
                    None
                }
            });

            let (result, source) = match reused {
                Some(decoded) => (Ok(decoded), "preloaded"),
                None => (
                    cx.background_executor()
                        .spawn(decode_task(
                            path.clone(),
                            Need::Fit {
                                viewport,
                                scale_factor,
                            },
                            Rotation::None,
                            None,
                        ))
                        .await,
                    "decoded",
                ),
            };

            this.update_in(cx, |this, window, cx| {
                // 已被更新的请求取代
                if this.load_id != load_id {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(decoded) => {
                        this.present_decoded(path, decoded, fit_window, window, cx, source);
                    }
                    Err(message) => {
                        this.error = Some(message);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// 上一张 / 下一张（循环）
    pub(super) fn step_image(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(folder) = self.folder.as_mut() else {
            return;
        };
        let Some(path) = folder.step(forward).map(|path| path.to_path_buf()) else {
            return;
        };
        self.open_path(path, window, cx, false);
    }

    /// 跳到目录第一张 / 最后一张
    pub(super) fn jump_image(
        &mut self,
        last: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = {
            let Some(folder) = self.folder.as_mut() else {
                return;
            };
            if folder.files.is_empty() {
                return;
            }
            let index = if last { folder.files.len() - 1 } else { 0 };
            if index == folder.index {
                return;
            }
            folder.index = index;
            folder.current().map(|path| path.to_path_buf())
        };
        let Some(path) = path else {
            return;
        };
        self.open_path(path, window, cx, false);
    }

    /// 旋转当前图片；切图时角度会重置为 0°
    pub(super) fn rotate(&mut self, clockwise: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(current) = self.image.as_ref() else {
            return;
        };
        let path = current.path.clone();
        let rotation = current.rotation.step(clockwise);
        if rotation == current.rotation {
            return;
        }
        // 提前克隆纹理与元信息，结束对 self.image 的借用（后面要可变借用 self）
        let source = Arc::clone(&current.image);
        // 动图不进缓存，meta 只能从当前图取；否则按 R 会直接返回
        let meta = current.meta;
        self.touch_status(cx);

        // 任何旋转都作废旧任务；连续按 R 时只保留最后一次
        self.rotate_id = self.rotate_id.wrapping_add(1);
        let rotate_id = self.rotate_id;

        // 90° 旋转会交换显示宽高，档位也随角度变化；查缓存必须用新角度的档位，
        // 否则来回旋转永远不命中。
        let need_px = self.fit_need_px_for(&meta, rotation, window);
        let tier = decode::Tier::covering(&meta, rotation, need_px);

        // 命中缓存：直接换纹理。不能再走 present，否则同一个 Arc 会被当成旧档位回收
        if let Some((tier, width, texture)) = self.cache.available(&path, rotation, tier) {
            // 旋转后只转当前帧，动画帧不跟着转，按静态图处理
            self.set_image(
                viewer::LoadedImage {
                    path,
                    image: texture,
                    meta,
                    pixel_size: decode::display_size(&meta, rotation),
                    tex_width: width,
                    tier: Some(tier),
                    rotation,
                    scalable: meta.scalable(),
                    animation: None,
                },
                window,
                cx,
            );
            self.view = viewer::ViewState::default();
            cx.notify();
            return;
        }

        let name = folder::file_name(&path);

        // 即时旋转当前纹理：90° 像素重排 ~20ms，远快于重解全图 120ms
        // 走 present 让纹理纳入缓存管理（否则 atlas 无法回收）；档位沿用它在新
        // 角度下的实际宽度，下一帧 apply_step 会按目标角度继续补档。
        if let Some(rotated) = viewer::rotate_texture(&source, clockwise) {
            let rotated_width = rotated.size(0).width.0.max(0) as u32;
            let tier = decode::Tier::of_width(&meta, rotation, rotated_width);
            crate::spike_log!("[SPIKE] {name} rotated to {rotation:?} (instant texture)");
            self.view = viewer::ViewState::default();
            self.present(
                path.clone(),
                meta,
                rotation,
                tier,
                Arc::new(rotated),
                window,
                cx,
            );
            return;
        }

        // 纹理字节不可用（理论上不会发生）：退回原始重解路径，meta 可复用
        let load_id = self.load_id;
        cx.spawn(async move |this, cx| {
            if this
                .read_with(cx, |this, _| {
                    this.rotate_id != rotate_id || this.load_id != load_id
                })
                .unwrap_or(true)
            {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(decode_task(
                    path.clone(),
                    Need::Tier(tier),
                    rotation,
                    Some(meta),
                ))
                .await;

            this.update_in(cx, |this, window, cx| {
                if this.rotate_id != rotate_id || this.load_id != load_id {
                    return;
                }
                let Ok(Decoded { meta, preview, .. }) = result else {
                    return;
                };
                let tier = preview.tier;
                let texture = viewer::texture(preview);
                this.view = viewer::ViewState::default();
                this.present(path, meta, rotation, tier, texture, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// 命中缓存的纹理上屏：纹理已在 cache 中且 LRU 已刷新，
    /// 绝不能再走 present（同 key 替换会把正在上屏的 Arc 当成旧纹理 drop_image）。
    fn present_cached(
        &mut self,
        path: PathBuf,
        meta: ImageMeta,
        rotation: Rotation,
        tier: decode::Tier,
        texture: Arc<RenderImage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tex_width = texture.size(0).width.0.max(0) as u32;
        let refresh_info = self
            .photo_info
            .as_ref()
            .and_then(|state| (state.path != path).then(|| path.clone()));
        let changed = self
            .image
            .as_ref()
            .is_none_or(|current| current.path != path);
        self.set_image(
            viewer::LoadedImage {
                path,
                image: texture,
                meta,
                pixel_size: decode::display_size(&meta, rotation),
                tex_width,
                tier: Some(tier),
                rotation,
                scalable: meta.scalable(),
                animation: None,
            },
            window,
            cx,
        );
        if changed {
            self.touch_status(cx);
        }
        if let Some(path) = refresh_info {
            self.refresh_photo_info(path, cx);
        }
        self.maybe_log_memory();
        cx.notify();
    }

    fn present(
        &mut self,
        path: PathBuf,
        meta: ImageMeta,
        rotation: Rotation,
        tier: decode::Tier,
        texture: Arc<RenderImage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scalable = meta.scalable();
        self.present_with(
            path,
            meta,
            rotation,
            Some(tier),
            texture,
            scalable,
            None,
            window,
            cx,
        );
    }

    /// 上屏启动占位：缩略图不是档位（`tier=None`），既不进缓存也不触发换档
    fn present_thumb(
        &mut self,
        path: PathBuf,
        meta: ImageMeta,
        preview: Preview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        crate::spike_log!(
            "[SPIKE] placeholder {}x{} · {}",
            preview.width(),
            preview.height(),
            folder::file_name(&path)
        );
        let texture = viewer::texture(preview);
        self.present_with(
            path,
            meta,
            Rotation::None,
            None,
            texture,
            false,
            None,
            window,
            cx,
        );
    }

    /// 替换当前图片，并回收旧动图帧与占位缩略图
    ///
    /// 两者都不在缓存里（`tier=None`），不会随淘汰释放，必须在这里 `drop_image`，
    /// 否则 gpui atlas 会一直留着那几张纹理。
    ///
    /// 过渡规则见 [`fade_kind`]；占位缩略图垫底时延后到淡入结束回收。
    fn set_image(
        &mut self,
        next: viewer::LoadedImage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = self.image.take();
        self.clear_underlay(window);

        let kind = previous
            .as_ref()
            .map_or(FadeKind::None, |old| fade_kind(old, &next));
        if let Some(old) = previous {
            match kind {
                FadeKind::Cross { defer_drop } => {
                    self.image_underlay = Some((Arc::clone(&old.image), defer_drop));
                }
                _ => {
                    if let Some(animation) = old.animation {
                        for frame in animation.frames {
                            let _ = window.drop_image(frame);
                        }
                    } else if old.tier.is_none() {
                        let _ = window.drop_image(old.image);
                    }
                }
            }
        }
        self.image = Some(next);
        if kind != FadeKind::None {
            self.fade_active = true;
            self.fade_seq = self.fade_seq.wrapping_add(1);
            self.start_fade_timer(cx);
        } else {
            // 不过渡的新图应立即全不透明；旧过渡的定时器会在后续检查中自行退出
            self.fade_active = false;
        }
    }

    /// 回收垫底过渡纹理：只有占位缩略图这类不进缓存的纹理需要显式 drop
    fn clear_underlay(&mut self, window: &mut Window) {
        if let Some((texture, drop_after)) = self.image_underlay.take()
            && drop_after
        {
            let _ = window.drop_image(texture);
        }
    }

    /// 淡入时长到达后移除垫底纹理并停掉过渡态（动画帧随之停止）
    fn start_fade_timer(&mut self, cx: &mut Context<Self>) {
        let seq = self.fade_seq;
        cx.spawn(async move |this, cx| {
            // 多等一帧，确保不透明度到 1 之后再撤掉垫底纹理
            cx.background_executor()
                .timer(super::IMAGE_FADE + Duration::from_millis(16))
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.fade_seq != seq || !this.fade_active {
                    return;
                }
                this.fade_active = false;
                this.clear_underlay(window);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 上屏并写入缓存：`self.image` 与缓存持有同一个 `Arc`
    ///
    /// 纹理的回收责任从这里转到缓存：淘汰时才 `drop_image`，
    /// 这正是「切回看过的图零成本」的前提。
    /// `tier=None`（占位缩略图、动图）不进缓存：它们不是档位，也每帧都要换。
    fn present_with(
        &mut self,
        path: PathBuf,
        meta: ImageMeta,
        rotation: Rotation,
        tier: Option<decode::Tier>,
        texture: Arc<RenderImage>,
        scalable: bool,
        animation: Option<viewer::Animation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tex_width = texture.size(0).width.0.max(0) as u32;
        let tier = if animation.is_some() { None } else { tier };
        let refresh_info = self
            .photo_info
            .as_ref()
            .and_then(|state| (state.path != path).then(|| path.clone()));
        let dropped = match tier {
            Some(tier) => self.cache.insert(
                path.clone(),
                meta,
                rotation,
                tier,
                Arc::clone(&texture),
                &path,
            ),
            None => Vec::new(),
        };
        // 换图才重放状态徽标淡入；补清晰档位 / 旋转时不动
        let changed = self
            .image
            .as_ref()
            .is_none_or(|current| current.path != path);
        let texture = match &animation {
            Some(animation) => Arc::clone(&animation.frames[0]),
            None => texture,
        };
        self.set_image(
            viewer::LoadedImage {
                path,
                image: texture,
                meta,
                pixel_size: decode::display_size(&meta, rotation),
                tex_width,
                tier,
                rotation,
                scalable,
                animation,
            },
            window,
            cx,
        );
        if changed {
            // 换图后重新显示状态栏，并重置自动淡出计时
            self.touch_status(cx);
        }
        for image in dropped {
            let _ = window.drop_image(image);
        }
        if let Some(path) = refresh_info {
            self.refresh_photo_info(path, cx);
        }
        self.maybe_log_memory();
        cx.notify();
    }

    /// 动图按帧延时循环推进；换图 / 旋转 / 关闭动画后自行退出
    fn start_animation(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let Some(frames) = self
            .image
            .as_ref()
            .and_then(|image| image.animation.as_ref())
            .map(|animation| animation.frames.len())
        else {
            return;
        };
        if frames < 2 {
            return;
        }
        let load_id = self.load_id;

        cx.spawn(async move |this, cx| {
            loop {
                let next = this
                    .update(cx, |this, _| {
                        let image = this.image.as_ref().filter(|image| image.path == path)?;
                        let animation = image.animation.as_ref()?;
                        Some(animation.delays[animation.index.min(animation.delays.len() - 1)])
                    })
                    .ok()
                    .flatten();
                let Some(delay) = next else {
                    break;
                };
                cx.background_executor().timer(delay).await;

                let keep_going = this
                    .update_in(cx, |this, _, cx| {
                        if this.load_id != load_id {
                            return false;
                        }
                        let Some(image) = this.image.as_mut() else {
                            return false;
                        };
                        if image.path != path {
                            return false;
                        }
                        let Some(animation) = image.animation.as_mut() else {
                            return false;
                        };
                        if animation.frames.len() < 2 {
                            return false;
                        }
                        animation.index = (animation.index + 1) % animation.frames.len();
                        image.image = Arc::clone(&animation.frames[animation.index]);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// 根据目录序号跳变推导翻页方向，供预取排优先级
    ///
    /// 环绕翻页时序号差值接近 ±n，按最短方向修正，否则「最后一张 → 第一张」
    /// 会被误判成后退。
    fn note_step_direction(&mut self) {
        let Some(folder) = self.folder.as_ref() else {
            return;
        };
        let (last_dir, last_index) = &self.last_index;
        self.last_step = if last_dir.as_deref() == Some(folder.dir.as_path()) {
            let n = folder.files.len() as isize;
            let mut delta = folder.index as isize - *last_index as isize;
            if n > 1 {
                if delta > n / 2 {
                    delta -= n;
                } else if delta < -(n / 2) {
                    delta += n;
                }
            }
            // 只有相邻翻页才更新方向；缩略图跳转这类大跨度动作沿用上次方向
            if delta.abs() == 1 {
                delta
            } else {
                self.last_step
            }
        } else {
            0
        };
        self.last_index = (Some(folder.dir.clone()), folder.index);
    }

    /// 预取前后各一张，让连续翻页变成瞬时
    fn prefetch_neighbors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(folder) = self.folder.as_ref() else {
            return;
        };
        let view = self.view_size(window);
        let viewport = (f32::from(view.width), f32::from(view.height));
        let scale_factor = window.scale_factor();
        let load_id = self.load_id;

        // 顺序即解码优先级：先解用户最可能看的那张，反向只留一张兜底
        let mut targets: Vec<PathBuf> = Vec::new();
        for delta in prefetch_deltas(self.last_step) {
            let Some(path) = folder.peek(delta) else {
                continue;
            };
            let path = path.to_path_buf();
            // 目录很小时多个序号会指向同一张，去重避免重复解码；
            // 动图不进缓存，预取它只会白解一帧，直接跳过
            if decode::is_animated(&path)
                || self.cache.contains(&path)
                || self.prefetching.contains(&path)
                || targets.contains(&path)
            {
                continue;
            }
            targets.push(path);
        }
        if targets.is_empty() {
            return;
        }
        for path in &targets {
            self.prefetching.insert(path.clone());
        }

        cx.spawn(async move |this, cx| {
            for path in targets {
                // 已翻页：跳过解码，但仍进 update_in 清 prefetching 标志
                let result = if stale(&this, cx, load_id) {
                    None
                } else {
                    let started = Instant::now();
                    let decoded = cx
                        .background_executor()
                        .spawn(decode_task(
                            path.clone(),
                            Need::Fit {
                                viewport,
                                scale_factor,
                            },
                            Rotation::None,
                            None,
                        ))
                        .await;
                    Some((decoded, started))
                };

                this.update_in(cx, |this, window, cx| {
                    this.prefetching.remove(&path);
                    let Some((Ok(Decoded { meta, preview, .. }), started)) = result else {
                        return;
                    };
                    // 用户已经切到这张了：由正常路径接管，别用预取结果顶掉在用纹理
                    if this.image.as_ref().is_some_and(|image| image.path == path) {
                        return;
                    }
                    let tier = preview.tier;
                    let width = preview.width();
                    let texture = viewer::texture(preview);
                    let keep = this
                        .image
                        .as_ref()
                        .map(|image| image.path.clone())
                        .unwrap_or_default();

                    let dropped =
                        this.cache
                            .insert(path.clone(), meta, Rotation::None, tier, texture, &keep);
                    for image in dropped {
                        let _ = window.drop_image(image);
                    }
                    crate::spike_log!(
                        "[SPIKE] prefetched {} {width}px in {} ms",
                        folder::file_name(&path),
                        started.elapsed().as_millis()
                    );
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// 按当前需求换档（唯一入口）
    ///
    /// 触发点在 `render`：窗口缩放、全屏、模式切换、滚轮缩放都会反映到
    /// `scale()` 上，不必在每个入口分别调用。决策本身是 `LoadedImage::step`
    /// 的纯函数：升档要解码（缓存命中则直接换），降档只换缓存纹理，
    /// 两者之间留 7% 死区，边界不会来回切。
    pub(super) fn apply_step(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(image) = self.image.as_ref() else {
            return;
        };
        let view = self.view_size(window);
        let base = image.logical_size(window.scale_factor());
        let need_px = (image.pixel_size.0 as f32 * self.view.scale(view, base))
            .round()
            .max(1.0) as u32;
        let step = image.step(need_px);
        let current = image.tier;
        let path = image.path.clone();
        let rotation = image.rotation;

        match step {
            viewer::Step::Hold => {}
            viewer::Step::Present(want) => {
                let Some(meta) = self.cache.meta(&path) else {
                    return;
                };
                // 缓存里可能只有更清晰的一档：借来上屏，绝不解码
                let Some((tier, width, texture)) = self.cache.available(&path, rotation, want)
                else {
                    return;
                };
                // 命中的就是当前这张：不能再 present，否则每帧都会重绘
                if Some(tier) == current {
                    return;
                }
                crate::spike_log!(
                    "[SPIKE] {} switched to {width}px (need {need_px}px)",
                    folder::file_name(&path)
                );
                self.present_cached(path, meta, rotation, tier, texture, window, cx);
            }
            viewer::Step::Decode(want) => {
                self.decode_tier(path, rotation, want, need_px, window, cx);
            }
        }
    }

    /// 补一张更清晰的档位：缓存命中直接换纹理，否则后台解码
    ///
    /// 同一张图同一角度只跑一个任务：连续缩放可能连跨两档，串行比并发解两张
    /// 更省内存；`sharpen` 记录在途档位，`sharpen_failed` 记住失败档避免每帧重试。
    fn decode_tier(
        &mut self,
        path: PathBuf,
        rotation: Rotation,
        tier: decode::Tier,
        need_px: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .sharpen
            .as_ref()
            .is_some_and(|(p, r, _)| p == &path && *r == rotation)
        {
            return;
        }
        if self
            .sharpen_failed
            .as_ref()
            .is_some_and(|(p, r, t)| p == &path && *r == rotation && *t == tier)
        {
            return;
        }

        self.sharpen = Some((path.clone(), rotation, tier));
        let load_id = self.load_id;
        let known_meta = self.cache.meta(&path);

        // 翻页往返时同档可能已缓存：命中直接换纹理，省掉后台全解码
        if let Some(meta) = known_meta
            && let Some((tier, width, texture)) = self.cache.available(&path, rotation, tier)
        {
            crate::spike_log!(
                "[SPIKE] {} sharpen hit cache {width}px",
                folder::file_name(&path)
            );
            self.sharpen = None;
            self.present_cached(path, meta, rotation, tier, texture, window, cx);
            return;
        }

        crate::spike_log!(
            "[SPIKE] sharpening to level 1/{} (need {need_px}px)",
            tier.0
        );

        cx.spawn(async move |this, cx| {
            // 排队期间已切图：清掉在途标志，让新图的补档不受阻
            if stale(&this, cx, load_id) {
                this.update(cx, |this, cx| {
                    if this.sharpen.as_ref() == Some(&(path.clone(), rotation, tier)) {
                        this.sharpen = None;
                    }
                    cx.notify();
                })
                .ok();
                return;
            }
            let result = cx
                .background_executor()
                .spawn(decode_task(
                    path.clone(),
                    Need::Tier(tier),
                    rotation,
                    known_meta,
                ))
                .await;

            this.update_in(cx, |this, window, cx| {
                // 只有仍是在途档位才落地：缩放中途发起的新档会覆盖 sharpen，
                // 此时旧结果既不能清标志也不能上屏（否则反向降档）
                let key = (path.clone(), rotation, tier);
                if this.sharpen.as_ref() != Some(&key) {
                    return;
                }
                this.sharpen = None;
                // 旋转后旧角度的补档结果不能覆盖新纹理
                if !this
                    .image
                    .as_ref()
                    .is_some_and(|image| image.path == path && image.rotation == rotation)
                {
                    return;
                }
                match result {
                    Ok(Decoded {
                        meta,
                        preview,
                        elapsed,
                        ..
                    }) => {
                        let tier = preview.tier;
                        let tex_size = (preview.width(), preview.height());
                        let tex_mb = preview.byte_len() as f64 / 1_048_576.0;
                        let texture = viewer::texture(preview);
                        this.present(path, meta, rotation, tier, texture, window, cx);
                        crate::spike_log!(
                            "[SPIKE] sharpened to level 1/{} in {} ms, texture {}x{} {tex_mb:.2} MB · {}",
                            tier.0,
                            elapsed.as_millis(),
                            tex_size.0,
                            tex_size.1,
                            this.mem_usage()
                        );
                    }
                    // 补档失败保持原图，不打扰用户；记下精确档避免每帧重试
                    Err(_) => {
                        this.sharpen_failed = Some(key);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }
}

/// 上屏过渡类型：决定是否淡入、是否把旧纹理垫在下面
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FadeKind {
    /// 不播放动画（首次开图、旋转、降档、动图）
    None,
    /// 只让新图淡入（切图）
    In,
    /// 旧纹理垫底交叉淡入（补档 / 占位→真图）；`defer_drop` 表示旧纹理需延迟回收
    Cross { defer_drop: bool },
}

/// 判定旧图 → 新图的过渡
///
/// - 切图（路径变化）：只让新图淡入，旧图立即清理；
/// - 同图同角度换纹理：更清晰的档位（补档）或占位缩略图升级才交叉淡入；
/// - 降档、旋转改几何、动图不走过渡。
fn fade_kind(old: &viewer::LoadedImage, next: &viewer::LoadedImage) -> FadeKind {
    // 动图换帧不走过渡：淡入中的首帧会随帧重绘反复起动画
    if old.animation.is_some() || next.animation.is_some() {
        return FadeKind::None;
    }
    if old.path != next.path {
        return FadeKind::In;
    }
    let same_geometry = old.rotation == next.rotation;
    if !same_geometry {
        return FadeKind::None;
    }
    if old.tier.is_none() && next.tier.is_some() {
        return FadeKind::Cross { defer_drop: true };
    }
    let sharpen = old
        .tier
        .is_some_and(|old_tier| next.tier.is_some_and(|next_tier| next_tier < old_tier));
    if sharpen {
        FadeKind::Cross { defer_drop: false }
    } else {
        FadeKind::None
    }
}

#[cfg(test)]
mod tests {
    use super::{FadeKind, fade_kind, prefetch_deltas};
    use crate::decode::{ImageMeta, Rotation, ScalePlan, Tier};
    use crate::viewer::LoadedImage;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn loaded(path: &str, rotation: Rotation, tier: Option<Tier>) -> LoadedImage {
        let meta = ImageMeta {
            storage: (4000, 3000),
            orientation: image::metadata::Orientation::NoTransforms,
            plan: ScalePlan::Dct,
        };
        let buffer = image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 255]));
        LoadedImage {
            path: PathBuf::from(path),
            image: Arc::new(gpui::RenderImage::new(vec![image::Frame::new(buffer)])),
            meta,
            pixel_size: (4000, 3000),
            tex_width: 1000,
            tier,
            rotation,
            scalable: true,
            animation: None,
        }
    }

    #[test]
    fn prefetch_follows_page_direction() {
        // 连翻下一页：下一张、第二张，反向前一张兜底
        assert_eq!(prefetch_deltas(1), vec![1, 2, -1]);
        assert_eq!(prefetch_deltas(-1), vec![-1, -2, 1]);
        // 首次打开没有方向信息，只补前后各一张
        assert_eq!(prefetch_deltas(0), vec![-1, 1]);
    }

    #[test]
    fn fade_kind_covers_switch_sharpen_rotate_and_placeholder() {
        let coarse = loaded("a.jpg", Rotation::None, Some(Tier(2)));
        let fine = loaded("a.jpg", Rotation::None, Some(Tier(1)));
        let other = loaded("b.jpg", Rotation::None, Some(Tier(2)));
        let rotated = loaded("a.jpg", Rotation::Cw90, Some(Tier(2)));
        let placeholder = loaded("a.jpg", Rotation::None, None);

        // 切图：只淡入新图
        assert_eq!(fade_kind(&coarse, &other), FadeKind::In);
        // 同图升档：旧纹理垫底，缓存纹理不用额外回收
        assert_eq!(
            fade_kind(&coarse, &fine),
            FadeKind::Cross { defer_drop: false }
        );
        // 降档：不过渡，避免无意义动画帧
        assert_eq!(fade_kind(&fine, &coarse), FadeKind::None);
        // 旋转改几何：不交叉淡入
        assert_eq!(fade_kind(&coarse, &rotated), FadeKind::None);
        // 占位缩略图 → 真图：垫底且旧纹理延迟回收
        assert_eq!(
            fade_kind(&placeholder, &fine),
            FadeKind::Cross { defer_drop: true }
        );
        // 动图（进或出）都不过渡
        let mut gif = loaded("a.gif", Rotation::None, Some(Tier(2)));
        gif.animation = Some(crate::viewer::Animation {
            frames: vec![Arc::clone(&gif.image)],
            delays: vec![std::time::Duration::from_millis(100)],
            index: 0,
        });
        assert_eq!(fade_kind(&coarse, &gif), FadeKind::None);
        assert_eq!(fade_kind(&gif, &other), FadeKind::None);
        assert_eq!(fade_kind(&gif, &coarse), FadeKind::None);
    }
}
