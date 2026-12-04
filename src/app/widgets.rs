//! 基础绘制件：浮层骨架、窗口控制图标、窗口按钮、助记符文本
//!
//! 图标全部几何自绘：`Segoe Fluent Icons` 在 gpui 里匹配不到，字形会渲染成方框；
//! 线条统一交给 `PathBuilder::stroke`，不需要手动展开成三角形。

use gpui::{
    AnyElement, Context, Div, HighlightStyle, Hsla, MouseButton, MouseDownEvent, PathBuilder,
    Pixels, Point, Size, Stateful, StyledText, UnderlineStyle, Window, WindowControlArea, canvas,
    div, point, prelude::*, px,
};

use super::theme::{ICON_SIZE, Palette, RADIUS_PANEL, WINDOW_BUTTON_WIDTH};
use crate::menu;

/// 浮层外壳：全窗遮罩点击关闭 + 面板居中
///
/// `on_close` 接收 `Window`，让设置面板能在关闭时同步窗口背景。
pub fn overlay<V: 'static>(
    panel: AnyElement,
    cx: &mut Context<V>,
    on_close: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> AnyElement {
    let backdrop = div().absolute().inset_0().occlude().on_mouse_down(
        MouseButton::Left,
        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
            on_close(this, window, cx);
        }),
    );

    div()
        .absolute()
        .inset_0()
        .child(backdrop)
        .child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(panel),
        )
        .into_any_element()
}

/// 浮层通用面板样式：宽度随视口收缩、高度不足时滚动
pub fn overlay_panel(
    id: &'static str,
    width: f32,
    palette: Palette,
    viewport: Size<Pixels>,
) -> Stateful<Div> {
    let available_w = f32::from(viewport.width) - 32.0;
    let available_h = f32::from(viewport.height) - 32.0;
    div()
        .id(id)
        .w(px(width.min(available_w.max(240.0))))
        .max_h(px(available_h.max(160.0)))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(16.0))
        .p(px(20.0))
        .rounded(px(RADIUS_PANEL + 2.0))
        .bg(palette.menu_bg)
        .border_1()
        .border_color(palette.menu_border)
        // 面板内空白处不把点击漏给遮罩
        .occlude()
}

/// 浮层标题行：左侧标题 + 右侧提示 / 关闭入口
pub fn panel_header(
    title: impl gpui::IntoElement,
    status: impl gpui::IntoElement,
    palette: Palette,
) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(palette.text)
                .child(title),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(palette.text_muted)
                .child(status),
        )
}

