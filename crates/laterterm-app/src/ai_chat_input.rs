//! 右面板「AI 助手」聊天输入框：多行 textarea（软换行）。
//!
//! 与 [`crate::paste_text_area::PasteTextArea`] 同一套 UTF-16 编辑模型
//! （兼容 GPUI 输入法协议、换行不折叠、按行渲染选区与光标），差异：
//! Enter 直接发送（emit [`FieldSubmit`]，Shift+Enter 才插换行——聊天输入
//! 惯例，与粘贴弹窗「Enter 恒换行」相反）、空态显示占位提示、**超内容宽
//! 的逻辑行按字宽软换行**（render 与点击定位共用同一视觉行表）、高度随
//! 视觉行数自适应（3~6 行，超出走内部滚动并跟随光标——长问题不把输入行
//! 撑爆、短问题不占空）。无右键菜单与掩码模式——聊天输入用不上，减面积。

use crate::command_text_field::{FieldSubmit, previous_char_start};
use gpui::{
    Bounds, Context, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Render, ScrollHandle, StatefulInteractiveElement, Styled,
    UTF16Selection, Window, canvas, div, point, px, svg,
};
use laterterm_ui::{UiPalette, active_palette, tint_hsla};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

/// 行高（px）：与 PasteTextArea 同档（13px 正文 × 1.5 行距取整）。
const LINE_HEIGHT: f32 = 20.0;
/// 内边距（px_2/py_2 共值）：点击定位扣减与渲染 padding 共用本常量，
/// 两边各写一份会悄悄错位。
const PAD: f32 = 8.0;
/// 空态/短文本的保底行数：比单行高一些，「问答框太小」的直接对策。
const MIN_LINES: usize = 3;
/// 行数上限：超过后输入区定高、内容内部滚动（光标跟随）。
const MAX_LINES: usize = 6;
/// 光标闪烁周期，与 CommandTextField 同系统习惯（约 530ms）。
const CARET_BLINK_INTERVAL: Duration = Duration::from_millis(530);

/// 在途回合中点下停止钮（框内 ■ 图标）。与 [`FieldSubmit`] 分开成两个
/// 事件：流式期间 Enter 不得变成「停止」（发送守卫照旧吞掉 Enter）。
pub(crate) struct AiStopClicked;

/// 底栏附加入口（+ 终端/+ 会话/+ 附件）点击，载荷为入口下标——
/// 与 [`Self::accessories`] 的顺序一致，workspace 侧按下标分派。
pub(crate) struct AccessoryClicked(pub usize);

/// 底栏模型选择器点击（发送钮左侧的描边 chip）：列表在输入框上方渲染，
/// 开合归 workspace。
pub(crate) struct ModelSelectorClicked;

/// 多行聊天输入框（AI 助手页签输入行主体）：框吃满整行宽度，发送/停止
/// 图标钮在框内右下角（ZCode 同款布局）。
pub(crate) struct AiChatInput {
    focus_handle: FocusHandle,
    text: String,
    selection: Range<usize>,
    reversed: bool,
    marked_range: Option<Range<usize>>,
    placeholder: String,
    /// 在途回合中：钮变停止（■、danger 底）。由 workspace 渲染期经
    /// [`Self::set_streaming`] 同步。
    streaming: bool,
    /// 当前挂有图片附件（纯图片无正文也是合法发送）：发送钮不以「正文空」
    /// 弱化。由 workspace 渲染期经 [`Self::set_has_attachments`] 同步。
    has_attachments: bool,
    /// 底栏左侧附加入口的轻量 chip 文案（如「+ 终端」），点击 emit
    /// [`AccessoryClicked`]（下标即序号）。空 = 不渲染底栏左侧。
    accessories: Vec<&'static str>,
    /// 底栏模型选择器 chip 的当前文案（「配置名 · 模型」），workspace 渲染
    /// 期经 [`Self::set_model_label`] 同步（仅变化 notify）。
    model_label: String,
    /// 编辑/移动后置位：render 期按最新视觉行表把光标滚进视野后清掉。
    /// 软换行断点只有 render（带 window 做 shape）才准，事件期算会过时。
    caret_follow: bool,
    /// 内部滚动（行数超过 [`MAX_LINES`] 后）；光标跟随由 [`Self::follow_caret`]
    /// 写 offset，点击定位要扣掉 offset.y 才算得准行号。
    scroll: ScrollHandle,
    /// 字段在窗口中的几何（paint 期由 canvas 回写）；点击定位换算用。
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// paint 期实际文本样式（字体+已解析字号，canvas 回写）。点击定位必须
    /// 用它 shape：事件期的根样式与输入区实际渲染字号（12px）不一致，
    /// 换算会成字符级偏差。
    text_metrics: Rc<RefCell<Option<(gpui::Font, Pixels)>>>,
    focused: bool,
    caret_on: bool,
    blink_scheduled: bool,
    /// 左键拖拽选区锚点（UTF-16 偏移）；None = 非拖拽态。
    drag_anchor: Option<usize>,
}

impl EventEmitter<FieldSubmit> for AiChatInput {}
impl EventEmitter<AiStopClicked> for AiChatInput {}
impl EventEmitter<AccessoryClicked> for AiChatInput {}
impl EventEmitter<ModelSelectorClicked> for AiChatInput {}

