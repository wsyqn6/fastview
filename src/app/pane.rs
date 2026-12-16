//! 内容区：图片绘制与缩放 / 平移交互

use gpui::{
    Animation, AnimationExt, AnyElement, CursorStyle, Context, MouseButton, MouseDownEvent,
    MouseMoveEvent, NavigationDirection, ObjectFit, ScrollDelta, ScrollEvent, Size, Window,
    WindowControlArea, div, ease_out_quint, img, point, prelude::*, px,
};

use super::Spike;
use super::minimap;
use super::theme::{Palette, TITLEBAR_HEIGHT};
use crate::text::TextKey;
use crate::viewer;

impl Spike {
    pub(super) fn render_viewer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette(window);
        let view = self.view_size(window);
        let scale_factor = window.scale_factor();

        let pan_cursor = self.space_held.then(|| {
            if self.drag_last.is_some() {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            }
        });
        let mut area = div()
            .id("viewer")
            .relative()
            .flex_1()
            .overflow_hidden()
            .bg(palette.content_bg)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    // 双击在「适应」与「100%」间切换（小图切「填充」）
                    if event.click_count == 2 && this.image.is_some() {
                        let view = this.view_size(window);
                        let base = this.base_size(window);
                        let chrome = if this.chrome_hidden(window) {
                            0.0
                        } else {
                            TITLEBAR_HEIGHT
                        };
                        let cursor = event.position - point(px(0.0), px(chrome));
                        this.view.toggle_fit_original(cursor, view, base);
                        this.drag_last = None;
                        this.touch_status(cx);
                        cx.notify();
                        return;
                    }
                    this.drag_last = Some(event.position);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                this.touch_status(cx);
                // minimap 导航期间不平移主图
                if this.minimap_drag {
                    this.drag_last = None;
                    return;
                }
                if !event.dragging() {
                    this.drag_last = None;
                    return;
                }
                let Some(last) = this.drag_last else {
                    this.drag_last = Some(event.position);
                    return;
                };
                let delta = event.position - last;
                this.drag_last = Some(event.position);

                if this.image.is_some() {
                    let view = this.view_size(window);
                    let base = this.base_size(window);
                    this.view.pan(delta, view, base);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag_last = None),
            )
            // 鼠标侧键：后退上一张、前进下一张
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.touch_status(cx);
                    this.step_image(false, window, cx);
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.touch_status(cx);
                    this.step_image(true, window, cx);
                    cx.notify();
                }),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                if this.image.is_none() {
                    return;
                }
                this.touch_status(cx);
                let dy = match event.delta {
                    ScrollDelta::Pixels(delta) => f32::from(delta.y),
                    // gpui 在 Windows 上报 8 行/格；11px/行 ⇒ 一格 exp(8×11×0.0025)≈1.25，与 +/- 一致
                    ScrollDelta::Lines(delta) => delta.y * 11.0,
                };
                if dy == 0.0 {
                    return;
                }
                // 滚轮翻页：一格翻一张（向上上一张、向下一张），不按幅度连翻
                if this.settings.wheel.pages(event.modifiers.control) {
                    this.step_image(dy < 0.0, window, cx);
                    cx.notify();
                    return;
                }
                let view = this.view_size(window);
                let base = this.base_size(window);
                // 每 1 逻辑像素滚动放大约 0.25%
                let factor = (dy * 0.0025).exp();
                let chrome = if this.chrome_hidden(window) {
                    0.0
                } else {
                    TITLEBAR_HEIGHT
                };
                let cursor = event.position - point(px(0.0), px(chrome));
                this.view.zoom_at(factor, cursor, view, base);
                cx.notify();
            }));

        area = area.when_some(pan_cursor, |this, cursor| this.cursor(cursor));

        if let Some(image) = &self.image {
            area = area.child(self.render_image_layer(image, view, scale_factor));
            if minimap::should_show(image, view, &self.view, scale_factor) {
                area = area.child(minimap::render(
                    image,
                    view,
                    &self.view,
                    scale_factor,
                    &palette,
                    cx,
                ));
            }
            // 拖放提示占用同一位置，避免和状态栏胶囊叠在一起
            if !self.chrome_hidden(window) && !self.drop_hover {
                area = area.child(self.render_status_bar(image, view, scale_factor, &palette));
            }
        } else {
            area = area.child(self.render_placeholder(&palette));
        }
        if self.hide_chrome {
            // 没有标题栏时保留顶部窄条拖动窗口，不占用图片平移区
            area = area.child(
                div()
                    .id("borderless-drag")
                    .absolute()
                    .top(px(0.0))
                    .left(px(0.0))
                    .right(px(0.0))
                    .h(px(8.0))
                    .window_control_area(WindowControlArea::Drag),
            );
        }

        area.into_any_element()
    }

    /// 图片层：按当前缩放/平移放置；过渡期补档旧纹理垫底，新纹理淡入
    fn render_image_layer(
        &self,
        image: &viewer::LoadedImage,
        view: Size<gpui::Pixels>,
        scale_factor: f32,
    ) -> AnyElement {
        let base = image.logical_size(scale_factor);
        let bounds = self.view.image_bounds(view, base);

        let mut layer = div()
            .absolute()
            .left(bounds.origin.x)
            .top(bounds.origin.y)
            .w(bounds.size.width)
            .h(bounds.size.height);
        if let Some((underlay, _)) = &self.image_underlay {
            layer = layer.child(
                div().absolute().inset_0().child(
                    img(underlay.clone())
                        .object_fit(ObjectFit::Fill)
                        .size_full(),
                ),
            );
        }
        let current = div().absolute().inset_0().child(
            img(image.image.clone())
                .object_fit(ObjectFit::Fill)
                .size_full(),
        );
        let current = if self.fade_active {
            current
                .with_animation(
                    ("image-fade", self.fade_seq),
                    Animation::new(super::IMAGE_FADE).with_easing(ease_out_quint()),
                    |el, t| el.opacity(t),
                )
                .into_any_element()
        } else {
            current.into_any_element()
        };
        layer.child(current).into_any_element()
    }

    /// 无图 / 加载中 / 出错时的占位
    fn render_placeholder(&self, palette: &Palette) -> AnyElement {
        let t = self.text();
        let (title, hint) = if self.loading {
            (t.t(TextKey::Loading).to_string(), String::new())
        } else if let Some(error) = &self.error {
            // 错误详情来自解码层，属于诊断信息，不做本地化
            (error.clone(), String::new())
        } else {
            (
                t.t(TextKey::DropOrOpen).to_string(),
                t.t(TextKey::Formats).to_string(),
            )
        };
        let title_color = if self.error.is_some() {
            palette.error
        } else {
            palette.text
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(13.0))
                    .text_color(title_color)
                    .child(title),
            )
            .when(!hint.is_empty(), |this| {
                this.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(palette.text_muted)
                        .child(hint),
                )
            })
            .into_any_element()
    }
}
