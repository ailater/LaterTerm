use gpui::{
    Bounds, Context, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Render, Styled, UTF16Selection, Window, anchored, canvas,
    deferred, div, prelude::FluentBuilder, px, svg,
};
use laterterm_ui::tokens::{H_CTRL, TEXT_BODY_SM};
use laterterm_ui::{UiPalette, active_palette, menu_item, overlay_shadow, tint_hsla};
use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

pub(crate) struct CommandTextChanged;

/// 用户在输入框里按下 Enter（对话框用它触发主按钮动作）。
pub(crate) struct FieldSubmit;

/// 光标闪烁周期，与系统习惯（约 530ms）一致。
const CARET_BLINK_INTERVAL: Duration = Duration::from_millis(530);

/// 可复用的单行文本输入框。文本编辑使用 UTF-16 偏移，兼容 GPUI 输入法协议；
/// 获得焦点时显示闪烁光标与高亮边框。
pub(crate) struct CommandTextField {
    focus_handle: FocusHandle,
    text: String,
    selection: Range<usize>,
    reversed: bool,
    marked_range: Option<Range<usize>>,
    placeholder: String,
    /// 掩码模式（密码/密钥输入）：显示圆点，占位提示保持明文。
    masked: bool,
    /// 掩码字段的明文可见态（眼睛钮切换）；仅 masked 时有意义。
    reveal: bool,
    /// 字段在窗口中的几何（paint 期由 canvas 回写）；点击定位与右键菜单换算用。
    bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// paint 期实际文本样式（字体+已解析字号，canvas 回写）。点击定位必须
    /// 用它 shape：事件期的 window.text_style() 是根样式，与字段实际渲染
    /// 字号不一致（弹窗容器常设更小字号），用根样式换算会成字符级偏移。
    text_metrics: Rc<RefCell<Option<(gpui::Font, Pixels)>>>,
    /// 右键菜单原点（相对字段左上角）；None = 关闭。
    context_menu: Option<gpui::Point<Pixels>>,
    /// 焦点态缓存：render 时与 `focus_handle.is_focused(window)` 对账。
    focused: bool,
    /// 光标可见相位（闪烁用）；输入动作会重置为可见。
    caret_on: bool,
    /// 是否已有闪烁任务在跑，避免 render 反复 spawn。
    blink_scheduled: bool,
    /// 左键拖拽选区的锚点（UTF-16 偏移）；None = 非拖拽态。
    /// 拖拽中鼠标移出元素后松键收不到 on_mouse_up，靠 on_mouse_move 的
    /// `pressed_button == None` 兜底复位。
    drag_anchor: Option<usize>,
    /// 就地错误提示（保存校验失败等）：Some 时边框/底色转 danger 态，
    /// 并在框下渲染提示文字。纯样式能力，接线由调用方按需驱动。
    error: Option<String>,
}

impl EventEmitter<CommandTextChanged> for CommandTextField {}
impl EventEmitter<FieldSubmit> for CommandTextField {}

impl CommandTextField {
    pub(crate) fn new(
        text: impl Into<String>,
        placeholder: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let text = text.into();
        let end = text.encode_utf16().count();
        Self {
            focus_handle: cx.focus_handle(),
            text,
            selection: end..end,
            reversed: false,
            marked_range: None,
            placeholder: placeholder.into(),
            masked: false,
            reveal: false,
            bounds: Rc::new(Cell::new(None)),
            text_metrics: Rc::new(RefCell::new(None)),
            context_menu: None,
            focused: false,
            caret_on: true,
            blink_scheduled: false,
            drag_anchor: None,
            error: None,
        }
    }

    /// 就地错误提示（None 清除）：Some 时边框/底色转 danger 态并在框下
    /// 显示提示文字。纯样式能力，业务侧按需接线（保存校验等）；当前尚无
    /// 调用方，显式豁免 dead_code 以保 lint 干净。
    #[allow(dead_code)]
    pub(crate) fn set_error(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        if self.error != error {
            self.error = error;
            cx.notify();
        }
    }