impl AiChatInput {
    pub(crate) fn new(placeholder: impl Into<String>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            text: String::new(),
            selection: 0..0,
            reversed: false,
            marked_range: None,
            placeholder: placeholder.into(),
            streaming: false,
            has_attachments: false,
            caret_follow: false,
            accessories: Vec::new(),
            model_label: String::new(),
            scroll: ScrollHandle::new(),
            bounds: Rc::new(Cell::new(None)),
            text_metrics: Rc::new(RefCell::new(None)),
            focused: false,
            caret_on: true,
            blink_scheduled: false,
            drag_anchor: None,
        }
    }

    /// 底栏附加入口文案（Cursor/ChatGPT 式轻量 chip，收进输入框内部）。
    pub(crate) fn accessories(mut self, labels: Vec<&'static str>) -> Self {
        self.accessories = labels;
        self
    }

    /// 模型选择器文案同步（workspace 渲染期调用）：仅变化时 notify。
    pub(crate) fn set_model_label(&mut self, label: &str, cx: &mut Context<Self>) {
        if self.model_label != label {
            self.model_label = label.to_string();
            cx.notify();
        }
    }

    /// 在途状态同步（workspace 渲染期调用）：仅变化时 notify，防每帧重渲。
    pub(crate) fn set_streaming(&mut self, streaming: bool, cx: &mut Context<Self>) {
        if self.streaming != streaming {
            self.streaming = streaming;
            cx.notify();
        }
    }

    /// 图片附件在挂状态同步（workspace 渲染期调用）：纯图片回合发送钮
    /// 保持满亮（正文空不弱化），与 send_ai_message 的放行守卫同口径。
    pub(crate) fn set_has_attachments(&mut self, has_attachments: bool, cx: &mut Context<Self>) {
        if self.has_attachments != has_attachments {
            self.has_attachments = has_attachments;
            cx.notify();
        }
    }

    pub(crate) fn value(&self) -> &str {
        &self.text
    }

    /// 表单逻辑回填文本（发送后清空走这里）：光标移到末尾、滚动复位，
    /// 不伪造用户编辑事件。
    pub(crate) fn set_value(&mut self, value: &str, cx: &mut Context<Self>) {
        if self.text == value {
            return;
        }
        self.selection = 0..self.utf16_len();
        self.replace_selection(value);
        self.marked_range = None;
        self.scroll.set_offset(point(px(0.0), px(0.0)));
        self.caret_follow = false;
        cx.notify();
    }

    pub(crate) fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    fn utf16_len(&self) -> usize {
        self.text.encode_utf16().count()
    }

    fn byte_offset(&self, index: usize) -> usize {
        self.text
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(self.text.len()))
            .find(|&i| self.text[..i].encode_utf16().count() >= index)
            .unwrap_or(self.text.len())
    }

    /// 文本渲染样式：优先用 paint 期捕获的实际样式（与渲染完全一致）；
    /// 尚未绘制过时回落当前文本样式。
    fn measure_style(&self, window: &mut Window) -> (gpui::Font, Pixels) {
        if let Some(metrics) = self.text_metrics.borrow().clone() {
            return metrics;
        }
        let style = window.text_style();
        let font_size = match style.font_size {
            gpui::AbsoluteLength::Pixels(size) => size,
            gpui::AbsoluteLength::Rems(rems) => window.rem_size() * rems.0,
        };
        (style.font(), font_size)
    }

    /// 内容区宽度（扣左右 px_2 内边距与 1px 边框）：取上次 paint 的字段
    /// 几何；尚未绘制过时给兜底宽度（paint 回写后宽度变化触发 reflow）。
    fn content_width(&self) -> f32 {
        const FALLBACK_WIDTH: f32 = 200.0;
        match self.bounds.get() {
            Some(bounds) => {
                let width: f32 = bounds.size.width.into();
                (width - 2.0 * PAD - 2.0).max(24.0)
            }
            None => FALLBACK_WIDTH,
        }
    }

    /// 当前文本的视觉行表（render、点击定位、上下键共用同一份断点）。
    fn visual_rows(&self, window: &mut Window) -> Vec<VisualRow> {
        let (font, font_size) = self.measure_style(window);
        wrap_rows(&self.text, self.content_width(), &font, font_size, window)
    }

    fn replace_selection(&mut self, text: &str) {
        let start = self.byte_offset(self.selection.start.min(self.selection.end));
        let end = self.byte_offset(self.selection.start.max(self.selection.end));
        self.text.replace_range(start..end, text);
        let cursor = self.text[..start].encode_utf16().count() + text.encode_utf16().count();
        self.selection = cursor..cursor;
        self.reversed = false;
        self.caret_on = true;
        // 光标跟随：真正滚进视野在 render（按最新视觉行表算）
        self.caret_follow = true;
    }

    fn delete_backward(&mut self, cx: &mut Context<Self>) {
        if self.selection.start != self.selection.end {
            self.replace_selection("");
        } else if self.selection.start > 0 {
            let start = previous_char_start(&self.text, self.byte_offset(self.selection.start));
            let end = self.byte_offset(self.selection.start);
            self.text.replace_range(start..end, "");
            let offset = self.text[..start].encode_utf16().count();
            self.selection = offset..offset;
            self.caret_on = true;
        }
        self.caret_follow = true;
        cx.notify();
    }

    fn delete_forward(&mut self, cx: &mut Context<Self>) {
        if self.selection.start != self.selection.end {
            self.replace_selection("");
        } else {
            let start = self.byte_offset(self.selection.start);
            let end = self.text[start..]
                .char_indices()
                .nth(1)
                .map(|(i, _)| start + i)
                .unwrap_or(self.text.len());
            if start < end {
                self.text.replace_range(start..end, "");
                self.caret_on = true;
            }
        }
        self.caret_follow = true;
        cx.notify();
    }

    fn selection_text(&self) -> Option<String> {
        let (start, end) = (
            self.selection.start.min(self.selection.end),
            self.selection.start.max(self.selection.end),
        );
        if start == end {
            return None;
        }
        Some(self.text[self.byte_offset(start)..self.byte_offset(end)].to_string())
    }

    fn copy_selection(&self, cx: &Context<Self>) {
        if let Some(text) = self.selection_text() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
    }

    fn cut_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.selection_text() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            self.replace_selection("");
            cx.notify();
        }
    }

    /// 粘贴：聊天输入保留换行（多行问题/代码直接贴进来）。
    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.replace_selection(&text);
        cx.notify();
    }

    /// 屏幕坐标 → 最近字符边界（UTF-16）。y 定视觉行（扣内部滚动 offset）、
    /// 行内按统一字体度量的 shape 结果定列；视觉行表与 render 同一份
    /// （同字体、同内容宽、同断点），换算必然一致。
    fn caret_offset_at(&self, position: gpui::Point<Pixels>, window: &mut Window) -> Option<usize> {
        let bounds = self.bounds.get()?;
        let (font, font_size) = self.measure_style(window);
        let rows = wrap_rows(&self.text, self.content_width(), &font, font_size, window);
        let scroll_y: f32 = self.scroll.offset().y.into();
        let y: f32 = (position.y - bounds.origin.y).into();
        let row_index = (((y - PAD - scroll_y) / LINE_HEIGHT)
            .floor()
            .clamp(0.0, rows.len().saturating_sub(1) as f32)) as usize;
        let row = &rows[row_index.min(rows.len().saturating_sub(1))];
        let piece = &self.text[row.start..row.end];
        if piece.is_empty() {
            return Some(self.text[..row.start].encode_utf16().count());
        }
        let shaped = shape_piece(piece, &font, font_size, window);
        let x_in: f32 = (position.x - bounds.origin.x).into();
        let byte_in_piece = shaped
            .closest_index_for_x(px((x_in - PAD).max(0.0)))
            .min(piece.len());
        Some(
            self.text[..row.start + byte_in_piece]
                .encode_utf16()
                .count(),
        )
    }

    fn place_caret_at(&mut self, position: gpui::Point<Pixels>, window: &mut Window) {
        if let Some(offset) = self.caret_offset_at(position, window) {
            self.selection = offset..offset;
            self.reversed = false;
            self.caret_on = true;
        }
    }

    fn on_input_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.focus_handle.focus(window);
        self.caret_on = true;
        if let Some(offset) = self.caret_offset_at(event.position, window) {
            if event.click_count >= 2 {
                // 双击选词（沿用 CommandTextField 的空白/非空白边界语义）。
                self.selection = self.word_range_at(offset);
                self.reversed = false;
                self.drag_anchor = None;
            } else {
                self.place_caret_at(event.position, window);
                self.drag_anchor = Some(self.selection.start);
            }
        }
        cx.notify();
    }

    /// 双击选词：以 offset 所在字符为种子，向两侧扩展到同类边界。
    fn word_range_at(&self, offset: usize) -> Range<usize> {
        let byte = self.byte_offset(offset);
        let seed_is_ws = self.text[byte..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace);
        let start = self.text[..byte]
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace() != seed_is_ws)
            .map_or(0, |(i, c)| i + c.len_utf8());
        let end = self.text[byte..]
            .char_indices()
            .find(|(_, c)| c.is_whitespace() != seed_is_ws)
            .map_or(self.text.len(), |(i, _)| byte + i);
        start..end
    }

    fn on_input_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drag_anchor.is_some() && event.pressed_button != Some(MouseButton::Left) {
            self.drag_anchor = None;
            return;
        }
        let Some(anchor) = self.drag_anchor else {
            return;
        };
        if let Some(offset) = self.caret_offset_at(event.position, window) {
            self.selection = anchor.min(offset)..anchor.max(offset);
            self.reversed = offset < anchor;
            self.caret_on = true;
            cx.notify();
        }
    }

    fn on_input_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.drag_anchor = None;
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = event.keystroke.key.as_str();
        // 剪贴板/全选加速键：macOS 走 Cmd（platform），Linux/Windows 走 Ctrl。
        let accel = (event.keystroke.modifiers.platform || event.keystroke.modifiers.control)
            && !event.keystroke.modifiers.alt
            && !event.keystroke.modifiers.shift;
        if accel && matches!(k.to_ascii_lowercase().as_str(), "a" | "c" | "x" | "v") {
            cx.stop_propagation();
        }
        if accel && k.eq_ignore_ascii_case("a") {
            self.selection = 0..self.utf16_len();
            self.reversed = false;
            self.caret_on = true;
            cx.notify();
            return;
        }
        if accel && k.eq_ignore_ascii_case("c") {
            self.copy_selection(cx);
            return;
        }
        if accel && k.eq_ignore_ascii_case("x") {
            self.cut_selection(cx);
            return;
        }
        if accel && k.eq_ignore_ascii_case("v") {
            self.paste_clipboard(cx);
            return;
        }
        // Enter 双形态（聊天惯例，与粘贴弹窗相反）：plain Enter 发送
        // （emit FieldSubmit 交订阅方 send_ai_message），Shift+Enter 插换行。
        // 都必须 stop_propagation：否则 dispatch_keystroke 会把 key_char("\r")
        // 再自动插一次（ElementInputHandler 路径），光标处多出空行。
        if k == "enter" {
            if event.keystroke.modifiers.shift {
                self.replace_selection("\n");
                cx.stop_propagation();
                cx.notify();
            } else {
                cx.emit(FieldSubmit);
                cx.stop_propagation();
            }
            return;
        }
        // Esc 不消费：冒泡给 workspace（持焦时 Esc 还焦窗格，全局口径）。
        match k {
            "backspace" => self.delete_backward(cx),
            "delete" => self.delete_forward(cx),
            "left" => {
                let p = self.selection.start.min(self.selection.end);
                let pos = if self.selection.start != self.selection.end {
                    p
                } else {
                    self.text[..self.byte_offset(p)]
                        .chars()
                        .next_back()
                        .map_or(0, |c| p.saturating_sub(c.len_utf16()))
                };
                self.selection = pos..pos;
                self.reversed = false;
            }
            "right" => {
                let p = self
                    .selection
                    .end
                    .max(self.selection.start)
                    .min(self.utf16_len());
                let pos = if self.selection.start != self.selection.end {
                    p
                } else {
                    self.text[self.byte_offset(p)..]
                        .chars()
                        .next()
                        .map_or(p, |c| p + c.len_utf16())
                };
                self.selection = pos..pos;
                self.reversed = false;
            }
            // 上下键跨视觉行（含软换行折出的行）：保持行内 UTF-16 列，
            // 目标行越界时钳到行尾。
            "up" | "down" => {
                let rows = self.visual_rows(window);
                if rows.len() > 1 {
                    let caret_utf16 = self.selection.start.min(self.selection.end);
                    let caret_byte = self.byte_offset(caret_utf16);
                    let current = row_index_at(&rows, caret_byte);
                    let target_index = if k == "up" {
                        current.saturating_sub(1)
                    } else {
                        (current + 1).min(rows.len() - 1)
                    };
                    if target_index != current {
                        let col = self.text[rows[current].start..caret_byte]
                            .encode_utf16()
                            .count();
                        let target = &rows[target_index];
                        let piece = &self.text[target.start..target.end];
                        let mut byte = target.start;
                        let mut acc = 0usize;
                        for ch in piece.chars() {
                            if acc + ch.len_utf16() > col {
                                break;
                            }
                            acc += ch.len_utf16();
                            byte += ch.len_utf8();
                        }
                        let pos = self.text[..byte].encode_utf16().count();
                        self.selection = pos..pos;
                        self.reversed = false;
                        self.caret_follow = true;
                    }
                }
            }
            "home" => {
                let rows = self.visual_rows(window);
                let caret_byte = self.byte_offset(self.selection.start.min(self.selection.end));
                let byte = rows[row_index_at(&rows, caret_byte)].start;
                let pos = self.text[..byte].encode_utf16().count();
                self.selection = pos..pos;
                self.reversed = false;
            }
            "end" => {
                let rows = self.visual_rows(window);
                let caret_byte = self.byte_offset(self.selection.start.min(self.selection.end));
                let byte = rows[row_index_at(&rows, caret_byte)].end;
                let pos = self.text[..byte].encode_utf16().count();
                self.selection = pos..pos;
                self.reversed = false;
            }
            _ => return,
        }
        self.caret_on = true;
        cx.stop_propagation();
        cx.notify();
    }

    /// 焦点期间每半个周期翻转一次光标相位；失焦后自动停。
    fn schedule_caret_blink(&mut self, cx: &mut Context<Self>) {
        if self.blink_scheduled {
            return;
        }
        self.blink_scheduled = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CARET_BLINK_INTERVAL).await;
                let Ok(alive) = this.update(cx, |input, cx| {
                    if !input.focused {
                        input.blink_scheduled = false;
                        return false;
                    }
                    input.caret_on = !input.caret_on;
                    cx.notify();
                    true
                }) else {
                    break;
                };
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }
}

