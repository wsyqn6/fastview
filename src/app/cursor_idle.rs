//! 光标自动隐藏：鼠标静止在图片区后隐藏，移动 / 点击 / 滚轮时恢复
//!
//! 复用「截止时间 + 单任务循环」：活动只推迟截止时间，不重复起任务；
//! 到期只改一次 Win32 光标，不触发重绘、不常驻刷帧。

use std::time::{Duration, Instant};

use gpui::{Context, Pixels, Point, Window};

use super::Spike;

/// 鼠标静止多久后隐藏光标
const CURSOR_IDLE_DELAY: Duration = Duration::from_millis(2000);
/// 无边框模式顶部拖动窄条高度（与 pane 一致）
const BORDERLESS_STRIP: f32 = 8.0;

impl Spike {
    /// 鼠标活动：记录位置、恢复光标并重置自动隐藏计时
    pub(super) fn touch_cursor(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.cursor_pos = Some(position);
        self.show_cursor();
        self.arm_cursor_idle(cx);
    }

    /// 立即显示被空闲隐藏的光标（不改变计时；浮层打开 / 失焦用）
    pub(super) fn show_cursor(&mut self) {
        #[cfg(windows)]
        crate::win::show_cursor_idle();
    }

    /// 窗口失焦：恢复光标并停止本轮隐藏计时
    pub(super) fn cancel_cursor_idle(&mut self) {
        self.cursor_deadline = None;
        self.cursor_timer_gen = self.cursor_timer_gen.wrapping_add(1);
        self.show_cursor();
    }

    fn arm_cursor_idle(&mut self, cx: &mut Context<Self>) {
        let need_timer = self.cursor_deadline.is_none();
        self.cursor_deadline = Some(Instant::now() + CURSOR_IDLE_DELAY);
        if need_timer {
            self.start_cursor_timer(cx);
        }
    }

    /// 与状态栏定时器同一模式：单任务等到截止时间，活动只推后时间
    fn start_cursor_timer(&mut self, cx: &mut Context<Self>) {
        self.cursor_timer_gen = self.cursor_timer_gen.wrapping_add(1);
        let timer_gen = self.cursor_timer_gen;
        cx.spawn(async move |this, cx| {
            while let Ok((gen_now, deadline)) = this.read_with(cx, |state, _| {
                (state.cursor_timer_gen, state.cursor_deadline)
            }) {
                if gen_now != timer_gen {
                    break;
                }
                let Some(deadline) = deadline else {
                    break;
                };
                let wait = deadline.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    cx.background_executor().timer(wait).await;
                }
                // 醒来后复核：期间可能有鼠标活动把截止时间推后
                let Ok((gen_now, deadline)) = this.read_with(cx, |state, _| {
                    (state.cursor_timer_gen, state.cursor_deadline)
                }) else {
                    break;
                };
                if gen_now != timer_gen {
                    break;
                }
                let Some(deadline) = deadline else {
                    break;
                };
                if Instant::now() < deadline {
                    continue;
                }
                let _ = this.update_in(cx, |this, window, _| {
                    this.cursor_deadline = None;
                    if this.should_hide_cursor(window) {
                        #[cfg(windows)]
                        crate::win::hide_cursor_idle();
                    }
                });
                break;
            }
        })
        .detach();
    }

    fn should_hide_cursor(&self, window: &Window) -> bool {
        let Some(position) = self.cursor_pos else {
            return false;
        };
        let has_image = self.image.is_some();
        let overlay_open = self.settings_open
            || self.help_open
            || self.info.is_some()
            || self.photo_info.is_some()
            || self.open_menu.is_some();
        let interacting = self.drag_last.is_some() || self.minimap_drag || self.space_held;
        let viewport = window.viewport_size();
        let view = self.view_size(window);
        let top = if self.chrome_hidden(window) {
            0.0
        } else {
            super::theme::TITLEBAR_HEIGHT
        };
        let strip = if self.hide_chrome {
            BORDERLESS_STRIP
        } else {
            0.0
        };
        should_hide(
            has_image,
            overlay_open,
            interacting,
            window.is_window_active(),
            pointer_in_viewer(
                position,
                f32::from(viewport.width),
                top,
                f32::from(view.height),
                strip,
            ),
        )
    }
}

/// 空闲隐藏需要：有图、无浮层、非拖动 / 抓手、窗口激活、指针在图片区
fn should_hide(
    has_image: bool,
    overlay_open: bool,
    interacting: bool,
    active: bool,
    pointer_in_viewer: bool,
) -> bool {
    has_image && !overlay_open && !interacting && active && pointer_in_viewer
}

/// 指针是否在图片显示区（排除标题栏、缩略图条与无边框顶部拖动条）
fn pointer_in_viewer(
    position: Point<Pixels>,
    viewport_width: f32,
    viewer_top: f32,
    viewer_height: f32,
    top_strip: f32,
) -> bool {
    let x = f32::from(position.x);
    let y = f32::from(position.y);
    x >= 0.0 && x < viewport_width && y >= viewer_top + top_strip && y < viewer_top + viewer_height
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px};

    #[test]
    fn idle_hide_requires_clear_viewing_conditions() {
        assert!(should_hide(true, false, false, true, true));
        assert!(!should_hide(false, false, false, true, true));
        assert!(!should_hide(true, true, false, true, true));
        assert!(!should_hide(true, false, true, true, true));
        assert!(!should_hide(true, false, false, false, true));
        assert!(!should_hide(true, false, false, true, false));
    }

    #[test]
    fn pointer_must_be_inside_image_area() {
        // 标题栏下、视口宽内、缩略图条上方
        assert!(pointer_in_viewer(
            point(px(100.0), px(200.0)),
            960.0,
            32.0,
            520.0,
            0.0
        ));
        assert!(!pointer_in_viewer(
            point(px(100.0), px(20.0)),
            960.0,
            32.0,
            520.0,
            0.0
        ));
        assert!(!pointer_in_viewer(
            point(px(100.0), px(560.0)),
            960.0,
            32.0,
            520.0,
            0.0
        ));
        assert!(!pointer_in_viewer(
            point(px(960.0), px(200.0)),
            960.0,
            32.0,
            520.0,
            0.0
        ));
        // 无边框顶部 8px 拖动条不算图片区
        assert!(!pointer_in_viewer(
            point(px(100.0), px(4.0)),
            960.0,
            0.0,
            640.0,
            8.0
        ));
        assert!(pointer_in_viewer(
            point(px(100.0), px(8.0)),
            960.0,
            0.0,
            640.0,
            8.0
        ));
    }
}