    pub(crate) fn value(&self) -> &str {
        &self.text
    }

    /// 表单逻辑回填文本：移动光标到末尾并重绘，但不伪造用户编辑事件。
    pub(crate) fn set_value(&mut self, value: &str, cx: &mut Context<Self>) {
        if self.text == value {
            return;
        }
        self.selection = 0..self.utf16_len();
        self.replace_selection(value);
        self.marked_range = None;
        cx.notify();
    }

    pub(crate) fn has_context_menu(&self) -> bool {
        self.context_menu.is_some()
    }

    pub(crate) fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    /// 把焦点交给这个输入框（打开弹窗后调用，光标随即闪烁）。
    pub(crate) fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    /// 密码/密钥输入：内容以圆点显示。
    pub(crate) fn masked(mut self) -> Self {
        self.masked = true;
        self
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
        if !self.masked
            && let Some(text) = self.selection_text()
        {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
    }

    fn cut_selection(&mut self, cx: &mut Context<Self>) {
        if !self.masked
            && let Some(text) = self.selection_text()
        {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            self.delete_backward();
            self.caret_on = true;
            cx.emit(CommandTextChanged);
            cx.notify();
        }
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        // 单行输入框：换行折叠为空格，避免静默吞字
        let text = text.replace("\r\n", "\n").replace(['\r', '\n'], " ");
        self.replace_selection(&text);
        cx.emit(CommandTextChanged);
        cx.notify();
    }

    /// 根据屏幕坐标计算最近的 UTF-16 字符边界。shape 用 paint 期捕获的
    /// 字段实际样式（见 `text_metrics`），事件期的根样式字号对不上会产
    /// 生字符级偏差。
    fn caret_offset_at(&self, position: gpui::Point<Pixels>, window: &mut Window) -> Option<usize> {
        let bounds = self.bounds.get()?;
        let style = window.text_style();
        let (font, font_size) = match self.text_metrics.borrow().clone() {
            Some((font, size)) => (font, size),
            None => {
                let font_size = match style.font_size {
                    gpui::AbsoluteLength::Pixels(size) => size,
                    gpui::AbsoluteLength::Rems(rems) => window.rem_size() * rems.0,
                };
                (style.font(), font_size)
            }
        };
        let display = self.display_text();
        let run = gpui::TextRun {
            len: display.len(),
            font,
            color: style.color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped =
            window
                .text_system()
                .shape_line(display.clone().into(), font_size, &[run], None);
        // 单行输入框只需按 x 求最近字符边界（utf8 字节下标）
        let byte_index = shaped.closest_index_for_x(position.x - bounds.origin.x - px(8.0));
        // 掩码后字符数与原文一致，按字符数换算回真实 UTF-16 偏移
        let char_count = display[..byte_index.min(display.len())].chars().count();
        let offset = self
            .text
            .chars()
            .take(char_count)
            .map(char::len_utf16)
            .sum::<usize>();
        Some(offset)
    }

    fn place_caret_at(&mut self, position: gpui::Point<Pixels>, window: &mut Window) {
        if let Some(offset) = self.caret_offset_at(position, window) {
            self.selection = offset..offset;
            self.reversed = false;
            self.caret_on = true;
        }
    }

    /// 双击选词：以 offset 所在字符为种子，向两侧扩展到同类（空白/非空白）
    /// 边界——落在空白上选中空白段，落在词上选中整词。
    /// 掩码模式显示字符数与原文一致，偏移通用。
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

    /// 渲染用文本（掩码模式且未点眼睛时返回等量圆点；字符数与原文一致，
    /// 鼠标定位换算依赖该性质）。
    fn display_text(&self) -> String {
        if self.masked && !self.reveal {
            "\u{2022}".repeat(self.text.chars().count())
        } else {
            self.text.clone()
        }
    }

    fn on_field_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.focus_handle.focus(window);
        self.caret_on = true;
        let had_menu = self.context_menu.take().is_some();
        if !had_menu && let Some(offset) = self.caret_offset_at(event.position, window) {
            if event.click_count >= 2 {
                // 双击选词；拖拽锚点清掉，避免双击后继续移动误扩展选区
                self.selection = self.word_range_at(offset);
                self.reversed = false;
                self.drag_anchor = None;
            } else {
                // 单击落点 + 记录拖拽锚点（on_mouse_move 扩展选区）
                self.selection = offset..offset;
                self.reversed = false;
                self.drag_anchor = Some(offset);
            }
        }
        cx.notify();
    }

    /// 左键拖拽扩展选区；元素外松键收不到 mouse_up，靠 pressed_button
    /// 复位兜底（move 事件在窗口内仍会送达）。
    fn on_field_mouse_move(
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

    fn on_field_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.drag_anchor = None;
    }

    fn on_field_right_click(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.focus_handle.focus(window);
        if self.selection.start == self.selection.end {
            self.place_caret_at(event.position, window);
        }
        self.context_menu = Some(event.position);
        cx.notify();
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
    fn replace_selection(&mut self, text: &str) {
        let start = self.byte_offset(self.selection.start.min(self.selection.end));
        let end = self.byte_offset(self.selection.start.max(self.selection.end));
        self.text.replace_range(start..end, text);
        let cursor = self.text[..start].encode_utf16().count() + text.encode_utf16().count();
        self.selection = cursor..cursor;
        self.reversed = false;
        self.caret_on = true;
    }
    fn delete_backward(&mut self) {
        if self.selection.start != self.selection.end {
            self.replace_selection("");
            return;
        }
        if self.selection.start == 0 {
            return;
        }
        let start = previous_char_start(&self.text, self.byte_offset(self.selection.start));
        let end = self.byte_offset(self.selection.start);
        self.text.replace_range(start..end, "");
        let offset = self.text[..start].encode_utf16().count();
        self.selection = offset..offset;
    }
    fn delete_forward(&mut self) {
        if self.selection.start != self.selection.end {
            self.replace_selection("");
            return;
        }
        let start = self.byte_offset(self.selection.start);
        let end = self.text[start..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| start + i)
            .unwrap_or(self.text.len());
        if start < end {
            self.text.replace_range(start..end, "");
        }
    }
    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let k = event.keystroke.key.as_str();
        // 剪贴板/全选加速键：macOS 走 Cmd（platform），Linux/Windows 走 Ctrl。
        // 两个都接受，跨平台测试与外接键位都能命中。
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
        // 剪贴板：Cmd/Ctrl+C 复制选区 / X 剪切 / V 粘贴（多行折叠为空格）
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
        if k == "enter" {
            cx.emit(FieldSubmit);
            return;
        }
        if k == "escape" && self.context_menu.take().is_some() {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let previous_text = self.text.clone();
        match k {
            "backspace" => self.delete_backward(),
            "delete" => self.delete_forward(),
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
            "home" => self.selection = 0..0,
            "end" => {
                let p = self.utf16_len();
                self.selection = p..p;
            }
            _ => return,
        }
        self.caret_on = true;
        if self.text != previous_text {
            cx.emit(CommandTextChanged);
        }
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
                let Ok(alive) = this.update(cx, |field, cx| {
                    if !field.focused {
                        field.blink_scheduled = false;
                        return false;
                    }
                    field.caret_on = !field.caret_on;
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

impl Render for CommandTextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity: Entity<Self> = cx.entity();
        let focus = self.focus_handle.clone();
        let focused = focus.is_focused(window);
        if focused != self.focused {
            self.focused = focused;
            // 重新获得焦点时光标立即可见；失焦时关闭右键菜单。
            self.caret_on = true;
            if !focused {
                self.context_menu = None;
            }
        }
        if focused {
            self.schedule_caret_blink(cx);
        }

        let composing = self.marked_range.is_some();
        let show_caret = focused && self.caret_on && !composing;
        let sel_start = self.selection.start.min(self.selection.end);
        let sel_end = self.selection.start.max(self.selection.end);

        // 色板经 gpui Global 读取（workspace 每帧写入）；独立测试窗口回落 TN。
        let ui: UiPalette = active_palette(cx);
        // 三态：聚焦 = 提亮底 + accent 边（焦点环）；错误 = danger 提示底 +
        // danger 边（错误优先于聚焦色，校验信息不该被聚焦色盖掉）；常态 =
        // 卡片底 + 提亮档边（约定④，有意较旧 0x343750 提亮，走查项③）。
        let (box_bg, box_border) = if self.error.is_some() {
            (tint_hsla(ui.danger, 0x1A), ui.danger)
        } else if focused {
            (ui.elevated_bg, ui.accent)
        } else {
            (ui.card_bg, ui.border_strong)
        };
        let bounds_cell = self.bounds.clone();
        let metrics_cell = self.text_metrics.clone();
        let mut field = div()
            .track_focus(&focus)
            .relative()
            .h(px(H_CTRL))
            .w_full()
            .px_2()
            .flex()
            .items_center()
            .border_1()
            .rounded_sm()
            .bg(box_bg)
            .border_color(box_border)
            .child(
                div().absolute().inset_0().child(
                    canvas(
                        move |bounds, _window, _cx| bounds,
                        move |bounds, _, window, cx| {
                            bounds_cell.set(Some(bounds));
                            // paint 期样式栈正是字段渲染所用样式，在这里
                            // 捕获字体+字号供点击定位 shape（见 text_metrics）
                            let style = window.text_style();
                            let font_size = match style.font_size {
                                gpui::AbsoluteLength::Pixels(size) => size,
                                gpui::AbsoluteLength::Rems(rems) => window.rem_size() * rems.0,
                            };
                            metrics_cell.replace(Some((style.font(), font_size)));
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
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_field_mouse_down))
            .on_mouse_move(cx.listener(Self::on_field_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_field_mouse_up))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_field_right_click));

        if let Some(pos) = self.context_menu {
            // 右键菜单项统一走 controls::menu_item（与全局右键菜单同观感）；
            // 收菜单动作并入 listener（工厂不感知视图状态）。
            let item = |cx: &mut Context<Self>,
                        label: &'static str,
                        action: fn(&mut Self, &mut Context<Self>)| {
                menu_item(
                    label,
                    &ui,
                    false,
                    false,
                    cx.listener(move |field, _event, _window, cx| {
                        action(field, cx);
                        field.context_menu = None;
                        cx.notify();
                    }),
                )
            };
            field = field.child(
                deferred(
                    anchored().position(pos).snap_to_window().child(
                        div()
                            .w(px(136.0))
                            .flex()
                            .flex_col()
                            .py_1()
                            .bg(ui.card_bg)
                            .border_1()
                            .border_color(ui.border_strong)
                            .rounded_md()
                            .shadow(overlay_shadow())
                            .on_mouse_down_out(cx.listener(|field, _, _, cx| {
                                field.close_context_menu(cx);
                            }))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .child(item(cx, "粘贴", |field, cx| field.paste_clipboard(cx)))
                            // 明文可见（非掩码或已点眼睛）时开放复制/剪切；
                            // 打码态禁复制防密钥经剪贴板泄漏。
                            .when(!self.masked || self.reveal, |menu| {
                                menu.child(item(cx, "复制", |field, cx| field.copy_selection(cx)))
                                    .child(item(cx, "剪切", |field, cx| field.cut_selection(cx)))
                            })
                            .child(item(cx, "全选", |field, cx| {
                                field.selection = 0..field.utf16_len();
                                field.reversed = false;
                                field.caret_on = true;
                                cx.notify();
                            })),
                    ),
                )
                .with_priority(1),
            );
        }

        // 掩码字段右侧的明文可见切换（眼睛钮）：stop_propagation 防触发
        // 字段的光标定位；图标随态切换（eye=当前打码，eye-off=当前明文）。
        let reveal_toggle = self.masked.then(|| {
            div()
                .id("field-reveal")
                .debug_selector(|| "field-reveal".into())
                .flex_shrink_0()
                .size(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .cursor_pointer()
                .hover(|style| style.bg(ui.hover_bg))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _event, _window, cx| {
                        cx.stop_propagation();
                        this.reveal = !this.reveal;
                        this.caret_on = true;
                        cx.notify();
                    }),
                )
                .child(
                    svg()
                        .path(if self.reveal {
                            "icons/eye-off.svg"
                        } else {
                            "icons/eye.svg"
                        })
                        .size(px(12.0))
                        .text_color(ui.text_secondary),
                )
        });
        // 文本内容统一收进可收缩内层（flex_1 + min_w(0) + overflow_hidden）：
        // flex 子项默认 min-width:auto，长内容会撑破输入框（掩码长密钥实测
        // 溢出弹窗）；内层裁剪后光标/选区随内容一起被裁，宽度恒守框内。
        if self.text.is_empty() {
            let mut inner = div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .items_center()
                .overflow_hidden();
            // 光标条恒占位（灭时透明），占位文案不随闪烁左右移动
            inner = inner.child(caret_bar(&ui, show_caret));
            inner = inner
                .text_color(ui.text_muted)
                .child(self.placeholder.clone());
            field = field.child(inner).children(reveal_toggle);
            return self.with_error_hint(field, &ui);
        }

        // 三段式：选区前 / 选区（高亮底色）/ 选区后；光标位置由选区方向决定。
        let collapsed = sel_start == sel_end;
        let start_byte = self.byte_offset(sel_start);
        let end_byte = self.byte_offset(sel_end);
        // 掩码且未点眼睛时打点；reveal 态显示明文（display_text 同步换算）。
        let hide = self.masked && !self.reveal;
        let mask = |segment: &str| "\u{2022}".repeat(segment.chars().count());
        let head = if hide {
            mask(&self.text[..start_byte])
        } else {
            self.text[..start_byte].to_string()
        };
        let mid = if hide {
            mask(&self.text[start_byte..end_byte])
        } else {
            self.text[start_byte..end_byte].to_string()
        };
        let tail = if hide {
            mask(&self.text[end_byte..])
        } else {
            self.text[end_byte..].to_string()
        };
        let caret_leading = self.reversed || collapsed;
        let mut inner = div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .items_center()
            .overflow_hidden()
            .text_color(ui.text)
            .child(head);
        // 光标条恒占位（位置条件不再叠 show_caret，闪烁只切透明度）——
        // 否则后面文字随光标闪灭左右移动（布局抖动，所有输入框通病）。
        if caret_leading {
            inner = inner.child(caret_bar(&ui, show_caret));
        }
        if !collapsed {
            // 选区：accent 低透明底 + 主文字（原 0x3B4661/0xE0E6F5 固定色的
            // 主题化等值迁移）。
            inner = inner.child(
                div()
                    .bg(tint_hsla(ui.accent, 0x3A))
                    .text_color(ui.text)
                    .child(mid),
            );
        }
        if !caret_leading {
            inner = inner.child(caret_bar(&ui, show_caret));
        }
        inner = inner.child(tail);
        field = field.child(inner).children(reveal_toggle);
        self.with_error_hint(field, &ui)
    }
}

/// 错误提示：`error` 非空时在输入框下追加一行 danger 小字（纯样式能力，
/// 文案随 `set_error` 由业务侧给出）。
impl CommandTextField {
    fn with_error_hint(&self, field: gpui::Div, ui: &UiPalette) -> gpui::Div {
        match &self.error {
            Some(error) => div().flex().flex_col().gap_1().child(field).child(
                div()
                    .text_size(px(TEXT_BODY_SM))
                    .text_color(ui.danger)
                    .child(error.clone()),
            ),
            None => field,
        }
    }
}

/// 光标条：细竖线（accent 随主题，原 0x7DCFFF）。**零宽骑缝**：负外距
/// 左右各收 1px，净占位为 0——光标骑在字符边界上（主流编辑器同款），
/// 既不随闪烁抖动，也不把后面的文字顶开。灭时透明。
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

impl EntityInputHandler for CommandTextField {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        if self.masked {
            return None;
        }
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
        cx.emit(CommandTextChanged);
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
            bounds.origin.x += px(8.0);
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

/// 返回光标之前一个 Unicode 标量的 UTF-8 起点。
pub(crate) fn previous_char_start(text: &str, end: usize) -> usize {
    text[..end]
        .char_indices()
        .next_back()
        .map_or(0, |(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::{CommandTextField, previous_char_start};
    use gpui::{ClipboardItem, TestAppContext};

    #[gpui::test]
    fn clipboard_shortcuts_replace_selection_and_respect_mask(cx: &mut TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| CommandTextField::new("旧文本", "", cx));
        cx.update(|window, cx| {
            field.read(cx).focus_handle().focus(window);
            window.activate_window();
        });
        cx.write_to_clipboard(ClipboardItem::new_string("新😀\n内容".into()));
        cx.simulate_keystrokes("ctrl-a ctrl-v");
        field.read_with(cx, |field, _| assert_eq!(field.value(), "新😀 内容"));

        cx.simulate_keystrokes("ctrl-a ctrl-c");
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("新😀 内容")
        );
        cx.simulate_keystrokes("ctrl-x");
        field.read_with(cx, |field, _| assert!(field.value().is_empty()));

        field.update(cx, |field, _| {
            field.text = "私密😀".into();
            field.selection = 0..field.utf16_len();
            field.masked = true;
        });
        cx.write_to_clipboard(ClipboardItem::new_string("保留剪贴板".into()));
        cx.simulate_keystrokes("ctrl-c ctrl-x");
        field.read_with(cx, |field, _| assert_eq!(field.value(), "私密😀"));
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("保留剪贴板")
        );
    }

    /// 平台主修饰键（macOS Cmd / 其余 Ctrl，"secondary" 映射）也必须触发
    /// 全选+粘贴：回归「服务器弹窗 Cmd+V 无效，只能右键粘贴」。
    #[gpui::test]
    fn platform_modifier_pastes_into_field(cx: &mut TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| CommandTextField::new("旧文本", "", cx));
        cx.update(|window, cx| {
            field.read(cx).focus_handle().focus(window);
            window.activate_window();
        });
        cx.write_to_clipboard(ClipboardItem::new_string("平台粘贴".into()));
        cx.simulate_keystrokes("secondary-a secondary-v");
        field.read_with(cx, |field, _| assert_eq!(field.value(), "平台粘贴"));
    }

    /// 掩码字段：默认打码；点眼睛切明文、再点回打码；钮上点击被
    /// stop_propagation 拦住，不得触发字段的光标定位（selection 不动）。
    #[gpui::test]
    fn masked_field_eye_toggle_switches_reveal(cx: &mut TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| CommandTextField::new("s3cret-value", "", cx));
        field.update(cx, |field, _| field.masked = true);
        cx.update(|window, cx| {
            field.read(cx).focus_handle().focus(window);
            window.activate_window();
        });
        cx.run_until_parked();
        let dots = "\u{2022}".repeat(12);
        field.read_with(cx, |field, _| {
            assert!(!field.reveal);
            assert_eq!(field.display_text(), dots, "默认打码");
        });
        let before = field.read_with(cx, |field, _| field.selection.clone());
        let bounds = cx
            .debug_bounds("field-reveal")
            .expect("掩码字段必须渲染眼睛钮");
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        field.read_with(cx, |field, _| {
            assert!(field.reveal);
            assert_eq!(field.display_text(), "s3cret-value", "明文可见");
            assert_eq!(field.selection, before, "钮上点击不得移动光标");
        });
        let bounds = cx.debug_bounds("field-reveal").expect("再点时钮仍在");
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        field.read_with(cx, |field, _| {
            assert!(!field.reveal);
            assert_eq!(field.display_text(), dots, "回到打码");
        });
    }

    /// 鼠标按住拖拽必须能全选文本（回归「只能 Ctrl+A 全选，鼠标拖不出选区」）。
    #[gpui::test]
    fn mouse_drag_selects_all_text(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseButton, point, px};

        let (field, cx) = cx.add_window_view(|_, cx| CommandTextField::new("hello world", "", cx));
        cx.update(|window, _cx| {
            window.activate_window();
        });
        cx.simulate_mouse_down(
            point(px(10.0), px(15.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_move(
            point(px(400.0), px(15.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            point(px(400.0), px(15.0)),
            MouseButton::Left,
            Modifiers::none(),
        );
        field.read_with(cx, |field, _| {
            assert_eq!(
                field.selection,
                0..field.utf16_len(),
                "从行首拖到行尾应全选，松键不清选区"
            );
        });
    }

    /// 双击选词：落在词中选中整词，落在空白上选中空白段。
    #[gpui::test]
    fn double_click_selects_word(cx: &mut TestAppContext) {
        let (field, cx) = cx.add_window_view(|_, cx| CommandTextField::new("hello world", "", cx));
        // "hello world"：h=0..5，空格=5，w=6..11（UTF-16 偏移）
        field.update(cx, |field, _| {
            assert_eq!(field.word_range_at(2), 0..5, "词中双击选中整词");
            assert_eq!(field.word_range_at(5), 5..6, "空白双击选中空白段");
            assert_eq!(field.word_range_at(7), 6..11, "词中双击选中整词");
            assert_eq!(field.word_range_at(11), 6..11, "末尾双击归到最后一个词");
        });
    }

    #[gpui::test]
    fn right_click_menu_pastes_into_field(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseButton, point, px};

        let (field, cx) = cx.add_window_view(|_, cx| CommandTextField::new("", "", cx));
        cx.update(|window, cx| {
            field.read(cx).focus_handle().focus(window);
            window.activate_window();
        });
        cx.write_to_clipboard(ClipboardItem::new_string("粘贴测试😀".into()));
        cx.simulate_mouse_down(
            point(px(20.0), px(15.0)),
            MouseButton::Right,
            Modifiers::none(),
        );
        field.read_with(cx, |field, _| assert!(field.has_context_menu()));
        cx.simulate_click(point(px(30.0), px(25.0)), Modifiers::none());
        field.read_with(cx, |field, _| {
            assert_eq!(field.value(), "粘贴测试😀");
            assert!(!field.has_context_menu());
        });
    }

    #[gpui::test]
    fn ime_composition_replaces_marked_range_without_losing_text(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        let (field, cx) = cx.add_window_view(|_, cx| CommandTextField::new("你好AB", "", cx));
        field.update_in(cx, |field, window, cx| {
            field.selection = 2..4;
            field.replace_and_mark_text_in_range(None, "zhong", None, window, cx);
            assert_eq!(field.value(), "你好zhong");
            assert_eq!(field.marked_text_range(window, cx), Some(2..7));
            field.replace_and_mark_text_in_range(None, "中", None, window, cx);
            assert_eq!(field.value(), "你好中");
            assert_eq!(field.marked_text_range(window, cx), Some(2..3));
            field.replace_text_in_range(None, "中", window, cx);
            assert_eq!(field.value(), "你好中");
            assert!(field.marked_text_range(window, cx).is_none());
        });
    }

    #[test]
    fn backward_deletion_locates_one_unicode_scalar() {
        let text = "中😀a";
        assert_eq!(&text[previous_char_start(text, text.len())..], "a");
        let end = "中😀".len();
        assert_eq!(&text[previous_char_start(text, end)..end], "😀");
        assert_eq!(previous_char_start(text, "中".len()), 0);
        assert_eq!(previous_char_start(text, 0), 0);
    }
}