impl Render for AiChatInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity: Entity<Self> = cx.entity();
        let focus = self.focus_handle.clone();
        let focused = focus.is_focused(window);
        if focused != self.focused {
            self.focused = focused;
            self.caret_on = true;
        }
        if focused {
            self.schedule_caret_blink(cx);
        }

        let composing = self.marked_range.is_some();
        let show_caret = focused && self.caret_on && !composing;
        let sel_start = self.selection.start.min(self.selection.end);
        let sel_end = self.selection.start.max(self.selection.end);
        let caret_byte = self.byte_offset(if self.reversed { sel_start } else { sel_end });
        let sel_start_byte = self.byte_offset(sel_start);
        let sel_end_byte = self.byte_offset(sel_end);

        // 色板经 gpui Global 读取（workspace 每帧写入）；独立测试窗口回落 TN。
        let ui: UiPalette = active_palette(cx);
        // 两态：聚焦 accent 边 + elevated 底（焦点环）；常态卡片底 + 提亮边。
        let (box_bg, box_border) = if focused {
            (ui.elevated_bg, ui.accent)
        } else {
            (ui.card_bg, ui.border_strong)
        };

        let bounds_cell = self.bounds.clone();
        let metrics_cell = self.text_metrics.clone();
        let reflow_entity = entity.clone();
        let input = div()
            .track_focus(&focus)
            .relative()
            .w_full()
            .py_2()
            .px_2()
            .border_1()
            .rounded_sm()
            .bg(box_bg)
            .border_color(box_border)
            .text_size(px(12.0))
            .text_color(ui.text)
            .child(
                div().absolute().inset_0().child(
                    canvas(
                        move |bounds, _window, _cx| bounds,
                        move |bounds, _, window, cx| {
                            // paint 期样式栈正是输入区渲染所用样式（12px），
                            // 捕获供点击定位与软换行 shape；宽度/字体变化时
                            // 触发一次 reflow（软换行断点依赖这两者）
                            let style = window.text_style();
                            let font_size = match style.font_size {
                                gpui::AbsoluteLength::Pixels(size) => size,
                                gpui::AbsoluteLength::Rems(rems) => window.rem_size() * rems.0,
                            };
                            let font = style.font();
                            let width_changed =
                                bounds_cell.get().map(|b| b.size.width) != Some(bounds.size.width);
                            let metrics_changed = match &*metrics_cell.borrow() {
                                Some((prev_font, prev_size)) => {
                                    *prev_font != font || *prev_size != font_size
                                }
                                None => true,
                            };
                            bounds_cell.set(Some(bounds));
                            metrics_cell.replace(Some((font, font_size)));
                            if width_changed || metrics_changed {
                                reflow_entity.update(cx, |_, cx| cx.notify());
                            }
                            window.handle_input(
                                &focus,
                                ElementInputHandler::new(bounds, entity.clone()),
                                cx,
                            );
                        },
                    )
                    .size_full(),
                ),
            )
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_input_mouse_down))
            .on_mouse_move(cx.listener(Self::on_input_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_input_mouse_up));

        // 软换行：按内容宽把逻辑行切成视觉行（render 与点击定位共用
        // wrap_rows 同一份断点）。
        let rows = self.visual_rows(window);
        // 编辑后的光标跟随：按最新视觉行表把光标滚进视野（只在编辑后
        // 置位，不干扰用户自己滚动查看前文）。
        if self.caret_follow {
            self.caret_follow = false;
            if rows.len() > MAX_LINES {
                let caret_row = row_index_at(&rows, caret_byte);
                // 滚动偏移向下为负（gpui clamp(-max, 0)）；换算回首行下标
                let current: f32 = self.scroll.offset().y.into();
                let first_visible = (-current / LINE_HEIGHT).floor().max(0.0) as usize;
                let target = if caret_row < first_visible {
                    caret_row
                } else if caret_row >= first_visible + MAX_LINES {
                    caret_row + 1 - MAX_LINES
                } else {
                    first_visible
                };
                self.scroll
                    .set_offset(point(px(0.0), px(-(target as f32 * LINE_HEIGHT))));
            }
        }
        // 高度自适应：3~6 视觉行，超出定高内部滚动（点击定位已扣 scroll
        // offset；track_scroll 模式 offset 真身在 handle，与 sidebar-tabs 同款）。
        let visible_height = px(rows.len().clamp(MIN_LINES, MAX_LINES) as f32 * LINE_HEIGHT);
        let mut scroller = div()
            .id("ai-chat-input-scroll")
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .h(visible_height)
            .flex()
            .flex_col();

        // 按视觉行渲染：每行三段（选区前 / 选区高亮 / 选区后），光标条插在
        // caret 所在行。视觉行不含 \n，空逻辑行是零宽行（尾回车/连续回车
        // 可见可定位）。
        if self.text.is_empty() {
            // 空态：占位提示占一行（光标条恒占位，明示可输入且不抖文案）。
            let mut row = div().h(px(LINE_HEIGHT)).flex().items_center();
            row = row.child(caret_bar(&ui, show_caret));
            row = row.child(
                div()
                    .text_color(ui.text_muted)
                    .child(self.placeholder.clone()),
            );
            scroller = scroller.child(row);
        } else {
            let has_selection = sel_start_byte != sel_end_byte;
            let caret_leading = caret_byte <= sel_start_byte || !has_selection;
            for row_range in &rows {
                let (row_start, row_end) = (row_range.start, row_range.end);
                // 光标在该行：行内任意位置，或恰好文末/逻辑行尾（\n 前）
                // ——软换行接缝处归下一行行首，与 row_index_at 同口径。
                let at_row_end =
                    row_end == self.text.len() || self.text[row_end..].starts_with('\n');
                let caret_here = caret_byte >= row_start
                    && (caret_byte < row_end || (caret_byte == row_end && at_row_end));
                let sel_lo = sel_start_byte.clamp(row_start, row_end);
                let sel_hi = sel_end_byte.clamp(row_start, row_end);
                let head = &self.text[row_start..sel_lo];
                let mid = &self.text[sel_lo..sel_hi];
                let tail = &self.text[sel_hi..row_end];

                let mut row = div()
                    .h(px(LINE_HEIGHT))
                    .flex()
                    .items_center()
                    .overflow_hidden();
                let push = |row: gpui::Div, segment: &str| {
                    if segment.is_empty() {
                        row
                    } else {
                        row.child(segment.to_string())
                    }
                };
                row = push(row, head);
                // 光标条恒占位（位置条件不叠 show_caret，闪烁只切透明度）——
                // 否则同行文字随光标闪灭左右移动（布局抖动，所有输入框通病）。
                if caret_here && caret_leading {
                    row = row.child(caret_bar(&ui, show_caret));
                }
                if has_selection && !mid.is_empty() {
                    row = row.child(
                        div()
                            .bg(tint_hsla(ui.accent, 0x3A))
                            .text_color(ui.text)
                            .child(mid.to_string()),
                    );
                }
                if caret_here && !caret_leading {
                    row = row.child(caret_bar(&ui, show_caret));
                }
                row = push(row, tail);
                // 空行也占一行高（尾回车后的空行可见可定位）。
                scroller = scroller.child(row);
            }
        }

        // 底部动作行（框内右下角）：发送 ↑ / 停止 ■ 圆形图标钮——聊天输入
        // 惯例布局，框吃满整行宽度。空文本弱化（点了也只是 send_ai_message
        // 守卫拒绝）；在途变 danger 停止钮。钮上点击 stop_propagation，
        // 不触发外层的光标定位。
        // 发送钮恒 accent 底（用户反馈：空态弱化到看不见）；无文本且无图片
        // 附件时降透示意不可发，点击由 send_ai_message 守卫拒绝（纯图片
        // 回合可发，不弱化）。停止态 danger。
        let can_send = !self.text.trim().is_empty() || self.has_attachments;
        let (btn_id, btn_icon, btn_bg, btn_fg) = if self.streaming {
            ("ai-chat-stop", "icons/square.svg", ui.danger, ui.base_bg)
        } else if can_send {
            ("ai-chat-send", "icons/arrow-up.svg", ui.accent, ui.base_bg)
        } else {
            (
                "ai-chat-send",
                "icons/arrow-up.svg",
                tint_hsla(ui.accent, 0x55),
                ui.base_bg,
            )
        };
        let action_button = div()
            .id(btn_id)
            .debug_selector(|| btn_id.into())
            .flex_shrink_0()
            .size(px(26.0))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(btn_bg)
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _event, _window, cx| {
                    cx.stop_propagation();
                    if this.streaming {
                        cx.emit(AiStopClicked);
                    } else {
                        cx.emit(FieldSubmit);
                    }
                }),
            )
            .child(svg().path(btn_icon).size(px(13.0)).text_color(btn_fg));
        let mut action_row = div().flex().items_center().gap_1().pt_1();
        // 左侧附加入口 chips（Cursor/ChatGPT 式收进输入框）：min_w(0) 允许
        // 行收缩时先缩 chip（taffy 自动最小尺寸 = min-content，不钳会顶飞
        // 行尾的发送钮），文本 truncate 收边——标签只在极窄面板才见省略号
        for (index, label) in self.accessories.iter().enumerate() {
            action_row = action_row.child(
                div()
                    .id(("ai-acc", index))
                    .flex()
                    .items_center()
                    .min_w(px(0.0))
                    .px_0p5()
                    .py_0p5()
                    .rounded_sm()
                    .text_size(px(11.0))
                    .text_color(ui.text_muted)
                    .cursor_pointer()
                    .hover(|style| style.bg(ui.hover_bg))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |_this, _event, _window, cx| {
                            cx.stop_propagation();
                            cx.emit(AccessoryClicked(index));
                        }),
                    )
                    .child(div().min_w(px(0.0)).truncate().child(label.to_string())),
            );
        }
        // 模型选择器 chip（用户反馈：放发送钮前面）：描边 + chevron，
        // 点击 emit 事件，列表由 workspace 在输入框上方渲染。min_w(0) 是
        // truncate 真生效的前提：外层不钳自动最小尺寸（= min-content 地板）
        // 的话行收缩永远到不了内层 max_w 的截断临界，chip 顶飞发送钮
        let model_chip = div()
            .id("ai-model-selector")
            .flex()
            .items_center()
            .min_w(px(0.0))
            .gap_0p5()
            .px_1()
            .h(px(20.0))
            .rounded_sm()
            .border_1()
            .border_color(ui.border_strong)
            .bg(ui.card_bg)
            .cursor_pointer()
            .hover(|style| style.bg(ui.hover_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _event, _window, cx| {
                    cx.stop_propagation();
                    cx.emit(ModelSelectorClicked);
                }),
            )
            .child(
                div()
                    .min_w(px(0.0))
                    .max_w(px(140.0))
                    .text_size(px(11.0))
                    .text_color(ui.text_secondary)
                    .truncate()
                    .child(self.model_label.clone()),
            )
            .child(
                svg()
                    .path("icons/chevron-down.svg")
                    .size(px(9.0))
                    .text_color(ui.text_muted),
            );
        action_row = action_row
            .child(div().flex_1())
            .child(model_chip)
            .child(action_button);

        input.child(scroller).child(action_row)
    }
}

