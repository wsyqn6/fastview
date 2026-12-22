//! 关于 / 更新浮层：显示版本、构建说明与更新检测结果

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui::{AnyElement, Context, Div, Window, div, prelude::*, px};

use super::Spike;
use super::theme::RADIUS_ITEM;
use super::widgets::{overlay, overlay_panel, panel_header};
use crate::text::TextKey;
use crate::update::State;

/// 自动检查间隔：24 小时
const AUTO_CHECK_INTERVAL: u64 = 24 * 60 * 60;

#[derive(Clone, Copy)]
pub(super) enum InfoKind {
    About,
    Update,
}

impl Spike {
    pub(super) fn open_info(&mut self, kind: InfoKind, cx: &mut Context<Self>) {
        self.open_menu = None;
        self.menu_selected = None;
        if std::mem::take(&mut self.settings_open) {
            self.commit_opacity_quiet(cx);
        }
        self.help_open = false;
        self.photo_info = None;
        self.info = Some(kind);
        self.show_cursor();
        cx.notify();
    }

    pub(super) fn close_info(&mut self, cx: &mut Context<Self>) {
        if self.info.take().is_some() {
            cx.notify();
        }
    }

    /// 启动后延迟检查更新，避开首帧与首图解码
    pub(super) fn schedule_auto_update_check(&mut self, cx: &mut Context<Self>) {
        if !self.settings.check_updates {
            return;
        }
        let weak = cx.weak_entity();
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = weak.update(cx, |this, cx| this.start_update_check(cx, false));
        })
        .detach();
    }

    /// 后台检查更新；手动触发会打开结果浮层并跳过 24h 节流
    pub(super) fn start_update_check(&mut self, cx: &mut Context<Self>, manual: bool) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if manual {
            self.update_state = State::Checking;
            self.open_info(InfoKind::Update, cx);
        } else {
            if !self.settings.check_updates
                || self.update_state.is_available()
                || now.saturating_sub(self.settings.last_update_check) < AUTO_CHECK_INTERVAL
            {
                return;
            }
            self.settings.last_update_check = now;
            self.settings.save();
            self.update_state = State::Checking;
        }

        let seq = self.update_check_seq.wrapping_add(1);
        self.update_check_seq = seq;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::update::check() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.update_check_seq != seq {
                    return;
                }
                this.update_state = match result {
                    Ok(Some(info)) => State::Available(info),
                    Ok(None) => State::UpToDate(env!("CARGO_PKG_VERSION").to_string()),
                    Err(err) => State::Failed(err),
                };
                crate::spike_log!("[UPDATE] {:?}", this.update_state);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_info_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        match self.info? {
            InfoKind::About => self.render_about_panel(window, cx),
            InfoKind::Update => self.render_update_panel(window, cx),
        }
    }

    fn render_about_panel(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let palette = self.palette(window);
        let t = self.text();
        let lines = vec![
            format!(
                "{} {}",
                t.t(TextKey::AboutVersion),
                env!("CARGO_PKG_VERSION")
            ),
            t.t(TextKey::AboutStage).to_string(),
            t.t(TextKey::AboutFeatures).to_string(),
        ];

        let mut body = div().flex().flex_col().gap(px(8.0));
        for line in lines {
            body = body.child(
                div()
                    .text_size(px(12.0))
                    .text_color(palette.text_muted)
                    .child(line),
            );
        }

        let panel = overlay_panel("info-panel", 360.0, palette, window.viewport_size())
            .shadow_md()
            .child(panel_header(
                t.t(TextKey::About),
                t.t(TextKey::EscClose),
                palette,
            ))
            .child(body)
            .child(div().flex().justify_end().child(info_button(
                "info-done",
                t.t(TextKey::GotIt),
                palette.accent,
                palette.on_accent,
                cx.listener(|this, _, _, cx| this.close_info(cx)),
            )));

        Some(overlay(panel.into_any_element(), cx, |this, _, cx| {
            this.close_info(cx);
        }))
    }

    fn render_update_panel(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let palette = self.palette(window);
        let t = self.text();
        let mut body = div().flex().flex_col().gap(px(8.0));
        let mut actions = div().flex().items_center().justify_end().gap(px(8.0));

        match &self.update_state {
            State::Checking | State::Idle => {
                body = body.child(update_line(t.t(TextKey::UpdateChecking), &palette));
            }
            State::UpToDate(version) => {
                body = body.child(update_line(
                    format!("{} (v{version})", t.t(TextKey::UpdateUpToDate)),
                    &palette,
                ));
            }
            State::Available(info) => {
                body = body.child(update_line(
                    format!("{} v{}", t.t(TextKey::UpdateAvailable), info.version),
                    &palette,
                ));
                let url = info.url.clone();
                actions = actions.child(info_button(
                    "update-download",
                    t.t(TextKey::UpdateDownload),
                    palette.accent,
                    palette.on_accent,
                    cx.listener(move |_, _, _, _| {
                        #[cfg(windows)]
                        crate::win::open_url(&url);
                        #[cfg(not(windows))]
                        let _ = &url;
                    }),
                ));
            }
            State::Failed(err) => {
                body = body
                    .child(update_line(t.t(TextKey::UpdateFailed), &palette))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(palette.text_muted)
                            .child(err.clone()),
                    );
                actions = actions.child(info_button(
                    "update-retry",
                    t.t(TextKey::UpdateRetry),
                    palette.hover,
                    palette.text,
                    cx.listener(|this, _, _, cx| this.start_update_check(cx, true)),
                ));
            }
        }
        actions = actions.child(info_button(
            "update-done",
            t.t(TextKey::GotIt),
            palette.hover,
            palette.text,
            cx.listener(|this, _, _, cx| this.close_info(cx)),
        ));

        let panel = overlay_panel("info-panel", 360.0, palette, window.viewport_size())
            .shadow_md()
            .child(panel_header(
                t.t(TextKey::CheckUpdate),
                t.t(TextKey::EscClose),
                palette,
            ))
            .child(body)
            .child(div().flex().justify_end().child(actions));

        Some(overlay(panel.into_any_element(), cx, |this, _, cx| {
            this.close_info(cx);
        }))
    }
}

fn update_line(text: impl Into<String>, palette: &super::theme::Palette) -> Div {
    div()
        .text_size(px(12.0))
        .text_color(palette.text)
        .child(text.into())
}

/// 浮层按钮：主操作用强调色，次级操作用悬停底色
fn info_button(
    id: &'static str,
    label: &'static str,
    bg: gpui::Hsla,
    color: gpui::Hsla,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .h(px(28.0))
        .px(px(16.0))
        .flex()
        .items_center()
        .rounded(px(RADIUS_ITEM + 2.0))
        .bg(bg)
        .text_size(px(12.0))
        .text_color(color)
        .cursor_pointer()
        .hover(|style| style.opacity(0.9))
        .on_click(on_click)
        .child(label)
}