/// 窗口控制图标类型
#[derive(Clone, Copy)]
pub enum Icon {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// 一条 1px 描边
fn stroke_line(builder: &mut PathBuilder, from: Point<Pixels>, to: Point<Pixels>) {
    builder.move_to(from);
    builder.line_to(to);
}

/// 1px 描边矩形
fn stroke_rect(builder: &mut PathBuilder, left: f32, top: f32, right: f32, bottom: f32) {
    builder.move_to(point(px(left), px(top)));
    builder.line_to(point(px(right), px(top)));
    builder.line_to(point(px(right), px(bottom)));
    builder.line_to(point(px(left), px(bottom)));
    builder.close();
}

/// 在给定中心绘制图标
///
/// 线条中心对到整数逻辑像素，1px 描边才不会发虚。
fn paint_icon(window: &mut Window, center: Point<Pixels>, icon: Icon, color: Hsla) {
    let cx: f32 = f32::from(center.x).round();
    let cy: f32 = f32::from(center.y).round();
    let mut builder = PathBuilder::stroke(px(1.0));

    match icon {
        Icon::Minimize => stroke_line(
            &mut builder,
            point(px(cx - 5.0), px(cy)),
            point(px(cx + 5.0), px(cy)),
        ),
        // 描边中心在 4.5 时，外沿正好落在 ±5，整体 10×10
        Icon::Maximize => stroke_rect(&mut builder, cx - 4.5, cy - 4.5, cx + 4.5, cy + 4.5),
        Icon::Restore => {
            // 前面那个窗口：左下方完整框
            stroke_rect(&mut builder, cx - 4.5, cy - 2.0, cx + 2.5, cy + 5.0);
            // 后面那个窗口：只露上边与右边
            stroke_line(
                &mut builder,
                point(px(cx - 2.0), px(cy - 4.5)),
                point(px(cx + 4.5), px(cy - 4.5)),
            );
            stroke_line(
                &mut builder,
                point(px(cx + 4.5), px(cy - 4.5)),
                point(px(cx + 4.5), px(cy + 2.0)),
            );
        }
        Icon::Close => {
            stroke_line(
                &mut builder,
                point(px(cx - 4.5), px(cy - 4.5)),
                point(px(cx + 4.5), px(cy + 4.5)),
            );
            stroke_line(
                &mut builder,
                point(px(cx - 4.5), px(cy + 4.5)),
                point(px(cx + 4.5), px(cy - 4.5)),
            );
        }
    }

    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

/// 图标元素：统一尺寸与线宽，避免三个按钮看起来不是一套
fn icon_element(icon: Icon, color: Hsla) -> Div {
    div().w(px(ICON_SIZE)).h(px(ICON_SIZE)).child(
        canvas(
            |bounds, _, _| bounds.center(),
            move |_, center, window, _| paint_icon(window, center, icon, color),
        )
        .size_full(),
    )
}

/// 标题栏左上角应用标：与 `design/logo/f-solid.svg` 共用同一组顶点。
const APP_LOGO: [(f32, f32); 11] = [
    (20.0, 24.0),
    (32.0, 12.0),
    (84.0, 12.0),
    (72.0, 24.0),
    (32.0, 24.0),
    (32.0, 42.0),
    (66.0, 42.0),
    (54.0, 54.0),
    (32.0, 54.0),
    (32.0, 76.0),
    (20.0, 88.0),
];

fn paint_app_logo(window: &mut Window, center: Point<Pixels>, color: Hsla) {
    let cx: f32 = center.x.into();
    let cy: f32 = center.y.into();
    let scale = 16.0 / 100.0;
    let points: Vec<Point<Pixels>> = APP_LOGO
        .iter()
        .map(|(x, y)| point(px(cx + (x - 50.0) * scale), px(cy + (y - 50.0) * scale)))
        .collect();
    let mut builder = PathBuilder::fill();
    builder.add_polygon(&points, true);
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

/// 标题栏应用标：16px 单色剪影，细节交给程序图标的大尺寸版本
pub fn app_logo(color: Hsla) -> AnyElement {
    div()
        .w(px(16.0))
        .h(px(16.0))
        .child(
            canvas(
                |bounds, _, _| bounds.center(),
                move |_, center, window, _| paint_app_logo(window, center, color),
            )
            .size_full(),
        )
        .into_any_element()
}

/// Win11 风格的窗口控制按钮
///
/// 交给系统处理：`window_control_area` 会让 `WM_NCHITTEST` 返回 HTMINBUTTON /
/// HTMAXBUTTON / HTCLOSE，由 `DefWindowProc` 执行最小化、最大化（含 Snap Layouts）与关闭，
/// 因此这里不挂 on_click，避免和系统行为重复。
pub fn window_button(
    id: &'static str,
    icon: Icon,
    danger: bool,
    area: WindowControlArea,
    palette: Palette,
) -> AnyElement {
    let mut content = div()
        .relative()
        .w(px(ICON_SIZE))
        .h(px(ICON_SIZE))
        .child(icon_element(icon, palette.icon));

    if danger {
        // 悬停变红时图标转白：叠一层同形图标，靠 group_hover 淡入
        content = content.child(
            div()
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .opacity(0.0)
                .group_hover(id, |style| style.opacity(1.0))
                .child(icon_element(icon, palette.on_accent)),
        );
    }

    div()
        .id(id)
        .group(id)
        .w(px(WINDOW_BUTTON_WIDTH))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .window_control_area(area)
        .hover(move |style| {
            if danger {
                style.bg(palette.close_hover)
            } else {
                style.bg(palette.hover)
            }
        })
        .active(move |style| {
            if danger {
                style.bg(palette.close_active)
            } else {
                style.bg(palette.active)
            }
        })
        .child(content)
        .into_any_element()
}

/// 助记符文本：`show_underline` 时字母加下划线，其余样式继承父级
///
/// 下划线颜色必须显式给：`UnderlineStyle.color` 为 `None` 时回退到透明的默认色。
pub fn mnemonic_label(
    label: &str,
    mnemonic: char,
    color: Hsla,
    show_underline: bool,
) -> AnyElement {
    let (text, range) = menu::mnemonic_label(label, mnemonic);
    let styled = StyledText::new(text);
    if !show_underline {
        return styled.into_any_element();
    }

    let underline = HighlightStyle {
        underline: Some(UnderlineStyle {
            thickness: px(1.0),
            color: Some(color),
            wavy: false,
        }),
        ..Default::default()
    };

    styled
        .with_highlights([(range, underline)])
        .into_any_element()
}