/// 视觉行（软换行后的一行）：全文 UTF-8 字节区间 `[start, end)`，不含
/// `\n`。空逻辑行是 `start == end` 的零宽行。
#[derive(Clone, Debug, PartialEq, Eq)]
struct VisualRow {
    start: usize,
    end: usize,
}

/// 光标字节所在的视觉行下标：取最后一个 `start <= byte` 的行——软换行
/// 接缝处（恰在断点）归下一行行首，逻辑行尾（下一行 start 跳过 \n）归
/// 本行。与 render 的 `caret_here` 判定同口径。
fn row_index_at(rows: &[VisualRow], byte: usize) -> usize {
    let mut index = 0;
    for (candidate, row) in rows.iter().enumerate() {
        if row.start <= byte {
            index = candidate;
        } else {
            break;
        }
    }
    index
}

/// 单行 shape（宽度/定位换算用，颜色无关）。
fn shape_piece(
    piece: &str,
    font: &gpui::Font,
    font_size: Pixels,
    window: &mut Window,
) -> gpui::ShapedLine {
    let run = gpui::TextRun {
        len: piece.len(),
        font: font.clone(),
        color: gpui::hsla(0.0, 0.0, 0.0, 0.0),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(piece.to_owned().into(), font_size, &[run], None)
}

/// 按可视宽度把全文拆成视觉行（纯计算，render、点击定位、上下键共用
/// 同一份断点）：每个逻辑行（`\n` 分界）整体 shape，放不下就用
/// `closest_index_for_x` 反查内容宽处的字符边界折断，直到余下部分能放下。
/// 断点只落字符边界；单字符宽过内容宽时至少吃一个字符（保证前进不循环）。
/// 空文本返回零宽单行（占位提示用）。
fn wrap_rows(
    text: &str,
    content_width: f32,
    font: &gpui::Font,
    font_size: Pixels,
    window: &mut Window,
) -> Vec<VisualRow> {
    let mut rows = Vec::new();
    if text.is_empty() {
        rows.push(VisualRow { start: 0, end: 0 });
        return rows;
    }
    let max_width = content_width.max(24.0);
    let mut offset = 0usize;
    for line in text.split('\n') {
        let line_start = offset;
        let line_end = line_start + line.len();
        if line.is_empty() {
            rows.push(VisualRow {
                start: line_start,
                end: line_start,
            });
        } else {
            let mut start = line_start;
            while start < line_end {
                let rest = &text[start..line_end];
                let shaped = shape_piece(rest, font, font_size, window);
                if shaped.width <= px(max_width) {
                    rows.push(VisualRow {
                        start,
                        end: line_end,
                    });
                    break;
                }
                let mut cut = shaped.closest_index_for_x(px(max_width)).min(rest.len());
                while cut > 0 && !rest.is_char_boundary(cut) {
                    cut -= 1;
                }
                if cut == 0 {
                    cut = rest.chars().next().map_or(rest.len(), char::len_utf8);
                }
                rows.push(VisualRow {
                    start,
                    end: start + cut,
                });
                start += cut;
            }
        }
        offset = line_end + 1; // 跳过 '\n'
    }
    rows
}

/// 光标条：细竖线（accent 随主题）。**零宽骑缝**：负外距左右各收 1px，
/// 净占位为 0——光标骑在字符边界上，不抖动也不顶开同行文字。灭时透明。
fn caret_bar(ui: &UiPalette, visible: bool) -> gpui::Div {
    div()
        .w(px(2.0))
        .h(px(16.0))
        .flex_shrink_0()
        .ml(px(-1.0))
        .mr(px(-1.0))
        .bg(if visible {
            ui.accent
        } else {
            gpui::transparent_black()
        })
}

impl EntityInputHandler for AiChatInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let utf16: Vec<u16> = self.text.encode_utf16().collect();
        if range.start <= range.end && range.end <= utf16.len() {
            adjusted.replace(range.clone());
            String::from_utf16(&utf16[range]).ok()
        } else {
            Some(String::new())
        }
    }

    fn selected_text_range(
        &mut self,
        _ignore: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.selection.clone(),
            reversed: self.reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range.clone()
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(range) = range.or_else(|| self.marked_range.take()) {
            self.selection = range;
        }
        self.marked_range = None;
        self.replace_selection(text);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(range) = range.or_else(|| self.marked_range.take()) {
            self.selection = range;
        }
        let start = self.selection.start.min(self.selection.end);
        self.replace_selection(text);
        let end = self.selection.end;
        self.marked_range = (!text.is_empty()).then_some(start..end);
        if let Some(selected) = selected {
            self.selection = (start + selected.start).min(end)..(start + selected.end).min(end);
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let _ = bounds;
        self.bounds.get().map(|mut bounds| {
            bounds.origin.x += px(PAD);
            bounds
        })
    }

    fn character_index_for_point(
        &mut self,
        point: gpui::Point<Pixels>,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.caret_offset_at(point, window)
    }
}

