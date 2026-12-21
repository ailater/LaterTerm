//! SPDX-License-Identifier: MIT OR Apache-2.0

//! 悬停提示（tooltip）：图标钮悬停约 0.5s 后浮现的动作名浮层。
//!
//! 调度完全走 gpui 内建（vendor/gpui/src/elements/div.rs
//! `TOOLTIP_SHOW_DELAY` = 500ms；window.rs `prepaint_tooltip` 负责光标
//! 偏移与贴边翻转，浮层本身不可悬停，鼠标移开即消失），本模块只出
//! 视图本体与字符串工厂糖 [`label_tooltip`]，供
//! `StatefulInteractiveElement::tooltip` 的构建闭包直接返回。
//! 前置条件：挂 `.tooltip(...)` 的元素必须是 Stateful（先 `.id(...)`）。

use gpui::prelude::*;
use gpui::{AnyView, App, SharedString, div, px};

use crate::controls::overlay_shadow;
use crate::palette::{UiPalette, active_palette};
use crate::tokens::TEXT_BODY_SM;

/// 悬停提示浮层：单行动作名。文字色用主文字（text）而非次级——
/// 提示只在悬停时出现，用户正是要看不清的那个动作叫什么，保证对比度。
pub struct LabelTooltip {
    text: SharedString,
}

impl gpui::Render for LabelTooltip {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        let ui: UiPalette = active_palette(cx);
        div()
            .flex()
            .items_center()
            .px_2()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(ui.border_strong)
            .bg(ui.elevated_bg)
            .text_size(px(TEXT_BODY_SM))
            .text_color(ui.text)
            .shadow(overlay_shadow())
            .child(self.text.clone())
    }
}

/// 字符串糖：`.tooltip(|_, cx| laterterm_ui::label_tooltip("编辑", cx))`。
/// 显示延迟由 gpui 的 `TOOLTIP_SHOW_DELAY`（500ms）决定，不经此处。
pub fn label_tooltip(text: impl Into<SharedString>, cx: &mut App) -> AnyView {
    cx.new(|_| LabelTooltip { text: text.into() }).into()
}