#[cfg(test)]
mod tests {
    use super::AiChatInput;
    use gpui::{EntityInputHandler, KeyDownEvent, Keystroke, TestAppContext};

    fn press(
        input: &mut AiChatInput,
        key: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<AiChatInput>,
    ) {
        input.on_key_down(
            &KeyDownEvent {
                keystroke: Keystroke::parse(key).unwrap(),
                is_held: false,
            },
            window,
            cx,
        );
    }

    /// Enter 双形态：Shift+Enter 插换行；plain Enter 走发送（不插字符，
    /// 文本原样——发送本身由 FieldSubmit 订阅方负责）。
    #[gpui::test]
    fn shift_enter_inserts_newline_plain_enter_sends(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|_, cx| AiChatInput::new("", cx));
        input.update_in(cx, |input, window, cx| {
            input.set_value("第一行", cx);
            press(input, "shift-enter", window, cx);
            assert_eq!(input.value(), "第一行\n", "Shift+Enter 插换行");
            // 光标在换行后（第二行行首 = UTF-16 偏移 4）
            assert_eq!(input.selection, 4..4);
            press(input, "enter", window, cx);
            assert_eq!(
                input.value(),
                "第一行\n",
                "plain Enter 不改文本（交 FieldSubmit 发送）"
            );
        });
    }

    /// 行数超过可视上限后编辑要滚动跟随光标（render 期按最新视觉行表
    /// 执行——光标不消失在折叠区）。
    #[gpui::test]
    fn caret_follow_scrolls_when_beyond_visible_lines(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|_, cx| AiChatInput::new("", cx));
        cx.update(|window, _cx| window.activate_window());
        cx.run_until_parked(); // 首帧 paint 回写 bounds/metrics
        let text = (1..=7)
            .map(|i| format!("第{i}行"))
            .collect::<Vec<_>>()
            .join("\n");
        input.update_in(cx, |input, window, cx| {
            input.set_value(&text, cx);
            assert_eq!(
                input.scroll.offset().y,
                gpui::px(0.0),
                "set_value（表单回填语义）显式复位滚动，不抢跟随"
            );
            // 7 逻辑行（> MAX_LINES=6）：可视区只装 6 行，光标钉在末行
            let end = input.utf16_len();
            input.selection = end..end;
            input.replace_text_in_range(None, "x", window, cx);
        });
        cx.run_until_parked(); // reflow：render 按视觉行滚进光标
        input.read_with(cx, |input, _| {
            // gpui 滚动偏移向下为负（clamp(-max, 0)）
            assert!(
                input.scroll.offset().y < gpui::px(0.0),
                "末行编辑后 render 应滚动跟随光标: {:?}",
                input.scroll.offset().y
            );
        });
    }

    /// 软换行：长行按内容宽拆成多条视觉行，断点落字符边界、拼回原文
    /// 无损；多字节（中文）不劈字符；逻辑空行保留零宽行。
    #[gpui::test]
    fn wrap_rows_breaks_long_lines_and_preserves_text(cx: &mut TestAppContext) {
        use super::{VisualRow, wrap_rows};
        let (input, cx) = cx.add_window_view(|_, cx| AiChatInput::new("", cx));
        input.update_in(cx, |input, window, _cx| {
            let (font, font_size) = input.measure_style(window);
            // 长 ASCII：限 100px 必折行
            let text = "a".repeat(80);
            let rows = wrap_rows(&text, 100.0, &font, font_size, window);
            assert!(rows.len() > 1, "80 个 a 在 100px 内必须折行: {rows:?}");
            let mut joined = String::new();
            for row in &rows {
                assert!(text.is_char_boundary(row.start) && text.is_char_boundary(row.end));
                joined.push_str(&text[row.start..row.end]);
            }
            assert_eq!(joined, text, "视觉行拼回原文");
            // 中文（3 字节 UTF-8）：断点不劈字符
            let cjk = "汉字".repeat(30);
            let rows = wrap_rows(&cjk, 70.0, &font, font_size, window);
            assert!(rows.len() > 1);
            let mut joined = String::new();
            for row in &rows {
                assert!(
                    cjk.is_char_boundary(row.start) && cjk.is_char_boundary(row.end),
                    "断点必须落在字符边界"
                );
                joined.push_str(&cjk[row.start..row.end]);
            }
            assert_eq!(joined, cjk);
            // 逻辑换行 + 空行：空行给零宽行
            let rows = wrap_rows("ab\n\ncd", 1000.0, &font, font_size, window);
            assert_eq!(
                rows,
                vec![
                    VisualRow { start: 0, end: 2 },
                    VisualRow { start: 3, end: 3 },
                    VisualRow { start: 4, end: 6 },
                ]
            );
        });
    }

    /// 粘贴保留换行（与 CommandTextField 单行折叠的关键差异）。
    #[gpui::test]
    fn paste_keeps_newlines(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|_, cx| AiChatInput::new("", cx));
        cx.update(|window, cx| {
            input.read(cx).focus_handle().focus(window);
            window.activate_window();
        });
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("a\nb\r\nc".into()));
        cx.simulate_keystrokes("cmd-a cmd-v");
        input.read_with(cx, |input, _| {
            assert_eq!(input.value(), "a\nb\nc", "换行原样保留，\\r\\n 归一为 \\n");
        });
    }

    /// 清空（发送后 set_value("")）复位滚动与文本。
    #[gpui::test]
    fn clear_resets_text_and_scroll(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|_, cx| AiChatInput::new("", cx));
        input.update_in(cx, |input, window, cx| {
            let text = (1..=7)
                .map(|i| format!("第{i}行"))
                .collect::<Vec<_>>()
                .join("\n");
            input.set_value(&text, cx);
            let end = input.utf16_len();
            input.selection = end..end;
            input.replace_text_in_range(None, "x", window, cx);
        });
        input.update(cx, |input, cx| {
            input.set_value("", cx);
            assert!(input.value().is_empty());
            assert_eq!(input.scroll.offset().y, gpui::px(0.0), "清空复位滚动");
        });
    }

    /// 发送/停止图标钮随在途状态切换（框内右下角）。互斥由渲染分支单元素
    /// 结构保证，这里钉住两侧形态都会出现。
    #[gpui::test]
    fn action_button_switches_with_streaming_state(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|_, cx| AiChatInput::new("", cx));
        cx.update(|window, _cx| window.activate_window());
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("ai-chat-send").is_some(),
            "默认渲染框内发送钮"
        );
        input.update(cx, |input, cx| input.set_streaming(true, cx));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("ai-chat-stop").is_some(),
            "在途渲染框内停止钮"
        );
        input.update(cx, |input, cx| input.set_streaming(false, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("ai-chat-send").is_some(), "回到发送钮");
    }
}
