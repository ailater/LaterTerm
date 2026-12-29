//! Main terminal view component for GPUI.
//!
//! This module provides [`TerminalView`], the primary component for embedding terminals
//! in GPUI applications. It manages:
//!
//! - **I/O Streams**: Accepts arbitrary [`Read`]/[`Write`]
//!   streams, allowing integration with any PTY implementation
//! - **Event Handling**: Keyboard and mouse input, with configurable callbacks
//! - **Rendering**: Efficient canvas-based rendering via [`TerminalRenderer`]
//! - **Configuration**: Font, colors, dimensions, and padding via [`TerminalConfig`]
//!
//! # Architecture
//!
//! The terminal uses a push-based async I/O architecture:
//!
//! 1. A background thread reads bytes from the PTY stdout in 4KB chunks
//! 2. Bytes are sent through a [flume](https://docs.rs/flume) channel to an async task
//! 3. The async task processes bytes through the VTE parser and calls `cx.notify()`
//! 4. GPUI repaints the terminal with the updated grid
//!
//! This approach ensures the terminal only wakes when data arrives, avoiding polling.
//!
//! # Thread Safety
//!
//! - [`TerminalView`] itself is not `Send` (it contains GPUI handles)
//! - The stdin writer is wrapped in `Arc<parking_lot::Mutex<>>` for thread-safe writes
//! - Callbacks ([`ResizeCallback`], [`KeyHandler`]) must be `Send + Sync`
//!
//! # Example
//!
//! ```ignore
//! use gpui::{Context, Edges, px};
//! use gpui_terminal::{ColorPalette, TerminalConfig, TerminalView};
//! use laterterm_core::TerminalSession;
//!
//! // In a GPUI window context（session 由 laterterm-local / laterterm-ssh 提供）:
//! let terminal = cx.new(|cx| {
//!     TerminalView::new(session, TerminalConfig::default(), cx)
//!         .with_exit_callback(|_, cx| {
//!             cx.quit();
//!         })
//! });
//!
//! // Focus the terminal to receive keyboard input
//! terminal.read(cx).focus_handle().focus(window);
//! ```

use crate::cmdline::{CapturedCommand, CmdlineRow, CmdlineTracker, GridProbe};
use crate::colors::ColorPalette;
use crate::event::{GpuiEventProxy, TerminalEvent};
use crate::input::keystroke_to_bytes;
use crate::render::{FrameSnapshot, TerminalRenderer, search_match_rect, selection_row_spans};
use crate::terminal::TerminalState;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point as AlacPoint, Side};
use alacritty_terminal::selection::{
    Selection as AlacSelection, SelectionType as AlacSelectionType,
};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{ClearMode, Handler as AnsiHandler};
use gpui::{
    Edges, ElementInputHandler, EntityInputHandler, UTF16Selection, prelude::FluentBuilder, *,
};
use laterterm_core::{BackendKind, TerminalSession};
use laterterm_ui::{UiPalette, tint_hsla};
use std::io::{Read, Write};
use std::ops::Range;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

// 诊断只在进程启动时开启；不记录字体名或终端内容。
fn font_trace_requested(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

fn font_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| font_trace_requested(std::env::var_os("LATERTERM_FONT_TRACE").as_deref()))
}

fn font_trace_reason(
    enabled: bool,
    needs_measurement: bool,
    font_changed: bool,
) -> Option<&'static str> {
    if enabled && needs_measurement {
        Some(if font_changed {
            "font_change"
        } else {
            "initial"
        })
    } else {
        None
    }
}

/// 绘制期性能观测：`LATERTERM_RENDER_TRACE=1` 时每帧输出一行锁窗口与绘制耗时。
/// 与 font_trace 的分工：font_trace 只在重测量帧打印，采不到稳态帧；本通道专供
/// 「锁持有时长」前后对照采集（快照优化前=整段持锁绘制，优化后=仅快照复制）。
/// 字段口径钉死（改造前后同名同义，对照只认 paint_lock_hold_ms）：
/// - paint_lock_wait_ms  等待 paint 锁的时长
/// - paint_lock_hold_ms  锁持有时长＝锁获取成功→guard 释放的完整窗口
///   （快照前＝历史行读取+实体写+网格绘制+三段覆盖层全程；
///   快照后＝仅可见网格快照复制）
/// - snapshot_ms         快照复制本体时长（快照后恒等于 paint_lock_hold_ms；
///   快照前的代码无此字段）
/// - paint_ms            渲染器 paint(_frame) 本体时长（不含覆盖层）
/// - overlay_ms          搜索/选区/预编辑三段覆盖层时长
/// - paint_closure_ms    canvas paint 闭包整段时长
/// - cells               本帧绘制覆盖的可见格数（行×列）
fn render_trace_requested(value: Option<&std::ffi::OsStr>) -> bool {
    value == Some(std::ffi::OsStr::new("1"))
}

fn render_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        render_trace_requested(std::env::var_os("LATERTERM_RENDER_TRACE").as_deref())
    })
}

/// 终端光标形状。与 laterterm-config 的同名枚举一一对应，由 app 层映射
/// （两 crate 不互依，各自持一份定义）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorStyle {
    /// 方块（默认，占满整格）。
    Block,
    /// 竖线（光标列左缘的细竖条）。
    Bar,
    /// 下划线（贴格底的横条）。
    Underline,
}

/// Configuration for terminal creation and runtime updates.
///
/// This struct defines the terminal's appearance and behavior, including
/// grid dimensions, font settings, scrollback buffer, and color scheme.
///
/// # Default Values
///
/// | Field | Default |
/// |-------|---------|
/// | `cols` | 80 |
/// | `rows` | 24 |
/// | `font_family` | "monospace" |
/// | `font_size` | 14px |
/// | `scrollback` | 10000 |
/// | `line_height_multiplier` | 1.0 |
/// | `padding` | 0px all sides |
/// | `colors` | Default palette |
///
/// # Example
///
/// ```ignore
/// use gpui::{Edges, px};
/// use gpui_terminal::{ColorPalette, TerminalConfig};
///
/// let config = TerminalConfig {
///     cols: 120,
///     rows: 40,
///     font_family: "JetBrains Mono".into(),
///     font_size: px(13.0),
///     scrollback: 50000,
///     line_height_multiplier: 1.0,
///     padding: Edges::all(px(10.0)),
///     colors: ColorPalette::builder()
///         .background(0x1a, 0x1a, 0x1a)
///         .foreground(0xe0, 0xe0, 0xe0)
///         .build(),
/// };
/// ```
///
/// # Runtime Updates
///
/// Configuration can be updated at runtime via [`TerminalView::update_config`].
/// This is useful for implementing features like dynamic font sizing:
///
/// ```ignore
/// terminal.update(cx, |terminal, cx| {
///     let mut config = terminal.config().clone();
///     config.font_size += px(1.0);
///     terminal.update_config(config, cx);
/// });
/// ```

#[derive(Clone, Debug)]
pub struct TerminalConfig {
    /// Number of columns (character width) in the terminal
    pub cols: usize,

    /// Number of rows (lines) in the terminal
    pub rows: usize,

    /// Font family name (e.g., "Fira Code", "JetBrains Mono")
    pub font_family: String,

    /// Font size in pixels
    pub font_size: Pixels,

    /// Maximum number of scrollback lines to keep in history
    pub scrollback: usize,

    /// Multiplier for line height to accommodate tall glyphs (e.g., nerd fonts)
    /// Default is 1.0 (no extra height)
    pub line_height_multiplier: f32,

    /// Padding around the terminal content (top, right, bottom, left)
    /// The padding area renders with the terminal's background color
    pub padding: Edges<Pixels>,

    /// Color palette for terminal colors (16 ANSI colors, 256 extended colors,
    /// foreground, background, and cursor colors)
    pub colors: ColorPalette,

    /// 是否启用连字（calt）。默认启用；关闭后 `->` 等序列按单字符渲染。
    pub ligatures: bool,

    /// 备选字体链：主字体缺字时按序回退（如 CJK 字体）；空表示系统默认回退。
    pub font_fallbacks: Vec<String>,

    /// 光标闪烁。默认开启；关闭后光标常显。
    pub cursor_blink: bool,

    /// 光标形状：方块 / 竖线 / 下划线。默认方块。
    pub cursor_style: CursorStyle,

    /// 平滑滚动：滚轮/触控板按像素累积连续滚动，而不是一次跳一整行。
    /// 默认开启。
    pub smooth_scrolling: bool,

    /// 选中即复制：左键拖拽/双击/三击出有效选区后松开，自动写入剪贴板
    /// （Deepin 终端同款体验）。默认开启。
    pub copy_on_select: bool,

    /// 终端 bell 时发送系统桌面通知。默认关闭（bell 走视觉提示，测试环境不外发）。
    pub bell_notification: bool,

    /// kitty keyboard protocol 支持开关（默认 false）。开启后允许应用经
    /// `CSI > 1u` / `CSI ? u` 协商启用 disambiguate 层编码（Esc 与修饰文本键
    /// 转 CSI u，见 input.rs）。默认关闭：本端编码表是手写风险面，未经真实
    /// 应用（fish/tmux）验证前不默认开启——对齐 alacritty_terminal Config
    /// 的默认（term/mod.rs `kitty_keyboard: Default::default()` = false）。
    pub kitty_keyboard: bool,

    /// 终端背景不透明度（0.15~1.0）。1.0 = 完全不透明（历史行为，default
    /// 底色满幅绘制）；<1.0 时整幅 default 底色跳绘、单元格背景 quad 按
    /// alpha 缩放，窗口底色由宿主层（如 LaterTerm 工作区根容器）承载。
    pub background_opacity: f32,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            cols: 80,
            rows: 24,
            font_family: "monospace".into(),
            font_size: px(14.0),
            scrollback: 10000,
            line_height_multiplier: 1.0,
            padding: Edges::all(px(0.0)),
            colors: ColorPalette::default(),
            ligatures: true,
            font_fallbacks: Vec::new(),
            cursor_blink: true,
            cursor_style: CursorStyle::Block,
            smooth_scrolling: true,
            copy_on_select: true,
            bell_notification: false,
            kitty_keyboard: false,
            background_opacity: 1.0,
        }
    }
}

/// Callback type for PTY resize notifications.
///
/// This callback is invoked when the terminal grid dimensions change,
/// typically due to window resizing. The callback receives the new
/// column and row counts.
///
/// # Arguments
///
/// * `cols` - New number of columns (characters wide)
/// * `rows` - New number of rows (lines tall)
///
/// # Thread Safety
///
/// This callback must be `Send + Sync` as it may be called from the render thread.
///
/// # Example
///
/// ```ignore
/// // 默认回调已把 resize 转发给 TerminalSession；仅特殊后端才需要覆盖：
/// terminal.with_resize_callback(move |cols, rows, pixel_width, pixel_height| {
///     custom_backend.resize(cols, rows, pixel_width, pixel_height);
/// });
/// ```
///
/// 像素参数（格子数 × 实测单格像素）随行/列一起下发：PTY 的
/// `ws_xpixel/ws_ypixel` 为 0 会让依赖像素密度的程序（堡垒机二维码、
/// 图片协议等）误判窗口大小，下游必须透传而不是归零。
pub type ResizeCallback = Box<dyn Fn(usize, usize, u16, u16) + Send + Sync>;

/// Callback type for key event interception.
///
/// This callback is invoked before the terminal processes a key event,
/// allowing you to intercept and handle specific key combinations.
///
/// # Arguments
///
/// * `event` - The key down event from GPUI
///
/// # Returns
///
/// * `true` - Consume the event (terminal will not process it)
/// * `false` - Let the terminal handle the event normally
///
/// # Thread Safety
///
/// This callback must be `Send + Sync`.
///
/// # Example
///
/// ```ignore
/// terminal.with_key_handler(|event| {
///     let keystroke = &event.keystroke;
///
///     // Intercept Ctrl++ for font size increase
///     if keystroke.modifiers.control && (keystroke.key == "+" || keystroke.key == "=") {
///         // Handle font size increase
///         return true; // Consume the event
///     }
///
///     // Intercept Ctrl+- for font size decrease
///     if keystroke.modifiers.control && keystroke.key == "-" {
///         // Handle font size decrease
///         return true;
///     }
///
///     false // Let terminal handle all other keys
/// });
/// ```
pub type KeyHandler = Box<dyn Fn(&KeyDownEvent) -> bool + Send + Sync>;

/// 实际用户输入写入成功后的观察口（控制键与文本/IME 提交共用，预编辑不触发）。
pub type InputCallback = Box<dyn Fn(&[u8]) + Send + Sync>;

/// 用户回车提交的命令行观察口（历史面板数据源，见 [`crate::cmdline`]）。
pub type CommandCallback = Box<dyn Fn(CapturedCommand) + Send + Sync>;

/// 会话输出观察口：读线程合批后的原始字节（UTF-8，SSH 已在会话层转码）。
pub type OutputCallback = Box<dyn Fn(&[u8]) + Send + Sync>;

/// Callback for terminal bell events.
///
/// This callback is invoked when the terminal bell is triggered (BEL character,
/// ASCII 0x07), allowing you to play a sound or show a visual indicator.
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
///
/// # Example
///
/// ```ignore
/// terminal.with_bell_callback(|window, cx| {
///     // Option 1: Visual bell (flash the window or show an indicator)
///     // Option 2: Play a sound
///     // Option 3: Notify the user via system notification
/// });
/// ```
pub type BellCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>)>;

/// Callback for terminal title changes.
///
/// This callback is invoked when the terminal title changes via escape sequences
/// (OSC 0, OSC 2), allowing you to update the window or tab title.
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
/// * `title` - The new title string
///
/// # Example
///
/// ```ignore
/// terminal.with_title_callback(|window, cx, title| {
///     // Update the window title
///     // Or update a tab label in a tabbed interface
///     println!("Terminal title changed to: {}", title);
/// });
/// ```
pub type TitleCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>, &str)>;

/// Callback for clipboard store requests.
///
/// This callback is invoked when the terminal wants to store data to the clipboard
/// via OSC 52 escape sequence. Applications like tmux and vim can use this to
/// copy text to the system clipboard.
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
/// * `text` - The text to store in the clipboard
///
/// # Example
///
/// ```ignore
/// use gpui_terminal::Clipboard;
///
/// terminal.with_clipboard_store_callback(|window, cx, text| {
///     if let Ok(mut clipboard) = Clipboard::new() {
///         clipboard.copy(text).ok();
///     }
/// });
/// ```
pub type ClipboardStoreCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>, &str)>;

/// 复制成功通知回调。
///
/// 选区复制成功（选中即复制路径）后触发，携带写入剪贴板的字符数，
/// 供宿主弹「已复制 N 字符」提示。
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
/// * `chars` - 实际写入剪贴板的字符数
///
/// # Example
///
/// ```ignore
/// terminal.with_copy_notice_callback(|window, cx, chars| {
///     // 在窗口右下角弹 toast：已复制 chars 个字符
/// });
/// ```
pub type CopyNoticeCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>, usize)>;

/// 粘贴请求回调。
///
/// 用户在终端视图内按下粘贴快捷键（Ctrl+Shift+V / Shift+Insert）时触发，
/// 由宿主决定读取剪贴板与多行确认流程；搜索打开期间不触发（按键被搜索拦截）。
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
///
/// # Example
///
/// ```ignore
/// terminal.with_paste_request_callback(|window, cx| {
///     // 读剪贴板 → 多行则弹确认 → 写 PTY
/// });
/// ```
pub type PasteRequestCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>)>;

/// Callback for terminal exit events.
///
/// This callback is invoked when the terminal process exits (e.g., shell exits,
/// process terminates). This is detected when the PTY reader reaches EOF.
///
/// # Arguments
///
/// * `window` - The GPUI window
/// * `cx` - The context for the TerminalView
///
/// # Example
///
/// ```ignore
/// terminal.with_exit_callback(|window, cx| {
///     // Option 1: Quit the application
///     cx.quit();
///
///     // Option 2: Close this terminal tab/pane
///     // terminal_manager.close_terminal(terminal_id);
///
///     // Option 3: Show an exit message
///     // show_notification("Terminal exited");
/// });
/// ```
pub type ExitCallback = Box<dyn Fn(&mut Window, &mut Context<TerminalView>)>;

/// The main terminal view component for GPUI applications.
///
/// `TerminalView` is a GPUI entity that implements the [`Render`] trait,
/// providing a complete terminal emulator that can be embedded in any GPUI application.
///
/// # Responsibilities
///
/// - **Terminal State**: Manages the grid, cursor, and colors via [`TerminalState`]
/// - **I/O Streams**: Reads from PTY stdout and writes to PTY stdin
/// - **Event Handling**: Processes keyboard, mouse, and resize events
/// - **Rendering**: Paints text, backgrounds, and cursor via [`TerminalRenderer`]
/// - **Callbacks**: Dispatches events to user-provided callbacks
///
/// # Creating a Terminal
///
/// Use [`TerminalView::new`] within a GPUI entity context:
///
/// ```ignore
/// let terminal = cx.new(|cx| {
///     TerminalView::new(writer, reader, config, cx)
///         .with_resize_callback(resize_callback)
///         .with_exit_callback(|_, cx| cx.quit())
/// });
/// ```
///
/// # Focus
///
/// The terminal must be focused to receive keyboard input:
///
/// ```ignore
/// terminal.read(cx).focus_handle().focus(window);
/// ```
///
/// # Callbacks
///
/// Configure behavior through builder methods:
///
/// - [`with_resize_callback`](Self::with_resize_callback) - PTY size changes
/// - [`with_exit_callback`](Self::with_exit_callback) - Process exit
/// - [`with_key_handler`](Self::with_key_handler) - Key event interception
/// - [`with_bell_callback`](Self::with_bell_callback) - Terminal bell
/// - [`with_title_callback`](Self::with_title_callback) - Title changes
/// - [`with_clipboard_store_callback`](Self::with_clipboard_store_callback) - Clipboard writes
///
/// # Thread Safety
///
/// `TerminalView` is not `Send` as it contains GPUI handles. The stdin writer
/// is internally wrapped in `Arc<parking_lot::Mutex<>>` for safe concurrent access.
pub struct TerminalView {
    /// The terminal state managing the grid and VTE parser
    state: TerminalState,

    /// 会话后端类别（构造时从 `session.backend()` 定格）：cwd 继承只对本地
    /// 会话有意义——SSH 会话即便远端 shell 上报 OSC 7，路径也属远端，
    /// 不能喂给本地 spawn（见 [`Self::cwd`]）。
    backend: BackendKind,

    /// The renderer for drawing terminal content
    renderer: TerminalRenderer,

    /// 标记下一次字体度量对应配置变更而非首次渲染。
    font_trace_changed: bool,

    /// Focus handle for keyboard event handling
    focus_handle: FocusHandle,

    /// Writer for sending input to the terminal process
    stdin_writer: Arc<parking_lot::Mutex<Box<dyn Write + Send>>>,

    /// stdin 后台泵的发送端（懒启动）：首个超限载荷（见 STDIN_INLINE_MAX）
    /// 才拉起泵线程并置 Some；此后所有写点（含小块键入）一律入队，与待发
    /// 粘贴保持 FIFO 序。None = 泵未启动，走调用线程同步直写（缺省路径，
    /// 既有测试的确定性依赖它——替身 writer 的断言都是同步读）。
    stdin_pump: parking_lot::Mutex<Option<StdinPump>>,

    /// Receiver for terminal events from the event proxy
    event_rx: mpsc::Receiver<TerminalEvent>,

    /// Configuration used to create this terminal
    config: TerminalConfig,

    /// Async task that reads bytes and notifies the view (push-based)
    #[allow(dead_code)]
    _reader_task: Task<()>,
    /// 光标闪烁任务（可配置开关；关闭时不产生重绘）
    _blink_task: Task<()>,
    /// 数据保活任务：兜底唤醒丢失时强制刷新（每 200ms 检查一次数据版本）
    _sync_task: Task<()>,
    /// 已渲染的数据版本号（主线程侧），与 state.data_epoch() 对账。
    rendered_epoch: u64,
    /// 上次强制刷新时刻（主线程侧，reader_task 的 drain 批内读写）：输出
    /// 洪峰的 refresh 节流状态，见 PTY_REFRESH_MIN_INTERVAL 注记。
    last_refresh_at: Option<std::time::Instant>,
    /// 最近一次渲染的时刻（UNIX 毫秒；与 rendered_epoch 同款的主线程字段
    /// 模式，blink tick 在实体更新内读取，无需原子量）：blink 停摆门控的
    /// 依据——隐藏标签/最小化期间不翻转相位、不产生无效重绘。
    last_paint: u64,

    /// UI 语义色板（搜索栏/选区/URL 覆盖层/兜底底色的取色源）：由宿主经
    /// [`Self::set_ui_palette`] 注入（app-unified 线在创建视图时下发、主题
    /// 热更新时随 update_config 链刷新）；注入前用 [`fallback_ui_palette`]
    /// 兜底（Tokyo Night 字面值，稳态下不可见）。终端 16 色体系不归它管
    ///（走 TerminalConfig.colors / renderer.palette），两套体系互不覆盖。
    ui: UiPalette,

    /// URL 悬停探测去重键 `(行, 列, display_offset)`：与上轮全等则跳过
    /// 本轮 resolve_url_span_at（持 term 锁逐列扫行的热点前置短路，同格
    /// 重复 move 零锁开销）。滚动改变 display_offset → 键变化 → 天然失效
    /// 重探。display_offset 用 usize（与 [`ScrollSummary`] 同型）：scrollback
    /// 经 config sanitize clamp(1_000, 1_000_000)，u16 会截断致滚动后漏探测。
    last_url_probe: Option<(usize, usize, usize)>,
    /// 光标闪烁当前相位（true=可见）。
    blink_on: Arc<std::sync::atomic::AtomicBool>,
    /// 最近一次用户键入的时刻（键入稳显窗口判定，仅主线程读写）：
    /// 闪烁开启时连续输入保持光标常亮，停手超过一个闪烁间隔才恢复相位
    /// 翻转（iTerm2/VS Code 同款惯例）。见 commit_input 与 blink 任务。
    last_input_at: Option<std::time::Instant>,
    /// 平滑滚动残差：不足一行的像素滚动累积于此（单位：行，可为小数）。
    scroll_residual: f32,

    /// 绘制期快照缓冲池：帧尾归还 [`FrameSnapshot`]，下帧 canvas 闭包取出并用
    /// [`FrameSnapshot::capture_into`] 复用 rows/row 容量（稳态帧零行分配）。
    /// 只有主线程 canvas 闭包经此互斥体取还，实际无竞争。
    snapshot_cache: Arc<parking_lot::Mutex<Option<FrameSnapshot>>>,

    /// Callback to notify the PTY about size changes
    resize_callback: Option<Arc<ResizeCallback>>,
    /// 已同步到会话的首帧尺寸；会话初始尺寸不一定等于网格配置。
    session_size: Arc<parking_lot::Mutex<Option<(usize, usize)>>>,

    /// Optional callback to intercept key events before terminal processing
    key_handler: Option<Arc<KeyHandler>>,

    /// 用户输入提交观察口；广播目标 write_input 不触发，避免递归广播。
    input_callback: Option<InputCallback>,

    /// 命令行采集状态机（历史面板数据源）；未设置 command_callback 时不运行。
    cmdline: CmdlineTracker,
    /// 命令行采集回调：独立于 input_callback 的单槽，广播与采集互不顶替。
    command_callback: Option<CommandCallback>,
    /// 会话输出观察回调（宿主在运行中的窗格上取字节流，如工作流门控）。
    output_callback: Option<OutputCallback>,
    /// 用户键入引发的回显在途块数：读线程每 send 一块 +1，消费端把一批
    /// （drain 合并的若干块）摄取上屏后按块数 −1。>0 = 已有键入的回显到了
    /// 读线程、还没落网格。回车时非零即放弃采集（宁漏勿错，见
    /// commit_input_bytes）；程序下发（write_input / send_text）不走用户键入
    /// 路径，不计数。
    pending_echo_batches: Arc<std::sync::atomic::AtomicUsize>,

    /// Callback for terminal bell events
    bell_callback: Option<BellCallback>,

    /// 最近一次绘制的内容原点（padding 内侧）；URL 点击检测用
    pub(crate) last_content_origin: Option<Point<Pixels>>,

    /// 鼠标悬停命中的 URL：`(url, 屏幕行, 起始列, 结束列)`（结束列开区间）。
    /// 悬停显示下划线 + 小手光标；Ctrl+左键才跳转。
    url_hover: Option<(String, usize, usize, usize)>,

    /// Callback for terminal title changes
    title_callback: Option<TitleCallback>,

    /// Callback for clipboard store requests
    clipboard_store_callback: Option<ClipboardStoreCallback>,

    /// 复制成功通知回调（选中即复制路径触发，携带字符数）
    copy_notice_callback: Option<CopyNoticeCallback>,

    /// 粘贴请求回调（终端视图内粘贴快捷键触发，由宿主走确认流程）
    paste_request_callback: Option<PasteRequestCallback>,

    /// Callback for terminal exit events
    exit_callback: Option<ExitCallback>,

    /// 滚动位置变化回调（供外部绘制滚动条指示器等）。
    scroll_callback: Option<ScrollCallback>,

    /// 上次上报的滚动摘要；与当前值不同才触发回调，防止 notify 风暴。
    last_scroll: Option<ScrollSummary>,
    /// 上次上报时的命令失败旗标：翻转也要触发 scroll 回调——工作区侧的
    /// 失败红点读本视图状态，而本视图变化只 notify 自己；回滚打满且钉底
    /// 时 scroll_summary 恒定，不带这个条件红点要等无关重绘才亮。
    last_failed: bool,
    /// 防抖在途标记：输出洪峰时合并为每 150ms 至多一次宿主刷新。
    scroll_report_scheduled: bool,

    /// 已按 SGR 1006 上报给应用的按下键（目前仅左键）；
    /// 用于拖拽移动的按钮编码与 release 配对，take() 释放防悬挂标记。
    mouse_down_reported: Option<MouseButton>,

    /// 本地 Simple 选区的按下格：同格微拖时保留空选区，交给 mouse-up 清除；
    /// 真正拖出原格后选区变为非空，再拖回来仍可选择该单格。
    local_selection_origin: Option<AlacPoint>,

    /// 最近一次移动上报的去重键（视口列, 视口行, 修饰位）；
    /// 同格且修饰位未变的连续 move 不重发（按 cell 上报语义，防逐像素刷 PTY）。
    last_motion_report: Option<(usize, usize, u8)>,

    /// Text currently being composed by the system input method.
    marked_text: String,

    /// 回滚搜索状态；打开时终端按键被拦截为搜索输入，不再写入 PTY。
    search: Option<SearchState>,

    /// 上次搜索的查询词（close_search 存档）：重开搜索时回填并立即扫描，
    /// 免去重复敲词。跨开关/✕/Esc 全部关闭路径保留，视图销毁即失。
    search_last_query: String,

    /// 回滚搜索世代号：每次真正发起后台扫描自增；扫描完成仅世代相等才
    /// 写回（过期结果丢弃——空查询清空与关开搜索靠 bump 作废在飞扫描）。
    search_generation: u64,
    /// 搜索扫描单飞在飞标记：true 期间新查询只记 pending，在飞完成后补发
    ///（同屏至多一份快照，不随防抖连发叠加内存）。
    search_inflight: bool,
    /// Shift+Enter 消费挂起时记下的「写回落首命中后补跳上一条」诉求，
    /// 携带发起时的世代号：仅该代写回时补跳（世代推进即作废，无需手动
    /// 清理——后台化把同步版「先出结果再上移」拆为两步）。
    search_prev_after_write: Option<u64>,

    /// 终端内文件传输的键盘接管 gate：Some(flavor) = 协议传输进行中，
    /// stdin 全部写点经 [`Self::pty_write`] 被吞（Esc 特判取消序列除外）。
    /// 由宿主工作区在传输 Started/Finished/Failed 事件时经
    /// [`Self::set_transfer_active`] 开关（事件驱动，非视图自检测——视图
    /// 只见 VT 解析后的网格，协议字节根本不到这里）。
    /// Arc 供 stdin 泵线程共享：泵出时刻须复核 gate（入队后才开启的传输
    /// 不得被粘贴污染）。
    transfer_gate: Arc<parking_lot::Mutex<Option<TransferFlavor>>>,

    /// 所属窗口句柄；首帧 render 时记录，PTY 数据路径用它把 notify
    /// 绑定到窗口上下文，避免后台任务通知不触发窗口重绘。
    window_handle: Option<AnyWindowHandle>,
}

/// 终端内文件传输的协议族（键盘接管 gate 的取消序列按此分流）。
///
/// 与 laterterm-transfer 的同名概念一一对应；termview 不依赖传输 crate，
/// gate 只需要「按协议族写哪个取消序列」这一事实。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferFlavor {
    /// trzsz（trz/tsz）：取消 = 单字节 0x03（ETX，trzsz 协议中断口径）。
    Trzsz,
    /// ZMODEM（rz/sz）：取消 = 5×CAN（lrzsz 惯例，连按 5 次 Ctrl+X 同款）。
    Zmodem,
}

/// 搜索栏状态。
#[derive(Clone)]
struct SearchState {
    query: String,
    matches: Vec<crate::terminal::SearchMatch>,
    /// 当前命中的下标（在 matches 中循环移动）。
    current: usize,
    /// 大小写敏感（搜索栏 Aa 按钮切换）。
    case_sensitive: bool,
    /// 正则模式（Alt+R / .* 钮切换；开启时全字禁用——互斥语义，
    /// 正则用户自行写 \b）。
    regex: bool,
    /// 全字匹配（Alt+W / W 钮切换；正则开启时置灰无效）。
    whole_word: bool,
    /// 非法正则的内联报错（Some 时计数区红字「正则无效：<msg>」替代，
    /// 上次有效结果保留不动不滚动）。
    regex_error: Option<String>,
    /// 查询/选项变化后的防抖搜索在途标记（150ms 合并连击；
    /// Enter 在此标记置位时同步提交挂起的搜索）。
    search_pending: bool,
}

/// 搜索栏计数文案：空查询 0/0 / 无命中 / n/m 三分支；非法正则时
/// 「正则无效：<msg>」红字替代计数（与计数共用一个槽位）。
fn search_counter_text(search: &SearchState) -> String {
    if let Some(error) = &search.regex_error {
        format!("正则无效：{error}")
    } else if search.query.is_empty() {
        "0/0".to_string()
    } else if search.matches.is_empty() {
        "无命中".to_string()
    } else {
        format!("{}/{}", search.current + 1, search.matches.len())
    }
}

/// 搜索栏方钮边长（24px）。地基线 tokens 暂未落地 H_CTRL_SM 档位 token，
/// 先以命名常量承接（唯一消费点：[`search_bar_button`]）；token 补齐后换绑。
const SEARCH_BUTTON_EDGE: f32 = 24.0;

/// blink 停摆门控阈值（毫秒）：约 3 个闪烁周期（530ms/次）无渲染即视为
/// 视图不可见，冻结相位（见 blink 任务的注记）。同值亦被 PTY 泵的可见性
/// 门控复用（paint_idle：隐藏窗格只 ingest 不 notify/refresh）。
const BLINK_IDLE_GATE_MS: u64 = 1500;

/// 光标闪烁相位翻转间隔。亦作键入稳显窗口时长：最后一次键入不足一个间隔
/// 时 blink 任务跳过翻转保持常亮（iTerm2/VS Code 同款惯例）。
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);

/// PTY 消费端单批上限（256KiB）：drain 合批的累计上限（见 reader_task 注记）。
/// 曾经 64KiB——大粘贴/全屏重绘的转义序列被 ZLE 放大到兆级时批数过多，
/// 每批一次 render 把输出洪峰期的主线程钉死在绘制上，键入回显在通道里
/// 积压几十秒（用户实测「粘贴多行后按回车卡几十秒才出来」）；ingest 本身
/// 便宜（VTE 解析 + 网格写入），放大单批、减少批数即放大消费速率。
const PTY_BATCH_LIMIT: usize = 256 * 1024;

/// 输出洪峰的 refresh 节流间隔：距上次强制刷新不足此值时跳过（notify 已
/// 标脏，vsync 帧自然上屏）。洪峰期每批 refresh 会让平台按最高帧率持续
/// 全量重绘，与批消费速率互相拖累；节流后消费端全速 drain，绘制合并到
/// 帧调度（Linux 兜底仍有 200ms 对账任务，见 sync_task 注记）。
const PTY_REFRESH_MIN_INTERVAL: Duration = Duration::from_millis(33);

/// stdin 同步直写上限（2KiB）：不超过它的载荷沿用调用线程同步直写（小块
/// 键入的既有语义——写错误同步可见，失败不广播/不采集）；超过它（大段
/// 粘贴 SQL/日志/脚本给慢消费程序：正忙 REPL、vim 重绘、嵌套 ssh）改为
/// 入队后台泵线程写出，主线程只做 flume 无界 send（不阻塞）。阈值取
/// N_TTY 行规程缓冲（4KiB）的一半：小块写入即便缓冲将满也大概率一次
/// 落地，大段粘贴才是无界阻塞的来源（alacritty/wezterm 同款规避）。
const STDIN_INLINE_MAX: usize = 2 * 1024;

/// stdin 泵的双队列发送端：数据 FIFO 之外单列取消通道，泵每轮先排干取消
/// 再写数据（取消序列必须越过待发粘贴，否则传输中止被粘贴洪流压住）。
/// 两个发送端随视图释放，泵线程 recv 出错后自然退出。
#[derive(Clone)]
struct StdinPump {
    /// 待写数据块（超限粘贴按 STDIN_INLINE_MAX 分块，或泵存活期的键入/
    /// 广播——排同一队列保持与粘贴的先后序）
    data: flume::Sender<Vec<u8>>,
    /// 传输取消序列（trzsz=0x03 / ZMODEM=5×CAN），优先于一切待发数据
    cancel: flume::Sender<TransferFlavor>,
}

/// 各协议的 stdin 取消序列（Esc 取消与浮条取消钮共用）。
fn transfer_cancel_bytes(flavor: TransferFlavor) -> &'static [u8] {
    match flavor {
        TransferFlavor::Trzsz => b"\x03",
        TransferFlavor::Zmodem => b"\x18\x18\x18\x18\x18", // 5×CAN
    }
}

/// UNIX 毫秒时间戳（last_paint 停摆门控用）。系统时钟回拨的最坏后果是
/// 闪烁多冻结一个周期，实时性不敏感场景可接受。
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// blink 停摆判定（纯函数供单测）：启用闪烁且距上次渲染超过阈值 → 冻结。
fn blink_frozen(enabled: bool, last_paint_ms: u64, now_ms: u64) -> bool {
    enabled && now_ms.saturating_sub(last_paint_ms) > BLINK_IDLE_GATE_MS
}

/// 键入稳显窗口判定（纯函数供单测）：距最后一次键入不足一个闪烁间隔 →
/// 跳过相位翻转保持常亮。连续输入（含方向键移动光标）期间光标不再周期性
/// 熄灭——否则熄灭窗口里画出的新位置不可见，体感即「按了没反应/丢帧」。
fn blink_steady_window(last_input: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last_input.is_some_and(|at| now.duration_since(at) < CURSOR_BLINK_INTERVAL)
}

/// 绘制停摆判定（纯函数供单测）：距上次实际渲染超过 BLINK_IDLE_GATE_MS 即
/// 视为视图当前不可见（后台页签 / zoom 合成单叶树后未挂载的非焦点窗格 /
/// 最小化）。与 [`blink_frozen`] 同阈值、同原始判据，但**不受**
/// `cursor_blink` 开关门控——PTY 泵只关心「本视图有没有在被渲染」，与闪烁
/// 设置无关（关闭闪烁时 blink_frozen 永不冻结，泵侧却仍需门控）。可见视图
/// 随所在窗口的每一帧刷新 last_paint（自持链条见 render 处注记），活跃期
/// 永不误停。
fn paint_idle(last_paint_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(last_paint_ms) > BLINK_IDLE_GATE_MS
}

/// 容器尺寸 → 网格行列：首帧 prepaint 与宿主预估
/// ([`TerminalView::grid_size_for`]) 的**唯一**换算口径——两侧各写一份的话，
/// 预估与实测只要差一列，PTY 就会在 shell 读过窗口尺寸之后、画出首个提示符
/// 之前被 resize（zsh `PROMPT_SP` 擦除标记因此折行，首行残留一个 `%`）。
/// 扣内边距后按单格像素向下取整；极小窗口钳到 1 行 1 列。
fn grid_size_within(
    size: Size<Pixels>,
    padding: Edges<Pixels>,
    cell_width: Pixels,
    cell_height: Pixels,
) -> (usize, usize) {
    let available_width: f32 = (size.width - padding.left - padding.right).into();
    let available_height: f32 = (size.height - padding.top - padding.bottom).into();
    let cols = ((available_width.max(0.0) / f32::from(cell_width).max(1.0)) as usize).max(1);
    let rows = ((available_height.max(0.0) / f32::from(cell_height).max(1.0)) as usize).max(1);
    (cols, rows)
}

/// 兜底色板：`UiPalette::from_theme` 依赖 laterterm-config 的 ThemeColors，
/// 而 termview 不依赖 config（后续 SSH 线的依赖方向约束），故按地基线
/// laterterm-ui `palette_tests::tokyo_night_palette_pinned` 锁定的
/// Tokyo Night 值字面构造（两侧注释交叉引用：该测试改动需同步此处）。
/// 仅作 [`TerminalView::set_ui_palette`] 注入前的过渡初值——app 层创建
/// 视图即下发真实主题色板，本值在稳态下不可见。
fn fallback_ui_palette() -> UiPalette {
    UiPalette {
        base_bg: Hsla::from(rgb(0x0E0E14)),
        terminal_bg: Hsla::from(rgb(0x1A1B26)),
        panel_bg: Hsla::from(rgb(0x222432)),
        card_bg: Hsla::from(rgb(0x2B2C3E)),
        elevated_bg: Hsla::from(rgb(0x2F3144)),
        hover_bg: Hsla::from(rgb(0x33354A)),
        active_bg: Hsla::from(rgb(0x3B3D56)),
        selected_bg: Hsla::from(rgb(0x354161)),
        border: Hsla::from(rgb(0x1A1D29)),
        divider: Hsla::from(rgb(0x262838)),
        border_strong: Hsla::from(rgb(0x59628E)),
        text: Hsla::from(rgb(0xC0CAF5)),
        text_secondary: Hsla::from(rgb(0x888CA0)),
        text_muted: Hsla::from(rgb(0x414868)),
        text_disabled: Hsla::from(rgb(0x31374F)),
        accent: Hsla::from(rgb(0x7AA2F7)),
        accent_hover: Hsla::from(rgb(0xAAC4FA)),
        danger: Hsla::from(rgb(0xF7768E)),
        warning: Hsla::from(rgb(0xE0AF68)),
        success: Hsla::from(rgb(0x9ECE6A)),
        hover_tint: Hsla::from(gpui::rgba(0xA9B1D61F)),
        overlay_scrim: Hsla::from(rgb(0x161720)).opacity(0.96),
    }
}

/// 搜索栏 24px 方钮工厂（Aa / .* / W / ▲ / ▼ / ✕）。
///
/// termview 本地实现：laterterm-ui 控件工厂的 ui_button / icon_button 是
/// 30px 大档，与本搜索栏的紧凑档不符，且按钮需接入 `Context<TerminalView>`
/// 监听器，故按同一 token 体系做 24px 紧凑版；
/// 色值全部取 UiPalette 语义槽（disable 退隐档口径见 tokens 约定④）。
/// 所有钮 on_mouse_down 首句 `cx.stop_propagation()`（先例 workspace.rs
/// 右键菜单项）：点击不落入底层网格建选区；禁用钮只吞点击不动作。
///
/// 字形钮（▲▼/Aa/.*/W）保留文本实现：SVG 图标经 AssetSource 挂在 app 层，
/// termview 无资产源可解析路径。
fn search_bar_button(
    cx: &mut Context<TerminalView>,
    ui: &UiPalette,
    disabled_text: Hsla,
    label: &'static str,
    active: bool,
    disabled: bool,
    on_click: impl Fn(&mut TerminalView, &mut Context<TerminalView>) + 'static,
) -> Div {
    // 开启 = accent 描边高亮；关闭 = 弱化文字 + 提亮档边（有意变更：
    // 0x363B54 游离值统一到 border_strong，见 laterterm-ui 约定④）；
    // 禁用 = 字 text_disabled + 边 border_strong（同提亮档，约定④）无 hover
    let (text, border) = if disabled {
        // 禁用边同 border_strong：border 暗档压黑 scrim 底上近隐形
        (disabled_text, ui.border_strong)
    } else if active {
        (ui.accent, ui.accent)
    } else {
        (ui.text_muted, ui.border_strong)
    };
    let hover_bg = ui.hover_bg;
    let base = div()
        .size(px(SEARCH_BUTTON_EDGE))
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .text_size(px(11.0))
        .text_color(text)
        .child(label);
    if disabled {
        base.on_mouse_down(
            MouseButton::Left,
            cx.listener(|_, _, _, cx| cx.stop_propagation()),
        )
    } else {
        base.hover(move |style| style.bg(hover_bg)).on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                on_click(this, cx);
            }),
        )
    }
}

/// 会话退出事件；不依赖终端是否可见。
pub struct TerminalExited;

/// 右键菜单请求：宿主（工作区）据此在窗口坐标处渲染上下文菜单。
#[derive(Clone, Debug)]
pub struct TerminalMenuRequested {
    /// 右键发生时的窗口坐标，作为菜单锚点。
    pub position: Point<Pixels>,
    /// 右键处的 URL（若命中），供「在浏览器打开」使用。
    pub url: Option<String>,
}

/// 滚动位置变化回调：调用方按需读取 [`TerminalView::scroll_summary`]，
/// 并用传入的上下文通知宿主刷新（如工作区的滚动条指示器）。
pub type ScrollCallback = Box<dyn Fn(ScrollSummary, &mut Context<TerminalView>)>;

/// 滚动状态摘要，用于外部绘制滚动条指示器。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollSummary {
    /// 显示区相对底部向上偏移的行数（0 = 位于底部）。
    pub display_offset: usize,
    /// 屏幕可见行数。
    pub screen_lines: usize,
    /// 屏幕行数 + 回滚历史行数。
    pub total_lines: usize,
}

impl ScrollSummary {
    /// 是否有可滚动的历史（总行数超出屏幕行数）。
    pub fn scrollable(&self) -> bool {
        self.total_lines > self.screen_lines
    }

    /// 滑块长度占比与顶端位置占比（0.0–1.0，占满可用轨道）。
    /// 无历史时返回 None。
    pub fn thumb(&self) -> Option<(f32, f32)> {
        if !self.scrollable() {
            return None;
        }
        let scrollable = (self.total_lines - self.screen_lines) as f32;
        let thumb = (self.screen_lines as f32 / self.total_lines as f32).clamp(0.08, 1.0);
        // display_offset=0 表示在底部，历史顶部对应最大 offset。
        let traveled = 1.0 - (self.display_offset as f32 / scrollable).clamp(0.0, 1.0);
        let top = traveled * (1.0 - thumb);
        Some((thumb, top))
    }
}

impl EventEmitter<TerminalExited> for TerminalView {}

impl EventEmitter<TerminalMenuRequested> for TerminalView {}

impl TerminalView {
    /// Create a new terminal bound to a [`TerminalSession`].
    ///
    /// 字节流在构造时从会话一次性取出（`take_streams`），读泵与写端全部
    /// 由视图接管；resize 默认回调转发给会话（本地 = PTY resize，
    /// SSH = 窗口变更转义序列），可用 [`with_resize_callback`] 覆盖。
    ///
    /// # Arguments
    ///
    /// * `session` - 会话契约（本地 PTY / SSH 远程共用）
    /// * `config` - Terminal configuration (dimensions, font, etc.)
    /// * `cx` - GPUI context for this view
    ///
    /// # Returns
    ///
    /// A new `TerminalView` instance ready to be rendered.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// // In a GPUI window context:
    /// let terminal = cx.new(|cx| {
    ///     TerminalView::new(session, TerminalConfig::default(), cx)
    /// });
    /// ```
    pub fn new(
        session: Arc<dyn TerminalSession>,
        config: TerminalConfig,
        cx: &mut Context<Self>,
    ) -> Self {
        // 取出会话字节流：只允许一次，双读者会分裂字节流
        let streams = session.take_streams().expect("会话字节流已被取走");
        let stdin_writer: Box<dyn Write + Send> = streams.writer;
        let stdout_reader = streams.reader;
        // 后端类别构造时定格（cwd 继承的本地/远端判别依据）
        let backend = session.backend();

        // Create event channel for terminal events
        let (event_tx, event_rx) = mpsc::channel();

        // Clone event_tx for the reader task to send Exit event when PTY closes
        let exit_event_tx = event_tx.clone();

        // Create event proxy for alacritty
        let event_proxy = GpuiEventProxy::new(event_tx.clone());

        // Create terminal state
        let mut state = TerminalState::new(
            config.cols,
            config.rows,
            config.scrollback,
            config.kitty_keyboard,
            event_proxy,
        );
        // 注入桌面通知通道：OSC 9/777 经 TerminalState 直发 DesktopNotice
        state.set_notice_tx(event_tx);

        // Create renderer with font settings and color palette
        let mut renderer = TerminalRenderer::new(
            config.font_family.clone(),
            config.font_size,
            config.line_height_multiplier,
            config.colors.clone(),
            config.ligatures,
            config.font_fallbacks.clone(),
            config.cursor_style,
        );
        // 首帧即按配置的不透明度绘制（update_config 同口径钳制，见其注释）
        renderer.background_opacity = config.background_opacity.clamp(0.15, 1.0);

        // Create focus handle
        let focus_handle = cx.focus_handle();

        // Wrap stdin writer in Arc<Mutex> for thread-safe access
        let stdin_writer = Arc::new(parking_lot::Mutex::new(stdin_writer));

        // Create async channel for bytes (push-based notification)
        // Using flume instead of smol::channel because flume is executor-agnostic
        // and properly wakes GPUI's async executor when data arrives
        let (bytes_tx, bytes_rx) = flume::unbounded::<Vec<u8>>();

        // 用户键入回显的在途计数（见字段注释）：读线程与消费端各自增减，
        // AtomicUsize 只是跨线程桥梁（send 与消费块数守恒，Relaxed 序足够）。
        let pending_echo_batches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pending_for_reader = Arc::clone(&pending_echo_batches);

        // Spawn background thread to read from stdout
        // This thread sends bytes through the async channel
        thread::spawn(move || {
            Self::read_stdout_blocking(stdout_reader, bytes_tx, pending_for_reader);
        });

        // Spawn async task that awaits on the channel and notifies the view
        // Push-based: 读线程每读到一块（≤4KiB）即 send（现状语义，零改动——
        // 不在读线程做累积：4096 阈值后的静默等待会阻塞内层 read 造成冻结，
        // poll(fd,0) 探测跨平台不可移植且泛型 R: Read 无 fd）。
        // 合批在消费端：本任务收到首块后把 channel 里已就绪的字节一次排干
        //（至多 PTY_BATCH_LIMIT）才执行单次 process_bytes + notify + refresh
        // ——executor 唤醒频次不变（读线程每 4KB 一次 send，单次唤醒仅
        // try_recv 循环、代价极小），term 锁 + VTE 解析 + 窗口派发从
        // 「每 4KB 一次」降为「每批一次」，输出洪峰下约一个数量级。flume
        // 单消费者顺序 drain 保证字节序；无界 channel 保留（drain 即时
        // 消费，队列不积压）。
        let pending_for_task = Arc::clone(&pending_echo_batches);
        let reader_task = cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            loop {
                // 等待字节；用 GPUI 定时器与 flume 唤醒竞争——GPUI Linux 后台任务的
                // 唤醒在部分场景下会丢失(实测 reader_task 曾永久饿死, 网格停在空首帧)，
                // 定时器走独立的 dispatch_after 通道，保证数据最多延迟 100ms 必被处理。
                let wakeup = futures::future::select(
                    bytes_rx.recv_async(),
                    cx.background_executor().timer(Duration::from_millis(100)),
                )
                .await;
                match wakeup {
                    futures::future::Either::Left((result, _timer)) => match result {
                        Ok(first_block) => {
                            // 消费端 drain：继续 try_recv 至 channel 排干或达单批上限。
                            // Disconnected 只在缓冲排干后才出现，EOF 尾批不会被丢。
                            // 顺手数出本批覆盖的块数：摄取成功后按它递减在途计数，
                            // 与读线程的逐块 +1 守恒。
                            let mut batch = first_block;
                            let mut blocks = 1usize;
                            while batch.len() < PTY_BATCH_LIMIT {
                                match bytes_rx.try_recv() {
                                    Ok(more) => {
                                        batch.extend_from_slice(&more);
                                        blocks += 1;
                                    }
                                    Err(_) => break,
                                }
                            }
                            // Process bytes and notify the view.
                            // 优先走窗口上下文: 后台任务的 cx.notify() 只标记实体 dirty,
                            // 不保证平台请求新帧(X11 由 60Hz 定时器检查 is_dirty, Wayland 靠
                            // 合成器帧回调); 必须在窗口上下文里显式 window.refresh() 才能让
                            // 终端输出及时上屏 —— 否则出现「打开后只有左上角光标, 提示符
                            // 停留在网格里不上屏」的现象。
                            //
                            // 可见性统一门控（两条分支之前，判据 paint_idle = 复用 blink
                            // 停摆的 last_paint——render 每帧刷新，视图一旦不被渲染
                            // （后台页签 / zoom 合成单叶树后未挂载的非焦点窗格 / 最小化）
                            // 即过期）：隐藏窗格只 ingest 推进数据版本，跳过全部
                            // notify/refresh——vendored gpui 的 notify 经 app.rs Effect
                            // 路径失效所在窗口，refresh 更会按 ~30fps 逼前台整窗全量
                            // 重绘（见 paint_idle 处注记）。解析照做（认可的主线程残留
                            // 代价）。回前台由既有两条兜底保证活性：切页签/切焦/退 zoom
                            // 帧本视图回到元素树、render 直接重画当前网格；sync_task 每
                            // 200ms 版本对账补 notify。无需 workspace 在切页签/zoom 处
                            // 逐点置可见性标志。Exit 生命周期事件在下方 Err 分支，不经
                            // 本门控（隐藏终端也必须能被父视图回收）。
                            let probe = this.update(cx, |view, _| {
                                (
                                    view.window_handle,
                                    paint_idle(view.last_paint, now_millis()),
                                )
                            });
                            let (window_handle, hidden) = match probe {
                                Ok(pair) => pair,
                                // 视图已释放：与下方 result.is_err() 同口径退出
                                Err(_) => break,
                            };
                            let result = if hidden {
                                // 隐藏：只 ingest（数据 epoch 差值留给 sync_task 对账）。
                                // 外层 Ok 对齐可见分支 update_window 的
                                // Result<Result<_, _>, _> 形状；内层 Err 仅在视图已
                                // 释放时出现，下一轮 probe 的 this.update 同样失败
                                // 即 break。
                                Ok(this.update(cx, |view, _cx| view.ingest_output(&batch)))
                            } else {
                                match window_handle {
                                    Some(handle) => {
                                        cx.update_window(handle, |_root, window, app| {
                                            this.update(app, |view, cx| {
                                                // ingest 无条件：VTE 解析 + 网格写入本身便宜（见
                                                // PTY_BATCH_LIMIT 注记），旁路 UI 的输出观察回调
                                                // （工作流 tap → 通道 → workspace 级
                                                // pump_flow_events，不经泵通知）也挂在 ingest 里，
                                                // 门控只裁「通知/重绘」，不裁数据摄取。
                                                view.ingest_output(&batch);
                                                cx.notify();
                                                // 洪峰节流（见 PTY_REFRESH_MIN_INTERVAL 注记）：
                                                // consume 全速 drain，refresh 钳到一帧间隔。
                                                let now = std::time::Instant::now();
                                                let due = view.last_refresh_at.is_none_or(|at| {
                                                    now.duration_since(at)
                                                        >= PTY_REFRESH_MIN_INTERVAL
                                                });
                                                if due {
                                                    view.last_refresh_at = Some(now);
                                                    window.refresh();
                                                }
                                            })
                                        })
                                    }
                                    None => Ok(this.update(
                                        cx,
                                        |view: &mut Self, cx: &mut Context<Self>| {
                                            view.ingest_output(&batch);
                                            cx.notify();
                                        },
                                    )),
                                }
                            };
                            if result.is_err() {
                                // View was dropped, exit
                                break;
                            }
                            // 本批已上屏：在途块数按实际取走的块数递减。放在成功
                            // 判定之后（视图已亡时不再减，计数随任务一同消亡）。
                            pending_for_task
                                .fetch_sub(blocks, std::sync::atomic::Ordering::Relaxed);
                        }
                        Err(_) => {
                            // Channel closed - PTY has finished, send Exit event
                            let _ = exit_event_tx.send(TerminalEvent::Exit);
                            // 生命周期事件必须在绘制之外派发，隐藏终端也能被父视图回收。
                            let _ = this.update(cx, |_view, cx: &mut Context<Self>| {
                                cx.emit(TerminalExited);
                                cx.notify();
                            });
                            break;
                        }
                    },
                    futures::future::Either::Right(_) => {
                        // 保活定时器到期：无数据则继续等待。
                    }
                }
            }
        });

        // 光标闪烁：每 CURSOR_BLINK_INTERVAL 翻转相位；关闭闪烁时不产生
        // 多余重绘。键入稳显窗口：最后一次键入不足一个间隔时跳过翻转——
        // 连续打字/移动光标期间恒亮，停手后从下个 tick 起恢复相位交替
        // （见 blink_steady_window）。停摆门控：视图长时间未被渲染（隐藏
        // 标签/最小化）时冻结相位——翻转与 notify 一并跳过（隐藏期本就
        // 不可见，省无效重绘）。恢复渲染会刷新 last_paint，下一 tick 自然
        // 续闪；自持链条 tick→notify→render→last_paint 更新保证活跃期永不
        // 误停。
        let blink_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CURSOR_BLINK_INTERVAL).await;
                let changed = this
                    .update(cx, |view, cx| {
                        let enabled = view.config.cursor_blink;
                        if blink_frozen(enabled, view.last_paint, now_millis()) {
                            return false;
                        }
                        if blink_steady_window(view.last_input_at, std::time::Instant::now()) {
                            return false;
                        }
                        let next = if enabled {
                            !view.blink_on.load(std::sync::atomic::Ordering::Relaxed)
                        } else {
                            true
                        };
                        let changed = view
                            .blink_on
                            .swap(next, std::sync::atomic::Ordering::Relaxed)
                            != next;
                        if changed {
                            cx.notify();
                        }
                        changed
                    })
                    .unwrap_or(false);
                let _ = changed;
            }
        });

        // 数据保活：每 200ms 对账数据版本与已渲染版本，不一致则强制刷新。
        // 兜底 GPUI Linux 后台任务唤醒丢失的场景（实测会导致启动提示符不上屏）。
        let sync_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                if this
                    .update(cx, |view, cx| {
                        let data = view.state.data_epoch();
                        let stale = data != view.rendered_epoch;
                        if stale {
                            view.rendered_epoch = data;
                            cx.notify();
                        }
                        stale
                    })
                    .unwrap_or(false)
                {
                    // 实体已释放
                    break;
                }
            }
        });

        Self {
            state,
            backend,
            renderer,
            font_trace_changed: false,
            focus_handle,
            stdin_writer,
            stdin_pump: parking_lot::Mutex::new(None),
            event_rx,
            config,
            _reader_task: reader_task,
            _blink_task: blink_task,
            _sync_task: sync_task,
            scroll_residual: 0.0,
            snapshot_cache: Arc::new(parking_lot::Mutex::new(None)),
            rendered_epoch: 0,
            last_refresh_at: None,
            last_paint: 0,
            ui: fallback_ui_palette(),
            last_url_probe: None,
            blink_on: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            last_input_at: None,
            // 默认 resize 回调转发给会话；with_resize_callback 可整体覆盖
            resize_callback: {
                let session_for_resize = Arc::clone(&session);
                Some(Arc::new(Box::new(
                    move |cols: usize, rows: usize, pixel_width: u16, pixel_height: u16| {
                        if let Err(error) = session_for_resize.resize(
                            cols as u16,
                            rows as u16,
                            pixel_width,
                            pixel_height,
                        ) {
                            eprintln!("会话 resize 失败: {error}");
                        }
                    },
                )))
            },
            session_size: Arc::new(parking_lot::Mutex::new(None)),
            key_handler: None,
            input_callback: None,
            cmdline: CmdlineTracker::default(),
            command_callback: None,
            output_callback: None,
            pending_echo_batches,
            bell_callback: None,
            last_content_origin: None,
            url_hover: None,
            title_callback: None,
            clipboard_store_callback: None,
            copy_notice_callback: None,
            paste_request_callback: None,
            exit_callback: None,
            scroll_callback: None,
            last_scroll: None,
            last_failed: false,
            scroll_report_scheduled: false,
            mouse_down_reported: None,
            local_selection_origin: None,
            last_motion_report: None,
            marked_text: String::new(),
            search: None,
            search_last_query: String::new(),
            search_generation: 0,
            search_inflight: false,
            search_prev_after_write: None,
            transfer_gate: Arc::new(parking_lot::Mutex::new(None)),
            window_handle: None,
        }
    }

    /// Set a callback to be invoked when the terminal is resized.
    ///
    /// This callback should resize the underlying PTY to match the new dimensions.
    /// The callback receives (cols, rows, pixel_width, pixel_height) as arguments.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that will be called with (cols, rows, pixel_width, pixel_height) on resize
    pub fn with_resize_callback(
        mut self,
        callback: impl Fn(usize, usize, u16, u16) + Send + Sync + 'static,
    ) -> Self {
        self.resize_callback = Some(Arc::new(Box::new(callback)));
        self
    }

    /// Set a callback to intercept key events before terminal processing.
    ///
    /// The callback receives the key event and should return `true` to consume
    /// the event (prevent the terminal from processing it), or `false` to allow
    /// normal terminal processing.
    ///
    /// # Arguments
    ///
    /// * `handler` - A function that receives key events and returns whether to consume them
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_key_handler(|event| {
    ///     // Handle Ctrl++ to increase font size
    ///     if event.keystroke.modifiers.control && event.keystroke.key == "+" {
    ///         // Handle the event
    ///         return true; // Consume the event
    ///     }
    ///     false // Let terminal handle it
    /// })
    /// ```
    pub fn with_key_handler(
        mut self,
        handler: impl Fn(&KeyDownEvent) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.key_handler = Some(Arc::new(Box::new(handler)));
        self
    }

    /// 观察实际写入成功的控制键、普通文本与 IME 提交，用于广播输入。
    /// 回调在释放写端锁后执行；预编辑、搜索及 write_input 广播目标不触发。
    pub fn with_input_callback(mut self, callback: impl Fn(&[u8]) + Send + Sync + 'static) -> Self {
        self.input_callback = Some(Box::new(callback));
        self
    }

    /// 观察用户回车提交的命令行（历史面板数据源，见 [`crate::cmdline`]）。
    ///
    /// 命令文本取自回车那一刻屏幕上「提示符末列起、到光标列与光标行回显末尾
    /// 较大者」之间的回显（光标中位回车与 zsh-autosuggestions 的建议尾巴都已
    /// 回显且实际会执行；代价是右侧提示符会一并计入）：控制键、
    /// 普通文本与输入法提交只要写入成功都参与采集；[`Self::write_input`] 与
    /// 不带换行的 [`Self::send_text`] 属程序下发，不采集。未设置本回调时采集
    /// 引擎不运行，广播等既有行为逐字节不变。
    ///
    /// 回调在 TerminalView 实体 lease 内执行：调用方只能向通道发送或写
    /// Send + Sync 状态，不得 read / update 任何实体（同步重入本实体会
    /// double lease panic）。
    pub fn with_command_callback(
        mut self,
        callback: impl Fn(CapturedCommand) + Send + Sync + 'static,
    ) -> Self {
        self.command_callback = Some(Box::new(callback));
        self
    }

    /// 观察会话输出：读线程合批后的每一批原始字节在喂入网格之后同步下发。
    ///
    /// 与 [`Self::with_command_callback`] 同一约束：回调在实体 lease 内执行，
    /// 只能向通道发送或写 Send + Sync 状态，不得 read / update 任何实体。
    pub fn with_output_callback(
        mut self,
        callback: impl Fn(&[u8]) + Send + Sync + 'static,
    ) -> Self {
        self.output_callback = Some(Box::new(callback));
        self
    }

    /// Set a callback to be invoked when the terminal bell is triggered.
    ///
    /// The callback receives a mutable reference to the window and context,
    /// allowing you to play a sound or show a visual indicator.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that will be called when the bell is triggered
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_bell_callback(|window, cx| {
    ///     // Play a sound or flash the screen
    /// })
    /// ```
    pub fn with_bell_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>) + 'static,
    ) -> Self {
        self.bell_callback = Some(Box::new(callback));
        self
    }

    /// Set a callback to be invoked when the terminal title changes.
    ///
    /// The callback receives a mutable reference to the window and context,
    /// along with the new title string.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that will be called with the new title
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_title_callback(|window, cx, title| {
    ///     // Update window title or tab title
    /// })
    /// ```
    pub fn with_title_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>, &str) + 'static,
    ) -> Self {
        self.title_callback = Some(Box::new(callback));
        self
    }

    /// Set a callback to be invoked when the terminal wants to store data to the clipboard.
    ///
    /// The callback receives a mutable reference to the window and context,
    /// along with the text to store. This is typically triggered by OSC 52 escape sequences.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that will be called with the text to store
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_clipboard_store_callback(|window, cx, text| {
    ///     // Store text to system clipboard
    /// })
    /// ```
    pub fn with_clipboard_store_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>, &str) + 'static,
    ) -> Self {
        self.clipboard_store_callback = Some(Box::new(callback));
        self
    }

    /// Set a callback to be invoked when a selection copy succeeds.
    ///
    /// 回调在选中即复制路径写完剪贴板后触发，携带写入的字符数，
    /// 供宿主显示「已复制 N 字符」提示。
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_copy_notice_callback(|window, cx, chars| {
    ///     // 弹 toast 提示
    /// })
    /// ```
    pub fn with_copy_notice_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>, usize) + 'static,
    ) -> Self {
        self.copy_notice_callback = Some(Box::new(callback));
        self
    }

    /// Set a callback to be invoked when the user presses a paste shortcut
    /// (Ctrl+Shift+V / Shift+Insert) inside the terminal view.
    ///
    /// 回调触发后按键不再透传 PTY；搜索打开期间快捷键被搜索拦截，不触发本回调。
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_paste_request_callback(|window, cx| {
    ///     // 读剪贴板 → 多行确认 → 写 PTY
    /// })
    /// ```
    pub fn with_paste_request_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>) + 'static,
    ) -> Self {
        self.paste_request_callback = Some(Box::new(callback));
        self
    }

    /// Set a callback to be invoked when the terminal process exits.
    ///
    /// The callback receives a mutable reference to the window and context,
    /// allowing you to close the terminal view or show an exit message.
    ///
    /// # Arguments
    ///
    /// * `callback` - A function that will be called when the process exits
    ///
    /// # Example
    ///
    /// ```ignore
    /// terminal.with_exit_callback(|window, cx| {
    ///     // Close the terminal tab or show exit message
    /// })
    /// ```
    pub fn with_exit_callback(
        mut self,
        callback: impl Fn(&mut Window, &mut Context<TerminalView>) + 'static,
    ) -> Self {
        self.exit_callback = Some(Box::new(callback));
        self
    }

    /// Background thread that reads from stdout.
    ///
    /// This function runs in a background thread, continuously reading bytes
    /// from the stdout reader and sending them through the async channel.
    /// The async channel allows the main async task to be woken up immediately
    /// when data arrives (push-based).
    fn read_stdout_blocking<R: Read + Send + 'static>(
        mut stdout_reader: R,
        bytes_tx: flume::Sender<Vec<u8>>,
        pending_echo_batches: Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let mut buffer = [0u8; 4096];

        loop {
            match stdout_reader.read(&mut buffer) {
                Ok(0) => {
                    // EOF - channel will be dropped, signaling completion
                    break;
                }
                Ok(n) => {
                    // Send bytes to the async task
                    let bytes = buffer[..n].to_vec();
                    if bytes_tx.send(bytes).is_err() {
                        break; // Channel closed
                    }
                    // 已 send 未消费的回显块 +1；消费端摄取一批后按该批覆盖的
                    // 块数递减（见 reader_task 的 drain），send 与消费块数守恒。
                    pending_echo_batches.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Err(_) => {
                    // Read error
                    break;
                }
            }
        }
    }

    /// Handle keyboard input events.
    ///
    /// Converts GPUI keystrokes to terminal escape sequences and writes them
    /// to the stdin writer. If a key handler is set and returns true, the event
    /// is consumed and not sent to the terminal.
    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Check if key handler wants to consume this event
        if let Some(ref handler) = self.key_handler
            && handler(event)
        {
            return; // Event consumed by handler
        }

        let keystroke = &event.keystroke;

        // 提示符跳转（OSC 133 标记）：Alt+Shift+Up/Down（iTerm2 同款）。
        // 避让既有占用：窗格导航 Ctrl+方向（workspace）、搜索栏 Alt+C/R/W；
        // 无论命中与否都消费按键——未命中标记时也不把组合键透传 PTY，
        // 防止多余的 ESC 序列泄进 shell。
        if keystroke.modifiers.alt
            && keystroke.modifiers.shift
            && !keystroke.modifiers.control
            && !keystroke.modifiers.platform
            && !keystroke.modifiers.function
        {
            match keystroke.key.as_str() {
                "up" => {
                    self.jump_prompt_previous(cx);
                    return;
                }
                "down" => {
                    self.jump_prompt_next(cx);
                    return;
                }
                _ => {}
            }
        }

        // 搜索打开时拦截所有按键，一律不透传 PTY
        if self.search.is_some() {
            match keystroke.key.as_str() {
                "escape" => self.close_search(cx),
                "enter" | "return" => {
                    // Enter 双分支（语义钉死）：
                    // - 有挂起防抖（150ms 窗口内「刚改完查询就按 Enter」）：
                    //   消费挂起并按新查询发起后台扫描（落首命中延迟到
                    //   写回，见 run_pending_search 的单飞/世代注记）——
                    //   消除「在滞后结果上跳 → 防抖刷新又被重置回首命中」
                    //   的双重定位；
                    // - 无挂起防抖：与历史行为逐字一致——在既有 matches
                    //   上循环跳转，不触发搜索。
                    if self
                        .search
                        .as_ref()
                        .is_some_and(|search| search.search_pending)
                    {
                        // 防抖窗口内先消费挂起并发起扫描（后台化后「落首命中」
                        // 延迟到写回）；Shift+Enter 记补跳诉求——写回落首命中
                        // 后循环往上（wrap 到末条），终态与同步版「先出结果
                        // 再上移」一致。
                        let was_inflight = self.search_inflight;
                        self.run_pending_search(cx);
                        if keystroke.modifiers.shift {
                            if was_inflight {
                                // 在飞：新结果落地前先在既有（滞后）matches
                                // 上跳（瞬态取舍，写回后落首命中）
                                self.search_select_prev(cx);
                            } else {
                                self.search_prev_after_write = Some(self.search_generation);
                            }
                        }
                    } else if keystroke.modifiers.shift {
                        self.search_select_prev(cx);
                    } else {
                        self.search_select_next(cx);
                    }
                }
                "backspace" => self.search_backspace(cx),
                // ↑/↓ 始终在既有（可能滞后的）matches 上跳，随后防抖刷新
                // 重置回首命中——150ms 窗口的瞬态取舍，与 Enter 的 flush
                // 语义（先出结果）不同，刻意不为方向键做同步搜索。
                "up" => self.search_select_prev(cx),
                "down" => self.search_select_next(cx),
                "c" if keystroke.modifiers.alt => {
                    // Alt+C 切换大小写敏感（与 Aa 钮共用路径）
                    self.toggle_search_case(cx);
                }
                "r" if keystroke.modifiers.alt => {
                    // Alt+R 切换正则；开关切换即时刷新（唯一绕过防抖的路径）
                    self.toggle_search_regex(cx);
                }
                // Alt+W 切全字；正则开启时臂卫失败落入 _ 分支吞掉（无效），
                // 与 W 钮置灰所见即所得
                "w" if keystroke.modifiers.alt
                    && !self.search.as_ref().is_some_and(|search| search.regex) =>
                {
                    if let Some(search) = &mut self.search {
                        search.whole_word = !search.whole_word;
                    }
                    self.refresh_search(cx);
                }
                _ => {
                    // 可打印字符走 InputHandler 提交路径追加查询；
                    // 其余组合键（Ctrl+C 等）在搜索态直接吞掉。
                }
            }
            return;
        }

        // 粘贴快捷键（Ctrl+Shift+V / Shift+Insert）：交给宿主回调走
        // 多行确认流程；搜索态在上面分支已被吞（口径同上），不在此触发。
        if paste_shortcut_matches(keystroke) {
            if let Some(callback) = &self.paste_request_callback {
                callback(window, cx);
            }
            return;
        }

        // End（无修饰键）：已滚离底部时 = 跳到最新输出（消费不透传，iTerm
        // 同款惯例——滚上去翻历史时按 End 回底部）；在底部时照常透传
        // shell，readline 行内编辑（跳行尾）依赖该键不被劫持。
        if keystroke.key == "end"
            && !keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.shift
            && !keystroke.modifiers.platform
            && !keystroke.modifiers.function
        {
            let offset = self.state.with_term(|term| term.grid().display_offset());
            if offset != 0 {
                self.snap_scroll_to_bottom(cx);
                return;
            }
        }

        // macOS 的 Enter 会带 `key_char='\n'`；终端语义必须发送 CR，不能进入
        // InputHandler 的文本提交路径（LF 在 zsh/交互程序里不等价于回车）。
        // Tab 同理（macOS 也给它 key_char='\t'）：且 Tab 是 key equivalent，
        // GPUI 对 key equivalent 跳过 interpretKeyEvents，两条文本路径都到
        // 不了 InputHandler——不加排除会被整键吞掉，shell 补全（含 SSH
        // 远端）全部失灵。Shift+Tab 的 \x1b[Z 由 keystroke_to_bytes 编码。
        let is_enter = keystroke.key == "enter";
        let is_tab = keystroke.key == "tab";
        let is_plain_text = !is_enter
            && !is_tab
            && !keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && (keystroke.key_char.is_some() || keystroke.key.len() == 1);
        if is_plain_text {
            // Printable text is delivered through GPUI's InputHandler so IME commit
            // text and physical keyboard text share the same path.
            return;
        }

        if let Some(bytes) = keystroke_to_bytes(keystroke, self.state.mode()) {
            self.commit_input(&bytes, cx);
        }
    }

    /// 真实用户输入的统一提交口；先写本端，再在锁外观察，失败不广播。
    ///
    /// 键盘输入语义上表明用户已放弃旧选区：先清掉，避免空白选区高亮继续
    /// 盖在提示符前被误读为光标/布局空隙。传输期也照清；Esc 取消特判在
    /// 清理后执行。
    ///
    /// 传输期特判：Esc（`\x1b`）不进 gate，改写为对应协议的取消序列直接
    /// 下发（trzsz=0x03、ZMODEM=5×CAN）——用户在传输中按 Esc 的意图就是
    /// 中止传输；其余键入照常被 gate 吞掉（不污染协议流）。
    fn commit_input(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        self.clear_selection_for_input(cx);
        self.snap_scroll_to_bottom(cx);
        // 键入即恢复可见相位（同鼠标点击口径，见 on_mouse_down 处注记）：
        // 熄灭窗口里按键若只等 blink tick 翻回，新光标位置最长一个间隔
        // （530ms）不上屏——体感即「按了方向键没反应/丢帧，点两下才见位置」。
        // 相位本就可见时不动、不发 notify，打字期间零额外重绘。
        self.last_input_at = Some(std::time::Instant::now());
        if self.config.cursor_blink && !self.blink_on.load(std::sync::atomic::Ordering::Relaxed) {
            self.blink_on
                .store(true, std::sync::atomic::Ordering::Relaxed);
            cx.notify();
        }
        self.commit_input_bytes(bytes);
    }

    /// 用户键入/粘贴时吸附回滚底部（alacritty/iTerm 同款惯例）：滚上去翻
    /// 历史时一敲键盘就回到最新输出——否则回车执行了命令却看不见回显。
    /// 只清平滑滚动残差 + display_offset，不动网格；备用屏本无回滚，
    /// offset 恒 0 时为 no-op。
    fn snap_scroll_to_bottom(&mut self, cx: &mut Context<Self>) {
        self.scroll_residual = 0.0;
        let offset = self.state.with_term(|term| term.grid().display_offset());
        if offset != 0 {
            self.state.with_term_mut(|term| {
                term.scroll_display(alacritty_terminal::grid::Scroll::Delta(-(offset as i32)))
            });
            cx.notify();
        }
    }

    /// 用户键入前清空旧选区并触发重绘。
    fn clear_selection_for_input(&mut self, cx: &mut Context<Self>) {
        if self.has_selection() {
            self.state.with_term_mut(|term| term.selection = None);
            cx.notify();
        }
    }

    /// 选区清理后的实际提交路径；测试取消序列等内部路径可直连。
    ///
    /// 也是命令行采集的唯一挂点：用户真实输入的控制键与文本/IME 提交都收口
    /// 于此，程序下发（write_input / send_text）不经过。采集严格早于 shell 对
    /// 回车的响应——回显要经读线程回到主线程才改网格，此刻的网格就是「按键
    /// 那一帧的屏幕」，无数据竞争。但「已按键入、回显仍在途」时读到的是旧
    /// 网格：回车时若在途计数非零（见 pending_echo_batches），本条的尾部可能
    /// 还没上屏，采集会截断——宁漏勿错，放弃本条（起点清掉，下一行重新标），
    /// 回车字节照常写入与广播。本地链路计数几乎恒为零，不受影响；SSH 高延迟
    /// 下窗口仍不能全堵（回显还没到读线程时计数为零），残余边界记录在
    /// roadmap 命令历史口径。未设置采集回调时跳过引擎，广播逐字节不变。
    fn commit_input_bytes(&mut self, bytes: &[u8]) {
        if bytes == b"\x1b" && self.transfer_gate.lock().is_some() {
            self.cancel_transfer();
            return;
        }
        let echo_in_flight = self.command_callback.is_some()
            && (bytes == b"\r" || bytes == b"\n")
            && self
                .pending_echo_batches
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0;
        if echo_in_flight {
            self.cmdline.note_external_submit();
        }
        if self.pty_write(bytes) {
            if self.command_callback.is_some() && !echo_in_flight {
                let captured = self.cmdline.note_input(bytes, &TermProbe(&self.state));
                if let Some(captured) = captured
                    && let Some(callback) = &self.command_callback
                {
                    callback(captured);
                }
            }
            if let Some(callback) = &self.input_callback {
                callback(bytes);
            }
        }
    }

    /// stdin 生产写点统一入口：键盘接管 gate 检查 + 写入合一。
    ///
    /// 传输进行中（gate 置位）一律静默吞并返回 false——广播键入、快捷
    /// 命令、OSC 52 剪贴板回写、滚轮上报、应用查询应答（经 write_input）
    /// 都汇经此处，传输期写入会污染协议流导致解码失败。不弹提示防刷屏。
    /// 协议 worker 的应答写端不走本函数（wrap 时捕获的 SharedWriter 直写
    /// 底层 fd），不受 gate 影响。
    ///
    /// 写出分两档（阈值见 STDIN_INLINE_MAX）：
    /// * 缺省同步直写——小块载荷在调用线程 write_all+flush，错误同步可见
    ///   （返回 false 时调用方不广播/不采集）；
    /// * 超限载荷（大段粘贴给慢消费程序：正忙 REPL、vim 重绘、嵌套 ssh）
    ///   按 STDIN_INLINE_MAX 分块入队后台泵线程，主线程只做无界 send。
    ///   泵一旦拉起，后续小块（含键入）也入队排尾，与在途粘贴保持 FIFO
    ///   （否则键入插进粘贴中段 = 输入流错乱）；此档错误异步上报（泵线程
    ///   eprintln），返回 true = 已接受投递。
    ///
    /// 与协议 worker 直写的交错语义（wrap 后同享底层 fd）：两者本就各持
    /// 各的锁并发写，序仅由单次 write 的原子性兜底——泵化不改变这一点；
    /// gate 期间泵在泵出时刻丢数据块（见下），流上只剩 worker 应答与取消
    /// 序列，与改前「gate 吞写 + worker 直写」一致。
    fn pty_write(&self, bytes: &[u8]) -> bool {
        if self.transfer_gate.lock().is_some() {
            return false;
        }
        if bytes.len() > STDIN_INLINE_MAX {
            // 大负载：懒启动泵并分块入队（块界 = 取消/gate 的裁决粒度），
            // 主线程不做任何阻塞 write。
            let pump = self.ensure_stdin_pump();
            for chunk in bytes.chunks(STDIN_INLINE_MAX) {
                if pump.data.send(chunk.to_vec()).is_err() {
                    return false; // 泵线程已亡（视图释放中）：不再投递
                }
            }
            return true;
        }
        if let Some(pump) = &*self.stdin_pump.lock() {
            // 泵已存活：小块也排队尾，锁住与在途粘贴的先后序。
            return pump.data.send(bytes.to_vec()).is_ok();
        }
        Self::blocking_stdin_write(&self.stdin_writer, bytes, "写入终端输入失败")
    }

    /// 锁内 write_all + flush 的同步直写（主线程缺省路径与测试替身共用）；
    /// 失败打日志并返回 false。对慢消费 PTY 可能无限阻塞——只允许
    /// STDIN_INLINE_MAX 内的小块走这里，大负载必须走泵。
    fn blocking_stdin_write(
        writer: &parking_lot::Mutex<Box<dyn Write + Send>>,
        bytes: &[u8],
        error_label: &str,
    ) -> bool {
        let result = {
            let mut writer = writer.lock();
            writer.write_all(bytes).and_then(|_| writer.flush())
        };
        match result {
            Ok(()) => true,
            Err(error) => {
                eprintln!("{error_label}: {error}");
                false
            }
        }
    }

    /// 懒启动 stdin 泵线程：单消费者按 FIFO 写出，主线程只入队。泵阻塞在
    /// write_all 时只堵自己——UI/其他窗格/IME 全部照常（修复「本地窗格
    /// 大段粘贴给慢消费程序冻结整个应用」）。泵每轮先排干取消队列再写
    /// 数据：取消序列必须越过待发粘贴（否则传输中止被粘贴洪流压住，见
    /// cancel_transfer 注记）；gate 在泵出时刻逐块复核——入队后才开启的
    /// 传输不得被粘贴污染。数据队列 Disconnected（视图已亡）即退出。
    fn ensure_stdin_pump(&self) -> StdinPump {
        let mut pump = self.stdin_pump.lock();
        if let Some(pump) = &*pump {
            return pump.clone();
        }
        let (data_tx, data_rx) = flume::unbounded::<Vec<u8>>();
        let (cancel_tx, cancel_rx) = flume::unbounded::<TransferFlavor>();
        let writer = Arc::clone(&self.stdin_writer);
        let gate = Arc::clone(&self.transfer_gate);
        thread::spawn(move || {
            loop {
                // ② 取消优先：每轮先排干控制消息再写数据
                while let Ok(flavor) = cancel_rx.try_recv() {
                    Self::blocking_stdin_write(
                        &writer,
                        transfer_cancel_bytes(flavor),
                        "写入传输取消序列失败",
                    );
                }
                match data_rx.recv_timeout(std::time::Duration::from_millis(250)) {
                    Ok(chunk) => {
                        // ① 泵出时刻复核 gate：入队后才开启的传输，粘贴块丢弃
                        if gate.lock().is_some() {
                            continue;
                        }
                        Self::blocking_stdin_write(&writer, &chunk, "写入终端输入失败");
                    }
                    // 阻塞等待中收到取消：回轮首先排干取消队列
                    Err(flume::RecvTimeoutError::Timeout) => {}
                    // 视图已释放（发送端全 drop）：泵线程退出
                    Err(flume::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        let handle = StdinPump {
            data: data_tx,
            cancel: cancel_tx,
        };
        *pump = Some(handle.clone());
        handle
    }

    /// 键盘接管 gate 开关（宿主工作区在传输 Started/Finished/Failed 事件时
    /// 驱动）：Some(flavor) 开启接管，None 关闭。传输窗口之外不产生任何
    /// 行为变化（gate 关闭时 pty_write 与直写逐字节等价）。
    pub fn set_transfer_active(&self, flavor: Option<TransferFlavor>) {
        *self.transfer_gate.lock() = flavor;
    }

    /// 取消进行中的传输（浮条取消钮与 Esc 共用）：绕过 gate 写取消序列
    /// （trzsz=0x03、ZMODEM=5×CAN）并立即关闭 gate。传输结束事件（Failed）
    /// 仍由协议 worker 发出，浮条/通知由宿主事件泵收口——本方法只负责
    /// 「让远端停下来」。
    ///
    /// 写出路径二选一：泵未启动（常规传输，无粘贴洪流在途）走锁内同步
    /// 直写（既有路径，语义与测试断言不变）；泵已启动则取序列必须走取消
    /// 通道优先投递——若在这里拿 stdin 锁直写，泵正被慢消费 write_all 卡住
    /// 时主线程会跟着冻住（正是本次要修的病），且取消会被待发粘贴压在
    /// 后面。取消序列落到 fd 的时刻仍受 fd 背压约束（泵写完当前块才能
    /// 轮到它），这与改前「取消等 write_all 让锁」一致，不再恶化。
    pub fn cancel_transfer(&self) {
        let Some(flavor) = self.transfer_gate.lock().take() else {
            return;
        };
        if let Some(pump) = &*self.stdin_pump.lock() {
            let _ = pump.cancel.send(flavor);
            return;
        }
        let mut writer = self.stdin_writer.lock();
        if let Err(error) = writer
            .write_all(transfer_cancel_bytes(flavor))
            .and_then(|_| writer.flush())
        {
            eprintln!("写入传输取消序列失败: {error}");
        }
    }

    /// 会话写端克隆（广播输入用）：把字节写入底层 PTY/SSH 通道。
    /// 传输期被 gate 吞（返回且不写），语义收敛见 [`Self::pty_write`]。
    pub fn write_input(&self, bytes: &[u8]) {
        self.pty_write(bytes);
    }

    /// 「不带换行写入用户输入行」的统一入口（粘贴、历史「填入」、OSC 52 剪贴板
    /// 读回写共用）。
    ///
    /// 与 [`Self::write_input`] 的区别：write_input 是广播目标与协议应答的
    /// 入口，不代表用户在本窗格键入，不通知采集引擎；本入口把这次写入当作
    /// 「用户按了一个键」通知引擎——空行上即把起点标在提示符末列，随后追加
    /// 键入再回车能采到完整命令（走 send_text 则只会记下追加部分）。带换行的
    /// 粘贴会立即执行：引擎清状态，v1 不记。传输期被 gate 静默吞——gate 吞掉
    /// 时写入未发生，引擎也不通知（标记一个没有对应回显的起点会错位）。
    ///
    /// 返回是否点亮了熄灭的 blink 相位（键入口径同 [`Self::commit_input`]：
    /// 置稳显窗口起点 + 熄灭相位翻亮）。持 `Context` 的调用方点亮时应补
    /// `cx.notify()` 立即重绘；无 cx 的调用方（历史「填入」/跨窗格粘贴，以
    /// `_` 丢弃 Context）由粘贴自身引发的回显重绘与 blink tick 兜底，不会
    /// 停在熄灭帧。
    pub fn paste_input(&mut self, bytes: &[u8]) -> bool {
        // 粘贴也是用户输入：滚上去翻历史时粘贴（含右键「粘贴」与历史「填入」）
        // 同样吸附回最新输出，否则回显落在看不见的底部。备用屏 offset 恒
        // 0 为 no-op。
        self.scroll_residual = 0.0;
        let offset = self.state.with_term(|term| term.grid().display_offset());
        if offset != 0 {
            self.state.with_term_mut(|term| {
                term.scroll_display(alacritty_terminal::grid::Scroll::Delta(-(offset as i32)))
            });
        }
        // 粘贴也是用户输入，光标稳显口径同 commit_input（见其注记）：熄灭
        // 相位里粘贴若只等 blink tick 翻回，回显重绘画出的新光标位置最长
        // 一个间隔（530ms）不可见。置稳显窗口起点，熄灭相位立即翻亮；相位
        // 本就可见时不动。notify 无法在此发（签名无 cx），由调用方按返回值
        // 补发；gate 吞写时也照常点亮（commit_input 同口径，键入意图先行）。
        self.last_input_at = Some(std::time::Instant::now());
        let relit =
            self.config.cursor_blink && !self.blink_on.load(std::sync::atomic::Ordering::Relaxed);
        if relit {
            self.blink_on
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // 括号粘贴（DECSET 2004）：vim 等进入插入模式时向终端开启该模式并
        // 期待粘贴内容被 \e[200~ … \e[201~ 包裹。不包裹时每个换行都被当作
        // 真实回车，触发 autoindent 与注释续行（shell 文件里每行被补 #）。
        // 内容里夹带的结束标记一并剥离，防止伪造 201~ 提前越出粘贴区。
        let bracketed = self
            .state
            .with_term(|term| term.mode().contains(TermMode::BRACKETED_PASTE));
        let payload = if bracketed {
            let mut wrapped = Vec::with_capacity(bytes.len() + 12);
            wrapped.extend_from_slice(b"\x1b[200~");
            wrapped.extend_from_slice(&strip_paste_end(bytes));
            wrapped.extend_from_slice(b"\x1b[201~");
            wrapped
        } else {
            bytes.to_vec()
        };
        if self.pty_write(&payload) && self.command_callback.is_some() {
            self.cmdline.note_pasted(bytes, &TermProbe(&self.state));
        }
        relit
    }

    /// 输出字节入网格的统一入口（读线程合批后调用）：先喂 VTE 解析器更新
    /// 网格，再把同一批原始字节交给输出观察回调（回调在 term 锁外执行）。
    fn ingest_output(&mut self, bytes: &[u8]) {
        self.state.process_bytes(bytes);
        if let Some(callback) = &self.output_callback {
            callback(bytes);
        }
    }

    /// 把窗口像素坐标换算为终端网格坐标。
    ///
    /// 返回的 `Line` 是 alacritty 网格坐标：可见行数减去 display_offset，
    /// 回滚历史为负行；越界钳制到网格内。
    fn grid_point_at(&self, position: Point<Pixels>) -> Option<AlacPoint> {
        let origin = self.last_content_origin?;
        let (columns, screen_lines, display_offset) = self.state.with_term(|term| {
            let grid = term.grid();
            (
                grid.columns(),
                grid.screen_lines(),
                grid.display_offset() as i32,
            )
        });
        let cell = crate::mouse::pixel_to_cell(
            position,
            origin,
            self.renderer.cell_width,
            self.renderer.cell_height,
        );
        let row = (cell.line.0 as usize).min(screen_lines.saturating_sub(1));
        let column = cell.column.0.min(columns.saturating_sub(1));
        Some(AlacPoint::new(
            Line(row as i32 - display_offset),
            Column(column),
        ))
    }

    /// 鼠标上报统一取点：像素坐标 → 网格点（含 display_offset）→ SGR 视口坐标。
    ///
    /// 网格负行（回滚历史）必须经 alacritty 的 `point_to_viewport` 换算成非负
    /// 视口行再上报（SGR 坐标 1-based，直接对网格点 +1 会产出 `;-1;` 非法序列）；
    /// 换算失败回退 (0,0)。首帧渲染前（无内容原点）返回 `None`，调用方回落
    /// 本地路径，与既有选区行为一致。
    fn mouse_report_point(&self, position: Point<Pixels>) -> Option<AlacPoint> {
        let grid_point = self.grid_point_at(position)?;
        let display_offset = self.state.with_term(|term| term.grid().display_offset());
        Some(
            alacritty_terminal::term::point_to_viewport(display_offset, grid_point)
                .map(|viewport| AlacPoint::new(Line(viewport.line as i32), viewport.column))
                .unwrap_or_else(|| AlacPoint::new(Line(0), Column(0))),
        )
    }

    /// Handle mouse down events.
    ///
    /// 左键负责 URL 打开（Ctrl/⌘+左键）与文本选区（单击字符 / 双击词 / 三击行），
    /// 右键交给 [`Self::on_right_click`]。
    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 每次按下都重置本地选区起点，鼠标上报 / URL 的提前返回不能沿用上次状态。
        self.local_selection_origin = None;
        // Request focus when clicking the terminal
        window.focus(&self.focus_handle);
        // 点击后光标立即回到可见相位，避免刚点完就停在熄灭态；
        // 并计入键入稳显窗口（与键盘输入同口径，见 blink_steady_window）。
        self.last_input_at = Some(std::time::Instant::now());
        self.blink_on
            .store(true, std::sync::atomic::Ordering::Relaxed);
        cx.notify();

        // SGR 鼠标上报接管：应用开启 1000/1002/1003 + 1006 且未按 Shift 时，
        // 左键按下按 SGR 1006 编码 write_input 上报（鼠标坐标属单窗格，不走
        // commit_input 广播），本地 URL 打开与选区让位。Shift 绕过是终端惯例；
        // 1000-only 旧编码应用由 mouse_reporting_active 拦下回退本地。
        let mode = self.state.mode();
        if event.button == MouseButton::Left
            && crate::mouse::mouse_reporting_active(mode, event.modifiers.shift)
            && let Some(point) = self.mouse_report_point(event.position)
        {
            let modifiers =
                crate::mouse::encode_modifiers(false, event.modifiers.alt, event.modifiers.control);
            if let Some(bytes) =
                crate::mouse::mouse_button_report(MouseButton::Left, true, point, modifiers, mode)
            {
                self.write_input(&bytes);
                self.mouse_down_reported = Some(MouseButton::Left);
                // 以按下点初始化移动去重：同格的首个 move 不重发。
                self.last_motion_report = Some((point.column.0, point.line.0 as usize, modifiers));
                return;
            }
            // 编码被拒（模式中途翻转等）：回落本地路径。
        }
        // 网格点不可得（首帧渲染前）：回落本地路径。

        // URL 点击：Ctrl（Linux/Windows 惯例）或 ⌘（macOS 惯例）+左键才用
        // 系统浏览器打开（悬停仅下划线 + 小手光标，不直接跳，避免误触跳转）。
        // 命中 URL 时不建立选区。注意 macOS 的 Ctrl+左键被 AppKit 合成右键
        // 事件（走 [`Self::on_right_click`]），此分支实际接的是 Linux/Windows
        // 的 Ctrl 与 macOS 的 ⌘。
        if (event.modifiers.control || event.modifiers.platform)
            && let Some(url) = self.url_at_pixel(event.position)
        {
            open_url(&url);
            return;
        }

        // 文本选区：单击字符、双击词（semantic）、三击整行。
        // `Term.selection` 存 Selection 构造器本体，渲染/复制时按需换算。
        let Some(point) = self.grid_point_at(event.position) else {
            return;
        };
        let selection_type = match event.click_count {
            0 | 1 => AlacSelectionType::Simple,
            2 => AlacSelectionType::Semantic,
            _ => AlacSelectionType::Lines,
        };
        self.local_selection_origin =
            (selection_type == AlacSelectionType::Simple).then_some(point);
        let selection = AlacSelection::new(selection_type, point, Side::Left);
        self.state
            .with_term_mut(|term| term.selection = Some(selection));
        cx.notify();
    }

    /// Handle mouse up events: 结束拖拽；未成形的单击选区直接清除。
    fn on_mouse_up(&mut self, event: &MouseUpEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.local_selection_origin = None;
        // 上报期间的 release：与已上报的 press 配对发给应用。take() 立即清理
        // 按下标记；期间不存在本地选区，直接返回。门控与 down/move/scroll
        // 三入口同口径——模式中途翻转（按住期间应用单独发 ?1006l 退到
        // 1000-only）时 release 被拦下，绝不以 SGR 字节发给旧编码应用，
        // 静默丢弃、无悬挂标记、不落本地选区。
        if let Some(button) = self.mouse_down_reported.take() {
            self.last_motion_report = None;
            let mode = self.state.mode();
            if crate::mouse::mouse_reporting_active(mode, event.modifiers.shift)
                && let Some(point) = self.mouse_report_point(event.position)
            {
                let modifiers = crate::mouse::encode_modifiers(
                    false,
                    event.modifiers.alt,
                    event.modifiers.control,
                );
                if let Some(bytes) =
                    crate::mouse::mouse_button_report(button, false, point, modifiers, mode)
                {
                    self.write_input(&bytes);
                }
            }
            return;
        }

        let had_selection = self.state.with_term(|term| term.selection.is_some());
        if !had_selection {
            return;
        }
        self.state.with_term_mut(|term| {
            // to_range 对空选区返回 None（单击未拖拽），据此保留或清除。
            let finalized = term
                .selection
                .take()
                .filter(|selection| selection.to_range(term).is_some());
            term.selection = finalized;
        });
        cx.notify();
        // 选中即复制：只挂在有效选区支路（前两条支路已提前 return——上报接管
        // 期间无本地选区、单击清选区路径无有效选区），finalize 后 has_selection
        // 恰好等价于 to_range 非空；copy_selection 自带空文本保护。
        // 复制成功后再通知宿主（「已复制 N 字符」toast 由宿主决定显隐）。
        if self.config.copy_on_select
            && self.has_selection()
            && let Some(chars) = self.copy_selection(cx)
            && let Some(callback) = &self.copy_notice_callback
        {
            callback(window, cx, chars);
        }
    }

    /// Handle mouse move events: 按住左键拖拽时更新选区终点。
    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 门控必须先于本地按键 early-return：1003 悬停（无按键）也要上报，
        // 否则移动上报是死路。
        let mode = self.state.mode();
        if !crate::mouse::mouse_reporting_active(mode, event.modifiers.shift) {
            // URL 悬停探测（本地路径）：无按键悬停时更新下划线与小手光标。
            if event.pressed_button.is_none() {
                self.update_url_hover(event.position, cx);
            }
            if event.pressed_button != Some(MouseButton::Left) {
                return;
            }
            let Some(point) = self.grid_point_at(event.position) else {
                return;
            };
            self.state.with_term_mut(|term| {
                if let Some(selection) = term.selection.as_mut() {
                    // 同格微拖仍保持 Left→Left 空选区，mouse-up 据此清除；
                    // 已拖出原格再回来时选区非空，不拦截真正的单格选择。
                    if self.local_selection_origin == Some(point) && selection.is_empty() {
                        return;
                    }
                    selection.update(point, Side::Right);
                }
            });
            cx.notify();
            return;
        }

        // 上报接管：只编「已上报的左键拖拽(32)」与「无按键悬停(35)」。
        // 右/中键按住时应用从未收到对应 press，编按钮码或 35 都是编造事件，
        // 一律跳过；左键按住但 press 未上报（Shift 起拖后松开 Shift）同理跳过，
        // 保证按钮码与已上报的 press/release 严格配对。
        let pressed = match event.pressed_button {
            None => None,
            Some(MouseButton::Left) if self.mouse_down_reported == Some(MouseButton::Left) => {
                Some(MouseButton::Left)
            }
            Some(_) => return,
        };
        if !crate::mouse::should_report_motion(mode, pressed.is_some()) {
            return;
        }
        let Some(point) = self.mouse_report_point(event.position) else {
            return;
        };
        let modifiers =
            crate::mouse::encode_modifiers(false, event.modifiers.alt, event.modifiers.control);
        // 同格去重：同一 cell 且修饰位未变的连续移动不重发。
        let dedupe_key = (point.column.0, point.line.0 as usize, modifiers);
        if self.last_motion_report == Some(dedupe_key) {
            return;
        }
        if let Some(bytes) = crate::mouse::mouse_motion_report(pressed, point, modifiers, mode) {
            self.write_input(&bytes);
            self.last_motion_report = Some(dedupe_key);
        }
    }

    /// 当前格的 URL 解析统一口径：OSC 8 显式超链接优先（应用声明语义，
    /// 展示文本可以不是 URL 形态），回落 URL 文本自动检测。Ctrl/⌘+点击 /
    /// 悬停 / 右键三条入口共用，保证跳转、下划线与右键菜单同一目标。
    ///
    /// 有意不做：超链接段非悬停时常显下划线——需要 layout_row 按超链接
    /// 分 run 渲染（run 碎片化，代价大于收益），悬停态下划线已覆盖发现路径。
    fn resolve_url_at(&self, row: usize, col: usize) -> Option<String> {
        self.state
            .hyperlink_span_at(row, col)
            .or_else(|| self.state.extract_url_at(row, col))
    }

    /// 点击像素落点的 URL 解析：内容原点换格后走 [`Self::resolve_url_at`]。
    /// 左键（Ctrl/⌘+点击打开）与右键（菜单「打开链接」项）共用同一口径。
    fn url_at_pixel(&self, position: Point<Pixels>) -> Option<String> {
        let origin = self.last_content_origin?;
        let cell = crate::mouse::pixel_to_cell(
            position,
            origin,
            self.renderer.cell_width,
            self.renderer.cell_height,
        );
        let row = cell.line.0.max(0) as usize;
        self.resolve_url_at(row, cell.column.0)
    }

    /// 同 [`Self::resolve_url_at`] 但附带段列范围（悬停下划线绘制用）。
    fn resolve_url_span_at(&self, row: usize, col: usize) -> Option<(String, usize, usize)> {
        self.state
            .hyperlink_span_extent_at(row, col)
            .or_else(|| self.state.extract_url_span_at(row, col))
    }

    /// 更新 URL 悬停状态：命中时记录范围并切小手光标 + 重绘下划线；离开清空。
    ///
    /// 先判等后扫描：组「(行, 列, display_offset)」探测键，与上轮全等则
    /// 直接返回——resolve_url_span_at 要持 term 锁逐列扫行，悬停热路径
    /// 高频触发，前置短路省掉重复扫描。滚动改变 display_offset → 键变化
    /// → 天然失效重探，正确性与逐次解析同现状。
    fn update_url_hover(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let probe = self.last_content_origin.map(|origin| {
            let cell = crate::mouse::pixel_to_cell(
                position,
                origin,
                self.renderer.cell_width,
                self.renderer.cell_height,
            );
            let row = cell.line.0.max(0) as usize;
            let display_offset = self.state.with_term(|term| term.grid().display_offset());
            (row, cell.column.0, display_offset)
        });
        // 同格且未滚动：上轮解析结果仍然有效，零锁开销直接返回
        if probe.is_some() && self.last_url_probe == probe {
            return;
        }
        self.last_url_probe = probe;
        let span = probe.and_then(|(row, col, _)| {
            // OSC 8 显式超链接优先，回落 URL 文本自动检测（悬停下划线
            // 覆盖层与小手光标管道原样复用）
            self.resolve_url_span_at(row, col)
                .map(|(url, start, end)| (url, row, start, end))
        });
        // 比较位置元组（String 不参与比较）；跨格/滚动后重探才可能重绘
        let changed = match (&span, &self.url_hover) {
            (None, None) => false,
            (Some(a), Some(b)) => a.1 != b.1 || a.2 != b.2 || a.3 != b.3,
            _ => true,
        };
        if changed {
            self.url_hover = span;
            cx.notify();
        }
    }

    /// 右键：向宿主发菜单请求（锚点 + 命中的 URL），菜单由工作区渲染。
    fn on_right_click(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        window.focus(&self.focus_handle);
        let url = self.url_at_pixel(event.position);
        // macOS 把 Ctrl+左键合成右键事件路由到这里（AppKit 惯例：NSView 收到
        // rightMouseDown:，gpui 按 buttonNumber 报 MouseButton::Right）。终端
        // 惯例的 Ctrl+点击打开链接必须在此拦截：按住 Ctrl 视作「打开 URL」
        // 意图，命中直开不弹菜单；未命中（物理右键 / 空白处）回落右键菜单。
        if event.modifiers.control
            && let Some(url) = &url
        {
            open_url(url);
            return;
        }
        cx.emit(TerminalMenuRequested {
            position: event.position,
            url,
        });
    }

    /// Handle scroll events.
    ///
    /// Currently a placeholder for future scrollback support.
    fn on_scroll(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Ctrl+滚轮：字号缩放（终端标配）——不进滚动逻辑
        if event.modifiers.control {
            let delta: f32 = match event.delta {
                ScrollDelta::Lines(point) => point.y,
                ScrollDelta::Pixels(point) => {
                    let py: f32 = point.y.into();
                    py * 0.01
                }
            };
            if delta.abs() < 0.1 {
                return;
            }
            let step = if delta > 0.0 { 1.0 } else { -1.0 };
            let current: f32 = self.config.font_size.into();
            let new_size = (current + step).clamp(8.0, 40.0);
            if (new_size - current).abs() > f32::EPSILON {
                self.config.font_size = gpui::px(new_size);
                self.renderer.font_size = self.config.font_size;
                self.renderer.invalidate_measurement();
                cx.notify();
            }
            return;
        }

        let cell_height: f32 = self.renderer.cell_height.into();
        let delta_y: f32 = match event.delta {
            ScrollDelta::Lines(point) => point.y,
            ScrollDelta::Pixels(point) => {
                if cell_height <= 0.0 {
                    return;
                }
                point.y / gpui::px(cell_height)
            }
        };
        // 当前桌面使用自然滚动：保持滚轮方向与内容移动方向一致。
        // 平滑滚动：小数行残差累积到累计器，够一整行才滚动——触控板/高分辨率
        // 滚轮的微小位移也能连续生效，不丢行也不跳行。
        let lines = if self.config.smooth_scrolling {
            let total = self.scroll_residual + delta_y;
            let whole = total.trunc();
            self.scroll_residual = total - whole;
            whole as i32
        } else {
            self.scroll_residual = 0.0;
            delta_y.round() as i32
        };
        if lines == 0 {
            cx.notify();
            return;
        }

        let mode = self.state.mode();

        // SGR 鼠标模式（1000/1002/1003 + 1006，无 Shift）：滚轮按真实格点
        // 上报（替代旧恒 1;1），平滑滚动残差作废——滚轮已让位给应用。
        if crate::mouse::mouse_reporting_active(mode, event.modifiers.shift)
            && let Some(point) = self.mouse_report_point(event.position)
        {
            let modifiers =
                crate::mouse::encode_modifiers(false, event.modifiers.alt, event.modifiers.control);
            if let Some(bytes) = crate::mouse::scroll_report(lines, point, modifiers, mode) {
                self.scroll_residual = 0.0;
                self.write_input(&bytes);
                cx.notify();
                return;
            }
            // 网格点不可得（首帧渲染前）：回落下方老路（1;1 点位），行为不回归。
        }

        // 老路：1000-only（X10/UTF-8 旧编码）的应用绝不收 SGR 滚轮字节——
        // 剥掉鼠标模式位后交给 scroll_report，让其回落 ALT 平移或本地回滚；
        // SGR 已协商时保留原样（含 Shift 按住时的存量转发行为）。
        let point = alacritty_terminal::index::Point::new(
            alacritty_terminal::index::Line(0),
            alacritty_terminal::index::Column(0),
        );
        let fallback_mode = if mode.contains(alacritty_terminal::term::TermMode::SGR_MOUSE) {
            mode
        } else {
            mode - (alacritty_terminal::term::TermMode::MOUSE_REPORT_CLICK
                | alacritty_terminal::term::TermMode::MOUSE_MOTION
                | alacritty_terminal::term::TermMode::MOUSE_DRAG)
        };
        if let Some(bytes) = crate::mouse::scroll_report(lines, point, 0, fallback_mode) {
            // 传输期被 gate 静默吞（防污染协议流），见 pty_write
            self.pty_write(&bytes);
        } else {
            self.state.with_term_mut(|term| {
                term.scroll_display(alacritty_terminal::grid::Scroll::Delta(lines));
            });
        }
        cx.notify();
    }

    /// Process pending terminal events.
    ///
    /// This method drains all available events from the event receiver
    /// and handles them appropriately. Note: bytes are processed in the
    /// async reader task, not here.
    fn process_events(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 命令失败旗标翻转（OSC 133;D 在字节消费路径置位）→ 走 scroll 回调
        // 通知工作区点亮红点；不带这步，钉底静默会话的红点要等无关重绘。
        if self.last_failed != self.last_command_failed() {
            self.schedule_scroll_report(cx);
        }
        // Process terminal events (from alacritty event proxy)
        while let Ok(event) = self.event_rx.try_recv() {
            match event {
                TerminalEvent::Wakeup => {
                    // Terminal has new content - already handled by async task
                }
                TerminalEvent::Bell => {
                    if let Some(ref callback) = self.bell_callback {
                        callback(window, cx);
                    } else if self.config.bell_notification {
                        // 显式开启才发系统通知（长命令跑完提醒）
                        send_desktop_notification("LaterTerm", "终端 bell 响铃");
                    } else {
                        // 默认视觉提示：请求一帧重绘（闪烁指示由宿主自行强化），不外发系统通知。
                        cx.notify();
                    }
                }
                TerminalEvent::Title(title) => {
                    if let Some(ref callback) = self.title_callback {
                        callback(window, cx, &title);
                    }
                }
                TerminalEvent::ClipboardStore(text) => {
                    if let Some(ref callback) = self.clipboard_store_callback {
                        callback(window, cx, &text);
                    } else {
                        // OSC 52 默认行为：无回调时直接写系统剪贴板
                        let _ = crate::clipboard::Clipboard::new()
                            .and_then(|mut clipboard| clipboard.copy(&text));
                    }
                }
                TerminalEvent::ClipboardLoad => {
                    // OSC 52 读：把系统剪贴板内容写入终端输入（等价粘贴）。
                    // 走 paste_input 统一入口（Ctrl+Shift+V / 历史「填入」同款）：
                    // 采集引擎把这次写入当作键入，之后追加键入再回车能采到完整
                    // 命令；传输期被 gate 静默吞。
                    if let Ok(text) = crate::clipboard::Clipboard::new()
                        .and_then(|mut clipboard| clipboard.paste())
                        && !text.is_empty()
                        // 点亮熄灭相位即补 notify（commit_input 同口径）：本路径
                        // 自带 Context，光标不等回显重绘立即恢复可见。
                        && self.paste_input(text.as_bytes())
                    {
                        cx.notify();
                    }
                }
                TerminalEvent::Exit => {
                    if let Some(callback) = self.exit_callback.take() {
                        // 兼容旧回调接口，不能在 render 中直接修改父布局。
                        cx.defer_in(window, move |_, window, cx| callback(window, cx));
                    }
                }
                TerminalEvent::PtyWrite(text) => {
                    // 应用侧查询应答（kitty ?u / DECRQM / DA）直接写回本端
                    // PTY。刻意不走 commit_input：后者会触发 input_callback
                    // 把字节广播给其他窗格，协议应答不是用户输入，不该扩散。
                    // 已知取舍：本事件族只在 render 门控的 process_events 消费，
                    // 非活跃窗格里应用的查询应答会滞留到该窗格被绘制——事件
                    // 消费 render 门控是既有结构性约束，v1 不为它破例。
                    self.write_input(text.as_bytes());
                }
                TerminalEvent::DesktopNotice { title, body } => {
                    // OSC 9/777 桌面通知：沿用 bell_notification 门控（显式开启
                    // 才外发，默认静默——应用输出不可信，通知频率与 bell 同水位，
                    // v1 不节流；若后续需要可加 1s 合并窗口）。
                    if self.config.bell_notification {
                        let title = if title.is_empty() {
                            "LaterTerm".to_owned()
                        } else {
                            title
                        };
                        send_desktop_notification(&title, &body);
                    }
                }
            }
        }
    }

    /// Get the current terminal dimensions.
    ///
    /// # Returns
    ///
    /// A tuple of (columns, rows).
    pub fn dimensions(&self) -> (usize, usize) {
        (self.state.cols(), self.state.rows())
    }

    /// 预估本视图若放进 `size` 大小的容器，首帧会量出的网格尺寸。
    ///
    /// 返回 `(cols, rows, pixel_width, pixel_height)`，行列与首帧 prepaint
    /// 同一换算（[`grid_size_within`]）、同一份实测单格度量，像素与 resize
    /// 回调同式——几何估准的前提下与首帧实测**逐位相等**。宿主据此在新建
    /// 窗格、尚未起 PTY 时定初始尺寸：shell 启动读到的就是最终尺寸，不再
    /// 经历「占位尺寸 → 首帧 resize」（变窄方向会让 zsh `PROMPT_SP` 的擦除
    /// 标记折行，首行残留 `%`）。
    ///
    /// 单格度量未就绪（视图尚未渲染过首帧、或字体/缩放变更后待重测）时
    /// 返回 None——此时 cell 尺寸是构造期的粗略近似，拿它预估等于放任偏差。
    pub fn grid_size_for(&self, size: Size<Pixels>) -> Option<(usize, usize, u16, u16)> {
        if self.renderer.needs_measurement() {
            return None;
        }
        let cell_width: f32 = self.renderer.cell_width.into();
        let cell_height: f32 = self.renderer.cell_height.into();
        let (cols, rows) = grid_size_within(
            size,
            self.config.padding,
            self.renderer.cell_width,
            self.renderer.cell_height,
        );
        let pixel_width = (cols as f32 * cell_width).round().max(0.0) as u16;
        let pixel_height = (rows as f32 * cell_height).round().max(0.0) as u16;
        Some((cols, rows, pixel_width, pixel_height))
    }

    /// 按比例设置滚动位置：0.0 = 最老历史，1.0 = 底部。
    /// 用于宿主滚动条点击/拖拽；变化会立即请求终端重绘。
    pub fn set_scroll_fraction(&mut self, fraction: f32, cx: &mut Context<Self>) {
        let fraction = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else if fraction.is_sign_negative() {
            0.0
        } else {
            1.0
        };
        let changed = self.state.with_term_mut(|term| {
            let grid = term.grid();
            let scrollable = grid.total_lines().saturating_sub(grid.screen_lines());
            if scrollable == 0 {
                return false;
            }
            let target = ((1.0 - fraction) * scrollable as f32).round() as i32;
            let current = grid.display_offset() as i32;
            if target == current {
                return false;
            }
            term.scroll_display(alacritty_terminal::grid::Scroll::Delta(target - current));
            true
        });
        self.scroll_residual = 0.0;
        if changed {
            cx.notify();
            self.schedule_scroll_report(cx);
        }
    }

    /// 滚动状态摘要（display_offset / 可见行数 / 总行数），供外部画滚动条。
    pub fn scroll_summary(&self) -> ScrollSummary {
        self.state.with_term(|term| {
            let grid = term.grid();
            ScrollSummary {
                display_offset: grid.display_offset(),
                screen_lines: grid.screen_lines(),
                total_lines: grid.total_lines(),
            }
        })
    }

    /// Set a callback to be invoked when the scroll position or history size changes.
    /// 回调直接收到 [`ScrollSummary`]：触发点在实体 update 内，调用方若再
    /// read 实体会 panic（borrow-while-updating），故摘要随参下发。
    pub fn with_scroll_callback(
        mut self,
        callback: impl Fn(ScrollSummary, &mut Context<TerminalView>) + 'static,
    ) -> Self {
        self.scroll_callback = Some(Box::new(callback));
        self
    }

    /// 滚动摘要变化时触发一次 scroll 回调；150ms 防抖合并输出洪峰，
    /// 避免高频输出把宿主（整个工作区）拖进逐批次重渲染。
    fn schedule_scroll_report(&mut self, cx: &mut Context<Self>) {
        if self.scroll_callback.is_none() || self.scroll_report_scheduled {
            return;
        }
        self.scroll_report_scheduled = true;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.scroll_report_scheduled = false;
                let summary = this.scroll_summary();
                let failed = this.last_command_failed();
                if this.last_scroll != Some(summary) || this.last_failed != failed {
                    this.last_scroll = Some(summary);
                    this.last_failed = failed;
                    if let Some(callback) = &this.scroll_callback {
                        callback(summary, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Resize the terminal to new dimensions.
    ///
    /// This method should be called when the terminal view size changes.
    /// It updates the internal grid and notifies the terminal process of the new size.
    ///
    /// # Arguments
    ///
    /// * `cols` - New number of columns
    /// * `rows` - New number of rows
    pub fn resize(&mut self, cols: usize, rows: usize) {
        // 列变化 reflow 重排历史行：进行中的命令行起点（列 + 原文）不再可信。
        self.cmdline.invalidate();
        let cols = cols.max(1);
        let rows = rows.max(1);
        self.state.resize(cols, rows);
        // 像素尺寸 = 格子数 × 实测单格像素；0 会让远端按「窗口过小」降级
        // （堡垒机二维码等），拿不到度量时才归零。
        let cell_width: f32 = self.renderer.cell_width.into();
        let cell_height: f32 = self.renderer.cell_height.into();
        let pixel_width = if cell_width > 0.0 {
            (cols as f32 * cell_width).round() as u16
        } else {
            0
        };
        let pixel_height = if cell_height > 0.0 {
            (rows as f32 * cell_height).round() as u16
        } else {
            0
        };
        if let Some(callback) = &self.resize_callback {
            callback(cols, rows, pixel_width, pixel_height);
            *self.session_size.lock() = Some((cols, rows));
        }
    }

    /// Send text directly to the PTY, used by trusted quick-command UI actions.
    /// 传输期被 gate 静默吞（快捷命令不是协议应答，见 pty_write）。
    pub fn send_text(&mut self, text: &str) {
        // 命令面板与工作流动作下发的都是整行：当前输入行视作已提交，通知采集
        // 引擎清起点，下一条键入重新标起点。不带换行的 send_text 不通知。
        if text.contains(['\n', '\r']) {
            self.cmdline.note_external_submit();
        }
        self.pty_write(text.as_bytes());
    }

    /// 打开搜索（Ctrl+Shift+F / 右键菜单），终端保持焦点但按键转为搜索输入。
    /// 查询词沿用上次搜索（close_search 存档，见 [`Self::search_last_query`]），
    /// 非空时立即发起一次扫描——重开即见上次命中，不必重新敲词。
    pub fn open_search(&mut self, cx: &mut Context<Self>) {
        if self.search.is_none() {
            let restore = self.search_last_query.clone();
            self.search = Some(SearchState {
                query: restore.clone(),
                matches: Vec::new(),
                current: 0,
                case_sensitive: false,
                regex: false,
                whole_word: false,
                regex_error: None,
                search_pending: false,
            });
            if !restore.is_empty() {
                // 与 Enter 提交同口径：预置挂起凭证后直接发起，跳过防抖
                //（重开是单次动作，150ms 合并窗口无意义）
                if let Some(search) = self.search.as_mut() {
                    search.search_pending = true;
                }
                self.run_pending_search(cx);
            }
            cx.notify();
        }
    }

    /// 关闭搜索并恢复终端输入。
    pub fn close_search(&mut self, cx: &mut Context<Self>) {
        // 查询词先存档再摘状态：下次 open_search 回填（开关/Esc/✕ 三条
        // 关闭路径都汇聚于此，存档无遗漏）
        if let Some(search) = self.search.as_ref() {
            self.search_last_query = search.query.clone();
        }
        if self.search.take().is_some() {
            // bump 世代：作废在飞扫描——防其完成后把旧会话的命中写进
            // 重新打开的新搜索态（同步实现无此窗口，后台化特有竞态）
            self.search_generation += 1;
            self.marked_text.clear();
            cx.notify();
        }
    }

    /// 搜索开关（Ctrl+Shift+F 二段语义）：开着即关闭（查询词存档供重开
    /// 回填），关着即打开。宿主工作区快捷键唯一入口。
    pub fn toggle_search(&mut self, cx: &mut Context<Self>) {
        if self.search.is_some() {
            self.close_search(cx);
        } else {
            self.open_search(cx);
        }
    }

    /// 是否存在文本选区。
    pub fn has_selection(&self) -> bool {
        self.state.with_term(|term| term.selection.is_some())
    }

    /// 复制选中文本到剪贴板；无选区或空文本时不动作。
    ///
    /// 返回 `Some(字符数)` 表示已写入剪贴板（供宿主弹「已复制 N 字符」提示），
    /// `None` 表示无有效内容。
    pub fn copy_selection(&mut self, cx: &mut Context<Self>) -> Option<usize> {
        let text = self.state.with_term(|term| term.selection_to_string());
        // 纯空白选区（空格/换行/Tab 等不可见字符）不复制：空白区误拖选
        // 不该顶掉剪贴板里的有效内容，也不弹「已复制 N 字符」误导 toast。
        // 只拦截「trim 后为空」的选区；正常文本的首尾空白原样保留。
        if let Some(text) = text
            && !text.trim().is_empty()
        {
            let chars = text.chars().count();
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            Some(chars)
        } else {
            None
        }
    }

    /// 粘贴剪贴板文本到终端（原样写入 PTY，换行由应用自行处理）。
    pub fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
            && !text.is_empty()
        {
            // 点亮熄灭相位即补 notify（commit_input 同口径）：本路径自带
            // Context，光标不等回显重绘立即恢复可见。
            if self.paste_input(text.as_bytes()) {
                cx.notify();
            }
        }
    }

    /// 全选：覆盖可见区与全部回滚历史。
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.state.with_term_mut(|term| {
            let grid = term.grid();
            let mut selection = AlacSelection::new(
                AlacSelectionType::Lines,
                AlacPoint::new(term.topmost_line(), Column(0)),
                Side::Left,
            );
            selection.update(
                AlacPoint::new(
                    Line(grid.screen_lines() as i32 - 1),
                    Column(grid.columns().saturating_sub(1)),
                ),
                Side::Right,
            );
            term.selection = Some(selection);
        });
        cx.notify();
    }

    /// 清屏（等价 shell `clear`：清除可见区，回滚历史保留）。
    pub fn clear_screen(&mut self, cx: &mut Context<Self>) {
        self.state
            .with_term_mut(|term| term.clear_screen(ClearMode::All));
        cx.notify();
    }

    /// 重置终端状态（颜色、样式、终端模式全部恢复默认）。
    pub fn reset_terminal(&mut self, cx: &mut Context<Self>) {
        self.state.with_term_mut(|term| term.reset_state());
        // reset_state 会 grid.reset() 清掉全部历史内容：绝对行号所指内容
        // 不复存在，提示符标记一并作废（与 resize 作废同一失效类别）。
        self.state.invalidate_prompt_marks();
        // 网格已清空：进行中的命令行不复存在，起点一并作废。
        self.cmdline.invalidate();
        cx.notify();
    }

    /// 跳到上一条提示符标记（OSC 133；Alt+Shift+Up / 右键菜单）。
    /// 返回是否成跳（无标记 / 备用屏时为 false）。
    pub fn jump_prompt_previous(&mut self, cx: &mut Context<Self>) -> bool {
        let jumped = self
            .state
            .jump_prompt(crate::osc::PromptDirection::Previous);
        if jumped {
            cx.notify();
        }
        jumped
    }

    /// 跳到下一条提示符标记（OSC 133；Alt+Shift+Down / 右键菜单）。
    pub fn jump_prompt_next(&mut self, cx: &mut Context<Self>) -> bool {
        let jumped = self.state.jump_prompt(crate::osc::PromptDirection::Next);
        if jumped {
            cx.notify();
        }
        jumped
    }

    /// 提示符标记快照（滚动淘汰修正后；右键菜单可用性判定等宿主侧消费）。
    pub fn prompt_marks(&self) -> Vec<crate::osc::PromptMark> {
        self.state.prompt_marks()
    }

    /// 最近一条已结束命令是否失败（OSC 133;D exit≠0；标签栏红点数据源）。
    pub fn last_command_failed(&self) -> bool {
        self.state.last_command_failed()
    }

    /// 当前是否有命令运行中（OSC 133;C 与 D 之间窗态；v1 只暴露数据）。
    pub fn command_running(&self) -> bool {
        self.state.command_running()
    }

    /// 当前目录（OSC 7 上报，percent 解码后的绝对路径）。
    ///
    /// 仅本地会话返回：SSH 会话即使远端 shell 上报了 OSC 7，路径也属远端
    /// 文件系统，不能用于本地会话的 cwd 继承——非 Local 一律 None。
    pub fn cwd(&self) -> Option<String> {
        // TODO: SSH 远端 cwd 待 laterterm-ssh 接管后另行暴露（远端路径的
        // 转义/映射语义与本地不同，不塞进本入口）。
        if self.backend != BackendKind::Local {
            return None;
        }
        self.state.cwd().map(str::to_owned)
    }

    /// 当前光标行（含上方软换行续行拼接）的整行文本——SFTP 面板「定位」
    /// 解析提示符里的 cwd 用。空闲 shell 时光标停在提示符行，读到的即
    /// 「提示符原文 + 已键入内容」。备用屏（vim/htop 等）无提示符语义，
    /// 返回 None。
    pub fn current_prompt_line_text(&self) -> Option<String> {
        let probe = TermProbe(&self.state);
        let (_, alt_screen) = probe.cursor();
        if alt_screen {
            return None;
        }
        // 自下而上收集软换行段：上方行带 WRAPLINE（它折行进入下一行）
        // 才属于本段，最多回看 5 行防把长输出卷进来
        const MAX_ROWS: usize = 5;
        let mut parts = vec![probe.row_above(0)?];
        while parts.len() < MAX_ROWS
            && let Some(upper) = probe.row_above(parts.len())
            && upper.wrapped
        {
            parts.push(upper);
        }
        // parts 自下而上；拼接按阅读顺序自上而下、列升序
        let mut text = String::new();
        for row in parts.iter().rev() {
            let mut cells = row.cells.clone();
            cells.sort_by_key(|(column, _)| *column);
            text.extend(cells.into_iter().map(|(_, ch)| ch));
        }
        Some(text)
    }

    /// 终端可见区文本快照（AI 上下文附加用，AI 设计 §5.3）：只取当前
    /// viewport，不含 scrollback——防超长内容打爆模型 context_window；
    /// 备用屏（vim/htop 等）无「可见区即上下文」语义，返回 None
    /// （current_prompt_line_text 同判先例）。
    ///
    /// 实现与 [`TerminalState::snapshot_for_search`] 同口径：`with_term`
    /// 锁内纯复制；视口行经 `Line(row - display_offset)` 换算（回滚时视口
    /// 映进历史区，extract_url_span_at 同款换算与越界护栏）；跳过宽字符
    /// 占位列、NUL 规范化为空格（渲染/搜索同口径）。行尾填充空格与视口
    /// 底部整片空行裁掉——喂给下游的是「所见文本」而非网格等宽画布
    /// （内部空行保留，段落结构不丢）。
    pub fn visible_text(&self) -> Option<String> {
        self.state.with_term(|term| {
            if term.mode().contains(TermMode::ALT_SCREEN) {
                return None;
            }
            let grid = term.grid();
            let screen_lines = grid.screen_lines();
            let columns = grid.columns();
            let display_offset = grid.display_offset() as i32;
            let mut text = String::with_capacity(screen_lines * (columns + 1));
            for row in 0..screen_lines {
                let line = Line(row as i32 - display_offset);
                // 越界防御：display_offset ≤ history 的不变量在先，仍按
                // extract_url_span_at 的护栏口径显式检查——绝不在 grid[Line]
                // 的 debug_assert（storage.rs compute_index）上 panic。
                if line < grid.topmost_line() || line > grid.bottommost_line() {
                    continue;
                }
                let grid_line = &grid[line];
                for column in 0..columns {
                    let cell = &grid_line[Column(column)];
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    // NUL 规范化：空 cell 填充 '\0' 按渲染与搜索口径记为空格
                    text.push(if cell.c == '\0' { ' ' } else { cell.c });
                }
                while text.ends_with(' ') {
                    text.pop();
                }
                text.push('\n');
            }
            Some(text.trim_end().to_string())
        })
    }

    /// 最近一次 OSC 9;4 进度上报（ConEmu；state=0 移除后为 None）。
    /// v1 仅暴露数据——进度 UI 暂不呈现（设计阶段随 osc133 角标统一决定）。
    pub fn progress(&self) -> Option<crate::osc::ProgressState> {
        self.state.progress()
    }

    /// 搜索查询追加分本（来自 InputHandler 提交或按键）。
    fn search_push_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(search) = &mut self.search {
            search.query.push_str(text);
            self.schedule_search(cx);
        }
    }

    /// 删除查询的最后一个字符。
    fn search_backspace(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = &mut self.search
            && search.query.pop().is_some()
        {
            self.schedule_search(cx);
        }
    }

    /// 查询变化后的 150ms 防抖搜索（先例 schedule_scroll_report）：合并
    /// 快速连击，洪峰期只跑最后一次。挂起期间按 Enter 会消费挂起并发起
    /// 后台扫描（见 on_key_down 的 Enter 双分支），届时本任务醒来发现无
    /// 挂起直接丢弃。
    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        if self
            .search
            .as_ref()
            .is_some_and(|search| search.search_pending)
        {
            return;
        }
        if let Some(search) = &mut self.search {
            search.search_pending = true;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |this, cx| {
                // 防抖期间搜索已关闭、或已被 Enter 同步提交：直接丢弃
                if this
                    .search
                    .as_ref()
                    .is_some_and(|search| search.search_pending)
                {
                    this.run_pending_search(cx);
                }
            });
        })
        .detach();
    }

    /// 执行挂起的搜索（防抖任务与 Enter 提交共用）。
    ///
    /// 写回语义与同步版严格一致：更新 matches、current=0、滚到首命中；
    /// 非法正则只写 regex_error（红字内联报错），上次有效结果保留不动
    /// 不滚动。实现为「快照（主线程单次持锁）→ 后台扫描 → 世代门禁写回」：
    /// - **单飞**：在飞期间新查询只记 pending，在飞完成后补发（同屏至多
    ///   一份快照，不随防抖连发叠加内存）；
    /// - **过期丢弃**：仅世代相等才写回——空查询清空与 close_search 均会
    ///   bump 世代作废在飞扫描（防旧命中复活到已清空/新开的搜索态上）；
    ///   扫描期间
    ///   终端有新输出**不做任何丢弃**，写回无条件执行。语义论证：同步
    ///   实现的 matches 同样只反映「扫描完成时刻」的网格（锁释放后 PTY
    ///   新输出立即使结果过时、absolute 行号随环形缓冲推移），后台版只是
    ///   把该时刻延后几十毫秒，最终一致性/定位漂移表现与现状严格等同。
    fn run_pending_search(&mut self, cx: &mut Context<Self>) {
        // 先摘出查询与选项（借用收窄到最短，后续分段重借）
        let (query, options) = match self.search.as_ref() {
            Some(search) => (
                search.query.clone(),
                crate::terminal::SearchOptions {
                    case_sensitive: search.case_sensitive,
                    regex: search.regex,
                    whole_word: search.whole_word,
                },
            ),
            None => return,
        };
        // 消费挂起标记（防抖任务与 Enter 的「已提交」凭证）
        if let Some(search) = self.search.as_mut() {
            search.search_pending = false;
        }
        // 空查询：与同步实现一致地同步清空（无需快照/后台）
        if query.is_empty() {
            self.search_generation += 1;
            if let Some(search) = self.search.as_mut() {
                search.matches.clear();
                search.current = 0;
                search.regex_error = None;
            }
            self.scroll_to_current_match();
            cx.notify();
            return;
        }
        // 单飞：在飞时记 pending，在飞完成后由 finish_pending_search 补发
        if self.search_inflight {
            if let Some(search) = self.search.as_mut() {
                search.search_pending = true;
            }
            return;
        }
        // needle 备料与 scan_snapshot 契约一致（正则传原样、子串按大小写
        // 预 lowercase；与同步入口 search_with_options 同式）
        let needle: Vec<char> = if options.regex || options.case_sensitive {
            query.chars().collect()
        } else {
            query.to_lowercase().chars().collect()
        };
        // 快照在主线程构建（原子性：锁窗口内同帧网格状态）；匹配全部移后台
        let snapshot = self.state.snapshot_for_search();
        self.search_generation += 1;
        let generation = self.search_generation;
        self.search_inflight = true;
        cx.spawn(async move |this, cx| {
            // 后台扫描：纯函数，快照与 needle 均为 owned 数据（Send+'static）
            let result = cx
                .background_executor()
                .spawn(async move { crate::terminal::scan_snapshot(&snapshot, &needle, options) })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.finish_pending_search(generation, result, cx);
            });
        })
        .detach();
    }

    /// 扫描完成写回（世代门禁 + 单飞补发）；完成回调与单测共用。
    ///
    /// 世代相等才写回（过期结果整体丢弃、不滚动）；写回后消费
    /// Shift+Enter 的补跳诉求，最后补发挂起的新查询（单飞链）。
    fn finish_pending_search(
        &mut self,
        generation: u64,
        result: Result<Vec<crate::terminal::SearchMatch>, String>,
        cx: &mut Context<Self>,
    ) {
        self.search_inflight = false;
        if self.search_generation == generation {
            let jump_prev = self.search_prev_after_write.take() == Some(generation);
            let mut wrote_matches = false;
            if let Some(search) = self.search.as_mut() {
                match result {
                    Ok(matches) => {
                        search.matches = matches;
                        search.current = 0;
                        search.regex_error = None;
                        wrote_matches = true;
                    }
                    Err(message) => {
                        // 非法正则：内联报错，matches/current 不动也不滚动
                        //（与同步版一致：上次有效结果保留原地）
                        search.regex_error = Some(message);
                    }
                }
            }
            // 落首命中（仅成功路径；同步版 Err 路径不滚动）
            if wrote_matches {
                self.scroll_to_current_match();
            }
            // Shift+Enter 补跳：wrap 到末条（同步版「先出结果再上移」的
            // 后台化两步；非法正则时在保留的旧结果上跳，同同步版）
            if jump_prev && !self.search.as_ref().is_some_and(|s| s.matches.is_empty()) {
                if let Some(search) = self.search.as_mut() {
                    search.current = search.matches.len() - 1;
                }
                self.scroll_to_current_match();
            }
        }
        // 补发挂起的新查询（单飞链：在飞期间到达的查询在此续跑）
        if self
            .search
            .as_ref()
            .is_some_and(|search| search.search_pending)
        {
            self.run_pending_search(cx);
        }
        cx.notify();
    }

    /// 立即按当前查询与选项执行搜索（Alt+C/R/W 开关切换路径，唯一绕过
    /// 防抖的入口）：清掉挂起标记后走 run_pending_search 完整语义。
    fn refresh_search(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = &mut self.search {
            search.search_pending = false;
        }
        self.run_pending_search(cx);
    }

    /// Alt+R / .* 钮：切换正则模式；开启瞬间关闭全字（互斥语义：
    /// 正则用户自行写 \b），并清掉上一次的非法正则报错。
    fn toggle_search_regex(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = &mut self.search {
            search.regex = !search.regex;
            if search.regex {
                search.whole_word = false;
            }
            search.regex_error = None;
        }
        self.refresh_search(cx);
    }

    /// Alt+C / Aa 钮：切换大小写敏感。
    fn toggle_search_case(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = &mut self.search {
            search.case_sensitive = !search.case_sensitive;
        }
        self.refresh_search(cx);
    }

    /// Alt+W / W 钮：切换全字匹配。正则开启时整段无效（键臂卫 + 按钮置灰
    /// 同一语义），不做任何动作也不触发搜索。
    fn toggle_search_whole_word(&mut self, cx: &mut Context<Self>) {
        if self.search.as_ref().is_some_and(|search| search.regex) {
            return;
        }
        if let Some(search) = &mut self.search {
            search.whole_word = !search.whole_word;
        }
        self.refresh_search(cx);
    }

    /// 跳到下一个命中（回环）。
    fn search_select_next(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = &mut self.search
            && !search.matches.is_empty()
        {
            search.current = (search.current + 1) % search.matches.len();
            self.scroll_to_current_match();
            cx.notify();
        }
    }

    /// 跳到上一个命中（回环）。
    fn search_select_prev(&mut self, cx: &mut Context<Self>) {
        if let Some(search) = &mut self.search
            && !search.matches.is_empty()
        {
            search.current = (search.current + search.matches.len() - 1) % search.matches.len();
            self.scroll_to_current_match();
            cx.notify();
        }
    }

    /// 滚动网格使当前命中大致落在视口上部三分之一处。
    fn scroll_to_current_match(&mut self) {
        let Some(match_) = self
            .search
            .as_ref()
            .and_then(|search| search.matches.get(search.current).copied())
        else {
            return;
        };
        self.state.with_term_mut(|term| {
            let grid = term.grid();
            let history = grid.total_lines() - grid.screen_lines();
            let desired = history as i64 + (grid.screen_lines() as i64 / 3) - match_.line as i64;
            let desired = desired.clamp(0, history as i64) as i32;
            let delta = desired - grid.display_offset() as i32;
            if delta != 0 {
                term.scroll_display(alacritty_terminal::grid::Scroll::Delta(delta));
            }
        });
    }

    /// Get the current terminal configuration.
    ///
    /// # Returns
    ///
    /// A reference to the current configuration.
    pub fn config(&self) -> &TerminalConfig {
        &self.config
    }

    /// Get the focus handle for this terminal view.
    ///
    /// # Returns
    ///
    /// A reference to the focus handle.
    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus_handle
    }

    /// 注入 UI 语义色板（主题接线入口）：搜索栏/选区/URL 覆盖层/兜底底色
    /// 随之整体换肤。调用方（app-unified 线）在创建视图时初始下发、主题
    /// 热更新时随 update_config 链再次下发；注入后 notify 立即重绘。
    ///
    /// 仅替换 UI chrome 用色：终端 16 色体系走 [`TerminalConfig::colors`] /
    /// `update_config`，两套体系互不覆盖。
    pub fn set_ui_palette(&mut self, ui: UiPalette, cx: &mut Context<Self>) {
        self.ui = ui;
        cx.notify();
    }

    /// Update the terminal configuration.
    ///
    /// This method updates the terminal's configuration, including font settings,
    /// padding, and color palette. Changes take effect on the next render.
    ///
    /// # Arguments
    ///
    /// * `config` - The new configuration to apply
    /// * `cx` - The context for triggering a repaint
    pub fn update_config(&mut self, config: TerminalConfig, cx: &mut Context<Self>) {
        // Update the terminal grid and PTY when dimensions change.
        if config.cols != self.config.cols || config.rows != self.config.rows {
            self.resize(config.cols, config.rows);
        }
        if config.scrollback != self.config.scrollback {
            self.state.set_scrollback(config.scrollback);
            // 缩小滚动上限会把最老行挤出缓冲：进行中的命令行起点一并作废。
            self.cmdline.invalidate();
        }
        if config.kitty_keyboard != self.config.kitty_keyboard {
            // kitty 协议开关运行期切换：Term::set_options 会清空协议模式栈
            // 并摘除 KITTY_KEYBOARD_PROTOCOL 位（alacritty 权威语义）
            self.state.update_term_config(config.kitty_keyboard);
        }
        // 光标闪烁开关变化时立即恢复常显，避免停留在熄灭相位。
        if config.cursor_blink != self.config.cursor_blink && config.cursor_blink {
            self.blink_on
                .store(true, std::sync::atomic::Ordering::Relaxed);
            cx.notify();
        }

        if !config.smooth_scrolling {
            self.scroll_residual = 0.0;
        }
        let font_changed = self.renderer.font_family != config.font_family
            || self.renderer.font_size != config.font_size
            || self.renderer.line_height_multiplier != config.line_height_multiplier
            || self.renderer.font_fallbacks != config.font_fallbacks;
        self.renderer.font_family = config.font_family.clone();
        self.renderer.font_size = config.font_size;
        self.renderer.line_height_multiplier = config.line_height_multiplier.max(0.1);
        self.renderer.palette = config.colors.clone();
        // 连字不影响单元格度量，无需重新测量
        self.renderer.ligatures = config.ligatures;
        self.renderer.font_fallbacks = config.font_fallbacks.clone();
        // 光标形状只改绘制几何，同样无需重新测量
        self.renderer.cursor_style = config.cursor_style;
        // 背景不透明度同样不影响单元格度量，不参与 font_changed 重测判定；
        // 钳制与配置层 sanitize（0.15~1.0）同口径
        self.renderer.background_opacity = config.background_opacity.clamp(0.15, 1.0);
        if font_changed {
            self.renderer.invalidate_measurement();
            self.font_trace_changed = true;
        }

        // Store the new config
        self.config = config;

        // Trigger a repaint - cell dimensions will be recalculated via measure_cell()
        cx.notify();
    }

    /// Calculate terminal dimensions from pixel bounds and cell size.
    ///
    /// Helper method to determine how many columns and rows fit in the given bounds.
    #[allow(dead_code)]
    fn calculate_dimensions(&self, bounds: Bounds<Pixels>) -> (usize, usize) {
        let width_f32: f32 = bounds.size.width.into();
        let height_f32: f32 = bounds.size.height.into();
        let cell_width_f32: f32 = self.renderer.cell_width.into();
        let cell_height_f32: f32 = self.renderer.cell_height.into();

        let cols = ((width_f32 / cell_width_f32) as usize).max(1);
        let rows = ((height_f32 / cell_height_f32) as usize).max(1);
        (cols, rows)
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let utf16: Vec<u16> = self.marked_text.encode_utf16().collect();
        if range.start <= range.end && range.end <= utf16.len() {
            adjusted_range.replace(range.clone());
            String::from_utf16(&utf16[range]).ok()
        } else {
            Some(String::new())
        }
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let cursor = self.marked_text.encode_utf16().count();
        Some(UTF16Selection {
            range: cursor..cursor,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        if self.marked_text.is_empty() {
            None
        } else {
            Some(0..self.marked_text.encode_utf16().count())
        }
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked_text.clear();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 搜索打开时输入提交文本转为搜索查询（IME 提交与物理键盘共用此路径）
        if self.search.is_some() {
            self.search_push_text(text, cx);
            return;
        }
        self.marked_text.clear();
        self.commit_input(text.as_bytes(), cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked_text.clear();
        self.marked_text.push_str(new_text);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        // 锚定光标单元格：输入法候选框跟随光标，而不是停在视图左上角
        let (row, col) = self.state.ime_anchor();
        let x = element_bounds.origin.x
            + self.config.padding.left
            + self.renderer.cell_width * col as f32;
        let y = element_bounds.origin.y
            + self.config.padding.top
            + self.renderer.cell_height * row as f32;
        Some(Bounds {
            origin: Point { x, y },
            size: Size {
                width: self.renderer.cell_width,
                height: self.renderer.cell_height,
            },
        })
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 记录所属窗口句柄: PTY 数据任务依赖它把重绘绑定到本窗口。
        if self.window_handle.is_none() {
            self.window_handle = Some(window.window_handle());
        }
        // 本帧已渲染到当前数据版本
        self.rendered_epoch = self.state.data_epoch();
        // 渲染时刻（blink 停摆门控的时间源）：tick→notify→render→last_paint
        // 自持链条保证活跃期门控永不误停
        self.last_paint = now_millis();
        // Process any pending events
        self.process_events(window, cx);
        // 滚动位置/历史行数变化时通知宿主（防抖定时器，不在 render 期直接 notify）
        self.schedule_scroll_report(cx);

        // Get terminal state and renderer for rendering
        let state_arc = self.state.term_arc();
        let needs_measurement = self.renderer.needs_measurement();
        let trace = font_trace_reason(
            font_trace_enabled(),
            needs_measurement,
            self.font_trace_changed,
        )
        .map(|reason| {
            (
                reason,
                Instant::now(),
                cx.entity_id(),
                window.scale_factor(),
            )
        });
        if needs_measurement {
            self.renderer.measure_cell(window);
            self.font_trace_changed = false;
        }
        let trace = trace.map(|(reason, started, entity_id, scale)| {
            (reason, started, entity_id, scale, started.elapsed())
        });
        // metrics 已在实体 render 阶段测量完成；canvas 只捕获一次不可变快照，
        // 避免每个标签切换/每帧再 clone 后重复测量。
        let renderer = self.renderer.clone();
        let resize_callback = self.resize_callback.clone();
        let session_size = self.session_size.clone();
        // 快照缓冲池句柄：canvas 闭包帧尾归还、下帧复用（见 snapshot_cache 字段注记）
        let snapshot_cache = self.snapshot_cache.clone();
        let focus_handle = self.focus_handle.clone();
        // 光标可见性快照：canvas 闭包在绘制阶段读取（闪烁相位由 blink 任务驱动）
        let cursor_visible =
            !self.config.cursor_blink || self.blink_on.load(std::sync::atomic::Ordering::Relaxed);
        let entity = cx.entity();
        // 平滑滚动残差只用于滚轮行量化累积（触控板像素增量凑整行，不丢行），
        // 不再作为绘制偏移：残差在滚动结束后长期残留（-1..1 行），把文本整体
        // 推移最多一行，而鼠标取格、选区高亮、搜索命中、URL 悬停全部按整数
        // 网格行锚定——曾致选区高亮盖住 A 行、复制却产出上一行（触控板滚动
        // 后选中即复现）。绘制一律网格对齐，残差仅留在累计器里凑下一整行。
        let scroll_offset = 0.0;
        let padding = self.config.padding;
        // 搜索快照：canvas 闭包在绘制阶段执行，不能借用 self
        let search_open = self.search.is_some();
        let current_match = self
            .search
            .as_ref()
            .and_then(|search| search.matches.get(search.current).copied());
        // IME 预编辑快照（同上，绘制阶段读取）
        let marked_text = self.marked_text.clone();
        // URL 悬停快照（canvas 闭包绘制下划线用）
        let url_hover = self.url_hover.clone();
        // UI 语义色板快照（UiPalette 为 Copy）：搜索栏与 canvas 覆盖层共用
        let ui = self.ui;
        // 禁用态退隐字色：UiPalette::text_disabled 槽位（palette.rs 口径
        // darken(bright_black, 0.08)）
        let disabled_text = ui.text_disabled;
        let search_bar = self.search.as_ref().map(|search| {
            let counter_text = search_counter_text(search);
            // 非法正则 → danger 红字报错；正常计数 → 主题 warning 槽
            let counter_color = if search.regex_error.is_some() {
                ui.danger
            } else {
                ui.warning
            };
            // 悬浮卡片（LaterMD 家族风格）：右上角圆角描边小卡，两行布局——
            // 行1 查询 + 计数、行2 开关/跳转钮 + 精简提示。wrapper 左右贴边
            // 保证窄分屏下卡片不溢出（max_w_full 钳制），卡片本体靠右。
            div()
                .absolute()
                .top_2()
                .left_2()
                .right_2()
                .flex()
                .justify_end()
                .child(
                    div()
                        .w(px(380.0))
                        .max_w_full()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .p_2()
                        .rounded_lg()
                        .border_1()
                        .border_color(ui.border_strong)
                        // scrim 语义浮层底：随主题亮暗翻转（底色微压暗
                        // @0.96），透明窗口模式下不盖死窗口透明像素
                        .bg(ui.overlay_scrim)
                        .text_size(px(12.0))
                        .text_color(ui.text)
                        // 行1：「搜索」标签（accent）+ 查询文本 + 计数
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_1()
                                .child(div().text_color(ui.accent).child("搜索"))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .child(format!("{}▏", search.query)),
                                )
                                .child(div().text_color(counter_color).child(counter_text)),
                        )
                        // 行2：Aa / .* / W 开关 + ▲▼ 跳转（search_bar_button
                        // 点击 stop_propagation 不建选区；文本字形——SVG 图标
                        // 经 AssetSource 挂 app 层，termview 无资产源可解析）
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(search_bar_button(
                                    cx,
                                    &ui,
                                    disabled_text,
                                    "Aa",
                                    search.case_sensitive,
                                    false,
                                    |this, cx| this.toggle_search_case(cx),
                                ))
                                .child(search_bar_button(
                                    cx,
                                    &ui,
                                    disabled_text,
                                    ".*",
                                    search.regex,
                                    false,
                                    |this, cx| this.toggle_search_regex(cx),
                                ))
                                .child(search_bar_button(
                                    cx,
                                    &ui,
                                    disabled_text,
                                    "W",
                                    search.whole_word,
                                    search.regex, // 正则开启时全字置灰（互斥语义）
                                    |this, cx| this.toggle_search_whole_word(cx),
                                ))
                                .child(div().w(px(6.0)))
                                .child(search_bar_button(
                                    cx,
                                    &ui,
                                    disabled_text,
                                    "▲",
                                    false,
                                    false,
                                    |this, cx| this.search_select_prev(cx),
                                ))
                                .child(search_bar_button(
                                    cx,
                                    &ui,
                                    disabled_text,
                                    "▼",
                                    false,
                                    false,
                                    |this, cx| this.search_select_next(cx),
                                ))
                                .child(div().w(px(6.0)))
                                // ✕ 关闭搜索栏（同 Esc 语义）：键盘之外的
                                // 可见出口，点掉后焦点/选区由 close_search 收尾
                                .child(search_bar_button(
                                    cx,
                                    &ui,
                                    disabled_text,
                                    "✕",
                                    false,
                                    false,
                                    |this, cx| this.close_search(cx),
                                ))
                                .child(
                                    div()
                                        .ml_auto()
                                        .text_size(px(11.0))
                                        .text_color(ui.text_muted)
                                        .child("Enter↓ ⇧Enter↑ Esc 关闭"),
                                ),
                        ),
                )
            // Aa / .* / W 三开关钮 + ▲▼ 跳转钮 + ✕ 关闭钮（24px 方钮，见
            // search_bar_button：点击 stop_propagation 不建选区；
            // ▲▼/Aa/.*/W/✕ 保留文本字形——SVG 图标经 AssetSource 挂
            // app 层，termview 无资产源可解析）
        });

        // 透明模式（background_opacity<1）该 filler 改画全透明：它被下方
        // canvas 满覆盖，保留不透明色会把窗口透明像素盖死（alpha 承载单点
        // 在宿主层，如 LaterTerm 工作区根容器的主题 background 原色@o）。
        // 不透明模式取 ui.terminal_bg（主题 background 原色）：消除与
        // 0x1A1B26 主题底的双底色错位（旧值 0x1e1e1e 为游离灰）。
        let root_bg: gpui::Fill = if self.config.background_opacity < 1.0 {
            gpui::transparent_black().into()
        } else {
            ui.terminal_bg.into()
        };
        let root = div()
            .size_full()
            .bg(root_bg)
            .track_focus(&self.focus_handle)
            // 悬停 URL 时小手光标（命中才有下划线与跳转语义，否则保持箭头）
            .when(url_hover.is_some(), |root| {
                root.cursor(gpui::CursorStyle::PointingHand)
            })
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_click))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .child(
                canvas(
                    move |bounds, _window, _cx| bounds,
                    move |bounds, _, window, cx| {
                        let rt = render_trace_enabled();
                        let rt_closure_started = rt.then(Instant::now);
                        window.handle_input(
                            &focus_handle,
                            ElementInputHandler::new(bounds, entity.clone()),
                            cx,
                        );
                        use alacritty_terminal::grid::Dimensions;

                        // 测量已在上面的实体 render 阶段完成；闭包是 move+FnOnce，
                        // 直接使用 move 进来的 renderer。注意：上方 `let renderer =
                        // self.renderer.clone()`（font_family String + font_fallbacks
                        // Vec + palette ~4.4KB 白拷贝）本体仍在每帧路径——量级 µs 级
                        // 非瓶颈，独立复核 2026-11-07 确认；如需消除可改 Arc 共享。

                        let cell_width_f32: f32 = renderer.cell_width.into();
                        let cell_height_f32: f32 = renderer.cell_height.into();

                        // 行列换算与宿主预估（grid_size_for）共用唯一口径：
                        // 扣内边距后按单格像素向下取整，极小窗口钳到 1。
                        let (cols, rows) = grid_size_within(
                            bounds.size,
                            padding,
                            renderer.cell_width,
                            renderer.cell_height,
                        );

                        // Helper struct implementing Dimensions for resize
                        struct TermSize {
                            cols: usize,
                            rows: usize,
                        }
                        impl Dimensions for TermSize {
                            fn total_lines(&self) -> usize {
                                self.rows
                            }
                            fn screen_lines(&self) -> usize {
                                self.rows
                            }
                            fn columns(&self) -> usize {
                                self.cols
                            }
                            fn last_column(&self) -> alacritty_terminal::index::Column {
                                alacritty_terminal::index::Column(self.cols.saturating_sub(1))
                            }
                            fn bottommost_line(&self) -> alacritty_terminal::index::Line {
                                alacritty_terminal::index::Line(self.rows as i32 - 1)
                            }
                            fn topmost_line(&self) -> alacritty_terminal::index::Line {
                                alacritty_terminal::index::Line(0)
                            }
                        }

                        // Resize the grid first, then notify the PTY without holding its lock.
                        let resize_lock_started = trace.map(|_| Instant::now());
                        let (needs_resize, old_cols, old_rows, resize_lock_wait, resize_elapsed) = {
                            let mut term = state_arc.lock();
                            let resize_lock_wait = resize_lock_started.map(|started| started.elapsed());
                            let current_cols = term.columns();
                            let current_rows = term.screen_lines();
                            if cols != current_cols || rows != current_rows {
                                let resize_started = trace.map(|_| Instant::now());
                                term.resize(TermSize { cols, rows });
                                (
                                    true,
                                    current_cols,
                                    current_rows,
                                    resize_lock_wait,
                                    resize_started.map(|started| started.elapsed()),
                                )
                            } else {
                                (false, current_cols, current_rows, resize_lock_wait, None)
                            }
                        };
                        let callback_elapsed = if needs_resize || *session_size.lock() != Some((cols, rows)) {
                            if let Some(ref callback) = resize_callback {
                                let callback_started = trace.map(|_| Instant::now());
                                // 像素尺寸 = 格子数 × 实测单格像素，透传给 PTY
                                // （ws_xpixel/ypixel 为 0 会让远端误判窗口过小）
                                let pixel_width =
                                    (cols as f32 * cell_width_f32).round().max(0.0) as u16;
                                let pixel_height =
                                    (rows as f32 * cell_height_f32).round().max(0.0) as u16;
                                callback(cols, rows, pixel_width, pixel_height);
                                *session_size.lock() = Some((cols, rows));
                                callback_started.map(|started| started.elapsed())
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                        // 唯一一次持锁：捕获同帧可见网格快照（cells/selection/cursor/
                        // display_offset 同帧一致），随取随放——锁窗口从「整段绘制」缩到
                        // 「快照复制」，为未来的第二线程消费者（后台快照/诊断抓帧）留路。
                        // 快照缓冲自缓冲池取用（复用行容量，稳态帧零分配），帧尾归还。
                        let mut frame = snapshot_cache.lock().take().unwrap_or_default();
                        let paint_lock_started = trace.map(|_| Instant::now());
                        let rt_lock_started = rt.then(Instant::now);
                        let paint_lock_wait;
                        let rt_lock_wait;
                        let rt_lock_hold;
                        let rt_snapshot;
                        let history_lines;
                        let rt_cells;
                        {
                            let term = state_arc.lock();
                            paint_lock_wait = paint_lock_started.map(|started| started.elapsed());
                            rt_lock_wait = rt_lock_started.map(|started| started.elapsed());
                            // 锁获取成功：paint_lock_hold 计时起点（口径见 render_trace_enabled 注记）
                            let rt_hold_started = rt.then(Instant::now);
                            let rt_capture_started = rt.then(Instant::now);
                            FrameSnapshot::capture_into(&term, &mut frame);
                            // guard 释放前一刻：hold 终点（本实现锁窗口＝快照复制本体）
                            rt_lock_hold = rt_hold_started.map(|started| started.elapsed());
                            rt_snapshot = rt_capture_started.map(|started| started.elapsed());
                            history_lines = trace.map(|_| frame.total_lines - frame.screen_lines);
                            rt_cells = rt.then(|| frame.screen_lines * frame.columns);
                        }

                        // Paint the terminal with measured dimensions（锁外：数据源=快照）
                        let paint_started = trace.map(|_| Instant::now());
                        let rt_paint_started = rt.then(Instant::now);
                        // 记录内容原点（URL 点击检测用：padding 内侧的字符区起点；无需锁）
                        entity.update(cx, |view: &mut Self, _| {
                            view.last_content_origin = Some(Point {
                                x: bounds.origin.x + padding.left,
                                y: bounds.origin.y + padding.top,
                            });
                            if needs_resize {
                                // canvas 直连 Term::resize 的第二条 resize 路径：
                                // 列变化 reflow 重排历史行、绝对行号整体失效，
                                // 提示符标记整体作废（与 TerminalState::resize
                                // 同一决策，见 crate::osc 模块注记）
                                view.state.invalidate_prompt_marks();
                                // 进行中的命令行起点同样锚在重排前的行列上，一并作废
                                view.cmdline.invalidate();
                            }
                        });
                        renderer.paint_frame(
                            bounds,
                            padding,
                            &frame,
                            window,
                            cx,
                            cursor_visible,
                            scroll_offset,
                        );
                        let paint_elapsed = paint_started.map(|started| started.elapsed());
                        let rt_paint_elapsed = rt_paint_started.map(|started| started.elapsed());
                        let rt_overlay_started = rt.then(Instant::now);

                        // URL 悬停下划线：网格行/列范围 → 格底 1px 线（accent 色），随滚动移动
                        if let Some((_, row, start_col, end_col)) = &url_hover {
                            let origin_x = bounds.origin.x + padding.left;
                            let origin_y = bounds.origin.y + padding.top;
                            let x = origin_x + renderer.cell_width * (*start_col as f32);
                            let y = origin_y
                                + renderer.cell_height * (*row as f32 + 1.0)
                                - px(1.0);
                            let width = renderer.cell_width * ((end_col - start_col) as f32);
                            window.paint_quad(gpui::quad(
                                Bounds {
                                    origin: Point { x, y },
                                    size: Size {
                                        width,
                                        height: px(1.0),
                                    },
                                },
                                px(0.0),
                                // 0x7AA2F7@0.9 → accent@0xE6（alpha 与现值一致仅换色源）
                                tint_hsla(ui.accent, 0xE6),
                                Edges::<Pixels>::default(),
                                gpui::transparent_black(),
                                gpui::BorderStyle::default(),
                            ));
                        }

                        let trace_report = trace.map(|(reason, started, entity_id, scale, measure_elapsed)| {
                            (reason, entity_id, scale, measure_elapsed, started.elapsed())
                        });

                        // 当前搜索命中的高亮覆盖层（网格坐标锚定，随滚动移动；数据源=快照）
                        if search_open
                            && let Some(match_) = current_match
                            && let Some(rect) = search_match_rect(
                                match_.line,
                                match_.column,
                                match_.len,
                                frame.display_offset,
                                frame.total_lines - frame.screen_lines,
                                frame.screen_lines,
                                Point {
                                    x: bounds.origin.x + padding.left,
                                    y: bounds.origin.y + padding.top,
                                },
                                renderer.cell_width,
                                renderer.cell_height,
                            )
                        {
                            window.paint_quad(gpui::quad(
                                rect,
                                px(0.0),
                                // 主题 warning 槽 @ 0x59（alpha 与旧字面值一致）
                                tint_hsla(ui.warning, 0x59),
                                Edges::<Pixels>::default(),
                                gpui::transparent_black(),
                                gpui::BorderStyle::default(),
                            ));
                        }
                        // 文本选区高亮：逐行画选区段覆盖（数据源=快照，与 cells 同帧）
                        if let Some(selection) = frame.selection {
                            let origin_x = bounds.origin.x + padding.left;
                            let origin_y = bounds.origin.y + padding.top;
                            for (screen_row, start_col, end_col) in selection_row_spans(
                                selection,
                                frame.display_offset,
                                frame.columns,
                                frame.screen_lines,
                            ) {
                                let x = origin_x + renderer.cell_width * start_col as f32;
                                let y = origin_y + renderer.cell_height * screen_row as f32;
                                window.paint_quad(gpui::quad(
                                    Bounds {
                                        origin: Point { x, y },
                                        size: Size {
                                            width: renderer.cell_width
                                                * (end_col - start_col) as f32,
                                            height: renderer.cell_height,
                                        },
                                    },
                                    px(0.0),
                                    // 0x7AA2F7@0.30 → accent@0x4D（alpha 与现值一致仅换色源）
                                    tint_hsla(ui.accent, 0x4D),
                                    Edges::<Pixels>::default(),
                                    gpui::transparent_black(),
                                    gpui::BorderStyle::default(),
                                ));
                            }
                        }
                        // IME 预编辑浮层：光标处起排、带下划线，画在网格与搜索层之上
                        if !marked_text.is_empty() {
                            let origin = Point {
                                x: bounds.origin.x + padding.left,
                                y: bounds.origin.y + padding.top,
                            };
                            renderer.paint_preedit_frame(
                                &frame,
                                origin,
                                window,
                                cx,
                                &marked_text,
                                scroll_offset,
                            );
                        }
                        let rt_overlay_elapsed = rt_overlay_started.map(|started| started.elapsed());
                        // 快照块内 guard 已释放；帧尾把快照归还缓冲池（下帧复用行容量），
                        // 诊断 I/O 不占任何锁、也不持快照。
                        *snapshot_cache.lock() = Some(frame);
                        if rt {
                            // 诊断输出在锁与快照释放之后：I/O 不进锁窗口（口径见 render_trace_enabled 注记）
                            let as_ms = |duration: Option<Duration>| {
                                duration.map_or(f64::NAN, |value| value.as_secs_f64() * 1000.0)
                            };
                            let closure_ms = rt_closure_started
                                .map(|started| started.elapsed().as_secs_f64() * 1000.0)
                                .unwrap_or(f64::NAN);
                            eprintln!(
                                "[render-trace] grid={cols}x{rows} cells={} paint_lock_wait_ms={:.3} paint_lock_hold_ms={:.3} snapshot_ms={:.3} paint_ms={:.3} overlay_ms={:.3} paint_closure_ms={:.3}",
                                rt_cells.unwrap_or_default(),
                                as_ms(rt_lock_wait),
                                as_ms(rt_lock_hold),
                                as_ms(rt_snapshot),
                                as_ms(rt_paint_elapsed),
                                as_ms(rt_overlay_elapsed),
                                closure_ms,
                            );
                        }
                        if let Some((reason, entity_id, scale, measure_elapsed, total_elapsed)) = trace_report {
                            let as_ms = |duration: Option<Duration>| {
                                duration.map(|value| value.as_secs_f64() * 1000.0)
                            };
                            eprintln!(
                                "[font-trace] phase=termview entity={entity_id} reason={reason} scale={scale:.2} old_grid={old_cols}x{old_rows} grid={cols}x{rows} history_lines={} cell_px={:.2}x{:.2} measure_ms={:.3} resize_lock_ms={:?} resize_ms={:?} callback_ms={:?} paint_lock_ms={:?} paint_ms={:?} render_to_paint_ms={:.3}",
                                history_lines.unwrap_or_default(),
                                cell_width_f32,
                                cell_height_f32,
                                measure_elapsed.as_secs_f64() * 1000.0,
                                as_ms(resize_lock_wait),
                                as_ms(resize_elapsed),
                                as_ms(callback_elapsed),
                                as_ms(paint_lock_wait),
                                as_ms(paint_elapsed),
                                total_elapsed.as_secs_f64() * 1000.0,
                            );
                        }
                    },
                )
                .size_full(),
            );
        if let Some(bar) = search_bar {
            root.child(bar)
        } else {
            root
        }
    }
}

/// 用系统默认浏览器打开 URL。
/// 用系统默认浏览器打开 URL（跨平台：open / cmd start / xdg-open）。
pub fn open_url(url: &str) {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(target_os = "windows") {
        ("cmd", vec!["/c", "start", url])
    } else {
        ("xdg-open", vec![url])
    };
    let _ = std::process::Command::new(program).args(args).spawn();
}

/// 发送系统桌面通知（终端 bell → 通知，长命令跑完提醒）。
///
/// 触发器（audit.rs 泵）与 OSC 9/777 桌面通知复用同一出口：spawn 后台进程
/// 即返回，不阻塞调用线程。文本属不可信输入：先截断再按目标解释器的引号
/// 语法转义（osascript 双引号串 / PowerShell 单引号串），防参数注入。
pub fn send_desktop_notification(title: &str, body: &str) {
    let title = truncate_notification_text(title);
    let body = truncate_notification_text(body);
    let (program, args): (&str, Vec<String>) = if cfg!(target_os = "macos") {
        // AppleScript 双引号字符串：\ 与 " 逐字转义（先 \ 后 "，顺序不能反）
        let title = escape_applescript_string(&title);
        let body = escape_applescript_string(&body);
        (
            "osascript",
            vec![
                "-e".to_string(),
                format!("display notification \"{body}\" with title \"{title}\""),
            ],
        )
    } else if cfg!(target_os = "windows") {
        // PowerShell 单引号字符串：' 翻倍（''）——漏转义可被
        // `'); 命令; ('` 逃逸成任意命令执行
        let title = title.replace('\'', "''");
        let body = body.replace('\'', "''");
        (
            "powershell",
            vec![
                "-c".to_string(),
                format!("New-BurnToastNotification -Text '{title}','{body}' 2>$null"),
            ],
        )
    } else {
        // notify-send 走参数数组不经 shell，引号无特殊语义，无需转义
        (
            "notify-send",
            vec![
                "-a".to_string(),
                title.to_string(),
                title.to_string(),
                body.to_string(),
            ],
        )
    };
    let _ = std::process::Command::new(program).args(args).spawn();
}

/// 通知文本截断 + 换行拍平（128 字符上限：桌面通知是单行短文案，
/// OSC 9/777 的正文是应用输出，长度不受我方控制）。
fn truncate_notification_text(text: &str) -> String {
    const MAX_CHARS: usize = 128;
    text.chars()
        .take(MAX_CHARS)
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect()
}

/// AppleScript 双引号字符串转义：`\` → `\\`、`"` → `\"`（必须先转义
/// 反斜杠，否则会先给转义符再加引号产生 `\"` 歧义序列）。
fn escape_applescript_string(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// 剥离字节流中夹带的括号粘贴结束标记 `\e[201~`。
///
/// 括号粘贴开启时收端以 201~ 作为「粘贴结束、后续为真实键入」的分界；
/// 剪贴板内容若被构造夹带该序列（如网页复制投毒），会把标记后的内容
/// 越过粘贴区直接注入应用。逐字节扫描，`\e` 后不匹配即原样放行。
fn strip_paste_end(bytes: &[u8]) -> Vec<u8> {
    const END: &[u8] = b"\x1b[201~";
    if !bytes.windows(END.len()).any(|w| w == END) {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(END) {
            i += END.len();
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// 粘贴快捷键判定：Ctrl+Shift+V 或 Shift+Insert。
///
/// 纯函数无视图状态，供 `on_key_down` 在搜索拦截分支之后匹配；
/// 命中后按键交宿主 [`PasteRequestCallback`] 处理，不再透传 PTY。
pub fn paste_shortcut_matches(keystroke: &Keystroke) -> bool {
    let m = &keystroke.modifiers;
    if m.alt || m.function {
        return false;
    }
    // Cmd+V（macOS 平台惯例）：platform 在 mac = Cmd。此前 platform 直接
    // 排除，Cmd+V 既不走粘贴也不透传（key equivalent 双路皆断），整键被吞。
    if m.platform && !m.control && !m.shift && keystroke.key.eq_ignore_ascii_case("v") {
        return true;
    }
    // Ctrl+Shift+V：三个修饰位全亮才认（避免 Ctrl+V 0x16 透传终端惯例被误
    // 伤），平台修饰（Cmd/Super）附加时也不认——与原精确匹配语义一致。
    if m.control && m.shift && !m.platform && keystroke.key.eq_ignore_ascii_case("v") {
        return true;
    }
    // Shift+Insert：笔记本无菜单键场景的主粘贴键；Ctrl/Alt 附加时不认
    !m.control && !m.platform && m.shift && keystroke.key == "insert"
}

/// 真实网格的采集探针：把 [`TerminalState`] 适配成 [`GridProbe`]。
///
/// 一律以光标为参照，不做任何绝对行号换算（原因见 [`crate::cmdline`] 模块
/// 注记）。三个方法各自只持一把 term 锁，读完即放。
pub(crate) struct TermProbe<'a>(pub &'a TerminalState);

impl GridProbe for TermProbe<'_> {
    fn cursor(&self) -> (usize, bool) {
        self.0.with_term(|term| {
            (
                term.grid().cursor.point.column.0,
                term.mode().contains(TermMode::ALT_SCREEN),
            )
        })
    }

    fn row_above(&self, up: usize) -> Option<CmdlineRow> {
        self.0.with_term(|term| row_above_cursor(term, up))
    }

    fn command_running(&self) -> bool {
        self.0.command_running()
    }
}

/// 读光标上方第 `up` 行（0 = 光标行本身）；越过历史顶返回 `None`。
///
/// 必须先做范围检查再索引：越界的 `grid[Line]` 会触发 alacritty 的
/// debug_assert（storage.rs compute_index），与 [`TerminalState::extract_url_span_at`
/// 的防御同一口径。逐格取文本与 `Term::bounds_to_string` 同口径：跳过
/// WIDE_CHAR_SPACER 与 LEADING_WIDE_CHAR_SPACER，NUL 归一为空格，并附带
/// 格内的零宽字符。
fn row_above_cursor(
    term: &alacritty_terminal::term::Term<GpuiEventProxy>,
    up: usize,
) -> Option<CmdlineRow> {
    let grid = term.grid();
    let line = Line(grid.cursor.point.line.0 - up as i32);
    if line < grid.topmost_line() || line > grid.bottommost_line() {
        return None;
    }
    let columns = grid.columns();
    let grid_line = &grid[line];
    let mut cells = Vec::with_capacity(columns);
    for column in 0..columns {
        let cell = &grid_line[Column(column)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        // NUL 规范化：空 cell 按渲染与搜索口径记为空格
        cells.push((column, if cell.c == '\0' { ' ' } else { cell.c }));
        if let Some(zero_width) = cell.zerowidth() {
            cells.extend(zero_width.iter().map(|&ch| (column, ch)));
        }
    }
    Some(CmdlineRow {
        cells,
        columns,
        // 末列带 WRAPLINE = 本行软换行进入下一行
        wrapped: grid_line[Column(columns - 1)]
            .flags
            .contains(Flags::WRAPLINE),
    })
}

#[cfg(test)]
mod tests {
    use super::{TerminalConfig, TerminalExited, TerminalSession, TerminalView, TransferFlavor};
    use alacritty_terminal::grid::Dimensions;
    use gpui::{AppContext, MouseButton, MouseDownEvent, TestAppContext};
    use laterterm_core::{BackendKind, SessionStreams};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FinishedSession;
    impl TerminalSession for FinishedSession {
        fn backend(&self) -> BackendKind {
            BackendKind::Local
        }
        fn title(&self) -> String {
            String::new()
        }
        fn take_streams(&self) -> std::io::Result<SessionStreams> {
            Ok(SessionStreams {
                reader: Box::new(std::io::empty()),
                writer: Box::new(std::io::sink()),
            })
        }
        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn kill(&self) {}
    }

    /// SSH 后端测试替身：cwd 继承的本地/远端判别依赖 backend() 定格。
    struct SshSession;
    impl TerminalSession for SshSession {
        fn backend(&self) -> BackendKind {
            BackendKind::Ssh
        }
        fn title(&self) -> String {
            String::new()
        }
        fn take_streams(&self) -> std::io::Result<SessionStreams> {
            Ok(SessionStreams {
                reader: Box::new(std::io::empty()),
                writer: Box::new(std::io::sink()),
            })
        }
        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn kill(&self) {}
    }

    /// 搜索态按键直驱（与 on_right_click 直调先例同口径）。
    fn press_key(
        terminal: &mut TerminalView,
        key: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<TerminalView>,
    ) {
        terminal.on_key_down(
            &gpui::KeyDownEvent {
                keystroke: gpui::Keystroke::parse(key).unwrap(),
                is_held: false,
            },
            window,
            cx,
        );
    }

    #[test]
    fn font_trace_is_opt_in_and_only_covers_remeasurement() {
        use super::{font_trace_reason, font_trace_requested};
        use std::ffi::OsStr;

        assert!(!font_trace_requested(None));
        assert!(!font_trace_requested(Some(OsStr::new("0"))));
        assert!(!font_trace_requested(Some(OsStr::new("true"))));
        assert!(font_trace_requested(Some(OsStr::new("1"))));
        assert_eq!(font_trace_reason(false, true, true), None);
        assert_eq!(font_trace_reason(true, false, false), None);
        assert_eq!(font_trace_reason(true, false, true), None);
        assert_eq!(font_trace_reason(true, true, false), Some("initial"));
        assert_eq!(font_trace_reason(true, true, true), Some("font_change"));
    }

    #[gpui::test]
    fn first_layout_synchronizes_session_even_if_grid_size_matches(cx: &mut TestAppContext) {
        use std::sync::Mutex;
        struct RecordingSession(Arc<Mutex<Vec<(u16, u16)>>>);
        impl TerminalSession for RecordingSession {
            fn backend(&self) -> BackendKind {
                BackendKind::Local
            }
            fn title(&self) -> String {
                String::new()
            }
            fn take_streams(&self) -> std::io::Result<SessionStreams> {
                Ok(SessionStreams {
                    reader: Box::new(std::io::empty()),
                    writer: Box::new(std::io::sink()),
                })
            }
            fn resize(
                &self,
                cols: u16,
                rows: u16,
                _pixel_width: u16,
                _pixel_height: u16,
            ) -> std::io::Result<()> {
                self.0.lock().unwrap().push((cols, rows));
                Ok(())
            }
            fn kill(&self) {}
        }
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let captured = sizes.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(
                Arc::new(RecordingSession(captured)),
                TerminalConfig::default(),
                cx,
            )
        });
        cx.run_until_parked();
        let grid = terminal.read_with(cx, |view, _| {
            view.state.with_term(|term| {
                use alacritty_terminal::grid::Dimensions;
                (term.columns() as u16, term.screen_lines() as u16)
            })
        });
        sizes.lock().unwrap().clear();
        let captured = sizes.clone();
        let (_second, cx) = cx.add_window_view(|_, cx| {
            let config = TerminalConfig {
                cols: grid.0 as usize,
                rows: grid.1 as usize,
                ..TerminalConfig::default()
            };
            TerminalView::new(Arc::new(RecordingSession(captured)), config, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            sizes.lock().unwrap().last().copied(),
            Some(grid),
            "首次布局必须同步会话网格"
        );
    }

    #[gpui::test]
    fn grid_point_at_maps_visible_row_through_display_offset(cx: &mut TestAppContext) {
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update(cx, |view, _| {
            // 显式固定小网格，避免依赖测试窗口首帧测量出的尺寸
            view.resize(10, 5);
            // 先灌出回滚历史，否则空网格无法滚动
            for i in 0..20 {
                view.state.process_bytes(format!("line {i}\r\n").as_bytes());
            }
            view.last_content_origin = Some(gpui::Point {
                x: gpui::px(0.0),
                y: gpui::px(0.0),
            });
            view.renderer.cell_width = gpui::px(10.0);
            view.renderer.cell_height = gpui::px(20.0);
            // 向上滚 2 行后，可见首行对应网格 Line(-2)
            view.state.with_term_mut(|term| {
                term.scroll_display(alacritty_terminal::grid::Scroll::Delta(2));
            });
            let point = view
                .grid_point_at(gpui::point(gpui::px(5.0), gpui::px(10.0)))
                .expect("网格点");
            assert_eq!(
                point.line.0, -2,
                "可见首行在 display_offset=2 时应映射为 Line(-2)"
            );
            assert_eq!(point.column.0, 0);
        });
    }

    #[gpui::test]
    fn mouse_selection_roundtrips_text_and_clears_on_plain_click(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseMoveEvent, MouseUpEvent};

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |view, window, cx| {
            view.state.process_bytes(b"hello selection\r\n$ ");
            view.last_content_origin = Some(gpui::Point {
                x: gpui::px(0.0),
                y: gpui::px(0.0),
            });
            view.renderer.cell_width = gpui::px(10.0);
            view.renderer.cell_height = gpui::px(20.0);

            let down = |position, click_count| MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count,
                first_mouse: false,
            };
            let move_to = |position| MouseMoveEvent {
                position,
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            };
            let up = |position| MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count: 1,
            };

            // 拖拽：down(0,0) → move(0,4) → up，应选中 "hello"
            view.on_mouse_down(
                &down(gpui::point(gpui::px(5.0), gpui::px(10.0)), 1),
                window,
                cx,
            );
            view.on_mouse_move(
                &move_to(gpui::point(gpui::px(45.0), gpui::px(10.0))),
                window,
                cx,
            );
            view.on_mouse_up(&up(gpui::point(gpui::px(45.0), gpui::px(10.0))), window, cx);
            assert!(view.has_selection(), "拖拽后应有选区");
            let text = view.state.with_term(|term| term.selection_to_string());
            assert_eq!(text.as_deref(), Some("hello"));

            // 复制公开 API 不 panic（剪贴板写入走 gpui）
            view.copy_selection(cx);

            // 单击（未拖拽）→ up 后选区清空
            view.on_mouse_down(
                &down(gpui::point(gpui::px(5.0), gpui::px(10.0)), 1),
                window,
                cx,
            );
            view.on_mouse_up(&up(gpui::point(gpui::px(5.0), gpui::px(10.0))), window, cx);
            assert!(!view.has_selection(), "单击未拖拽不应留下选区");
        });
    }

    #[gpui::test]
    fn simple_selection_distinguishes_same_cell_jitter_from_real_drag(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseMoveEvent, MouseUpEvent};

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |view, window, cx| {
            view.resize(10, 5);
            view.last_content_origin = Some(gpui::Point {
                x: gpui::px(0.0),
                y: gpui::px(0.0),
            });
            view.renderer.cell_width = gpui::px(10.0);
            view.renderer.cell_height = gpui::px(20.0);

            let down = || MouseDownEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(25.0), gpui::px(70.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            };
            let move_to = |x, y| MouseMoveEvent {
                position: gpui::point(gpui::px(x), gpui::px(y)),
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            };
            let up = || MouseUpEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(29.0), gpui::px(74.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
            };

            // macOS 单击常伴随同格 NSLeftMouseDragged：不能因此选中一个空白格。
            view.on_mouse_down(&down(), window, cx);
            view.on_mouse_move(&move_to(29.0, 74.0), window, cx);
            view.on_mouse_up(&up(), window, cx);
            assert!(!view.has_selection(), "同格微小拖动不应留下选区");

            // 真正离开原格后再拖回来，仍保留 alacritty 的单格选择语义。
            view.on_mouse_down(&down(), window, cx);
            view.on_mouse_move(&move_to(55.0, 70.0), window, cx);
            view.on_mouse_move(&move_to(29.0, 74.0), window, cx);
            view.on_mouse_up(&up(), window, cx);
            assert!(view.has_selection(), "拖出再返回原格应保留单格选区");
        });
    }

    #[gpui::test]
    fn keyboard_input_clears_existing_selection(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseMoveEvent, MouseUpEvent};
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            view.state.process_bytes(b"hello selection\r\n$ ");
            view.last_content_origin = Some(gpui::Point {
                x: gpui::px(0.0),
                y: gpui::px(0.0),
            });
            view.renderer.cell_width = gpui::px(10.0);
            view.renderer.cell_height = gpui::px(20.0);

            let down = MouseDownEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            };
            let move_to = MouseMoveEvent {
                position: gpui::point(gpui::px(45.0), gpui::px(10.0)),
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            };
            let up = MouseUpEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(45.0), gpui::px(10.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
            };
            view.on_mouse_down(&down, window, cx);
            view.on_mouse_move(&move_to, window, cx);
            view.on_mouse_up(&up, window, cx);
            assert!(view.has_selection(), "前置条件：拖拽后应有选区");

            view.commit_input(b"x", cx);
            assert!(!view.has_selection(), "键盘输入应清除旧选区");
            assert_eq!(*buffer.lock().unwrap(), b"x", "清除选区不得吞掉键入");
        });
    }

    #[gpui::test]
    fn copy_on_select_auto_copies_valid_selection_on_mouse_up(cx: &mut TestAppContext) {
        use gpui::{ClipboardItem, Modifiers, MouseMoveEvent, MouseUpEvent};

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |view, window, cx| {
            view.state.process_bytes(b"hello selection\r\n$ ");
            view.last_content_origin = Some(gpui::Point {
                x: gpui::px(0.0),
                y: gpui::px(0.0),
            });
            view.renderer.cell_width = gpui::px(10.0);
            view.renderer.cell_height = gpui::px(20.0);

            let down = |position, click_count| MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count,
                first_mouse: false,
            };
            let move_to = |position| MouseMoveEvent {
                position,
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            };
            let up = |position| MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count: 1,
            };

            // 拖拽松开（默认开）→ 自动写入剪贴板
            view.on_mouse_down(
                &down(gpui::point(gpui::px(5.0), gpui::px(10.0)), 1),
                window,
                cx,
            );
            view.on_mouse_move(
                &move_to(gpui::point(gpui::px(45.0), gpui::px(10.0))),
                window,
                cx,
            );
            view.on_mouse_up(&up(gpui::point(gpui::px(45.0), gpui::px(10.0))), window, cx);
            assert!(view.has_selection(), "拖拽后应有选区");
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("hello".to_string()),
                "拖拽松开应自动复制选中文本"
            );

            // 预写哨兵后单击清选区：不覆盖剪贴板
            cx.write_to_clipboard(ClipboardItem::new_string("sentinel".to_string()));
            view.on_mouse_down(
                &down(gpui::point(gpui::px(5.0), gpui::px(10.0)), 1),
                window,
                cx,
            );
            view.on_mouse_up(&up(gpui::point(gpui::px(5.0), gpui::px(10.0))), window, cx);
            assert!(!view.has_selection(), "单击未拖拽不应留下选区");
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("sentinel".to_string()),
                "单击清选区路径不应覆盖剪贴板"
            );
        });

        // 关闭开关：拖拽松开保留选区但不写剪贴板
        let (terminal_off, cx) = cx.add_window_view(|_, cx| {
            let config = TerminalConfig {
                copy_on_select: false,
                ..TerminalConfig::default()
            };
            TerminalView::new(Arc::new(FinishedSession), config, cx)
        });
        terminal_off.update_in(cx, |view, window, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("sentinel".to_string()));
            view.state.process_bytes(b"hello selection\r\n$ ");
            view.last_content_origin = Some(gpui::Point {
                x: gpui::px(0.0),
                y: gpui::px(0.0),
            });
            view.renderer.cell_width = gpui::px(10.0);
            view.renderer.cell_height = gpui::px(20.0);

            let down = |position, click_count| MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count,
                first_mouse: false,
            };
            let move_to = |position| MouseMoveEvent {
                position,
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            };
            let up = |position| MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count: 1,
            };

            view.on_mouse_down(
                &down(gpui::point(gpui::px(5.0), gpui::px(10.0)), 1),
                window,
                cx,
            );
            view.on_mouse_move(
                &move_to(gpui::point(gpui::px(45.0), gpui::px(10.0))),
                window,
                cx,
            );
            view.on_mouse_up(&up(gpui::point(gpui::px(45.0), gpui::px(10.0))), window, cx);
            assert!(view.has_selection(), "关闭开关仍应保留选区");
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("sentinel".to_string()),
                "开关关闭时拖拽松开不应写剪贴板"
            );
        });
    }

    /// macOS 真实 Enter 事件会带 `key_char='\n'`；必须优先走终端控制键路径
    /// 发送 CR，而不是被可打印文本分支交给 InputHandler（后者发出 LF）。
    #[gpui::test]
    fn macos_enter_key_char_sends_cr(cx: &mut TestAppContext) {
        use gpui::KeyDownEvent;
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
                .with_input_callback(move |bytes| {
                    assert!(bytes != b"\n", "Enter 不得以 LF 形态进入 InputHandler 回调");
                });
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            let mut keystroke = gpui::Keystroke::parse("enter").unwrap();
            keystroke.key_char = Some("\n".into());
            view.on_key_down(
                &KeyDownEvent {
                    keystroke,
                    is_held: false,
                },
                window,
                cx,
            );
            assert_eq!(*buffer.lock().unwrap(), b"\r", "macOS Enter 必须发送 CR");
        });
    }

    /// macOS 的 Tab 同样带 `key_char='\t'`（且是 key equivalent，GPUI 对
    /// equivalent 跳过 interpretKeyEvents，InputHandler 路径到不了）——
    /// 若被可打印文本分支拦下，整键被吞，shell 补全（本地与 SSH 远端）
    /// 全部失灵。必须走按键编码发 HT；Shift+Tab 编码为 \x1b[Z。
    #[gpui::test]
    fn macos_tab_key_char_sends_ht_and_shift_tab_sends_backtab(cx: &mut TestAppContext) {
        use gpui::KeyDownEvent;
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            let mut keystroke = gpui::Keystroke::parse("tab").unwrap();
            keystroke.key_char = Some("\t".into());
            view.on_key_down(
                &KeyDownEvent {
                    keystroke,
                    is_held: false,
                },
                window,
                cx,
            );
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\t",
                "macOS Tab 必须发送 HT（补全依赖）"
            );

            buffer.lock().unwrap().clear();
            let mut keystroke = gpui::Keystroke::parse("shift-tab").unwrap();
            keystroke.key_char = Some("\t".into());
            view.on_key_down(
                &KeyDownEvent {
                    keystroke,
                    is_held: false,
                },
                window,
                cx,
            );
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[Z",
                "Shift+Tab 必须发送 backtab 序列"
            );
        });
    }

    /// 配置的字体缺失时必须回退到平台等宽：GPUI 对缺失 family 是静默
    /// 逐字符回退，不探测就会得到非等宽 advance（prompt 大空隙 + 观感差）。
    #[gpui::test]
    fn missing_font_family_falls_back_to_platform_monospace(cx: &mut TestAppContext) {
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let config = TerminalConfig {
                font_family: "NoSuchMonoFont-laterterm-probe".into(),
                ..Default::default()
            };
            TerminalView::new(Arc::new(FinishedSession), config, cx)
        });
        terminal.update_in(cx, |view, window, _| {
            use gpui::px as gpui_px;
            view.renderer.measure_cell(window);
            let resolved = view
                .renderer
                .resolved_family()
                .expect("缺失字体应回退到平台等宽");
            assert_ne!(
                resolved, "NoSuchMonoFont-laterterm-probe",
                "回退 family 不得等于缺失的配置值"
            );
            assert!(view.renderer.cell_width > gpui_px(0.0), "回退后应测得列宽");
        });
    }

    /// 网格换算纯函数（首帧 prepaint 与宿主预估共用）：扣内边距、向下取整、
    /// 极小容器钳到 1。
    #[test]
    fn grid_size_within_subtracts_padding_floors_and_clamps() {
        use super::grid_size_within;
        use gpui::{Edges, px};

        let padding = Edges::all(px(8.0));
        // (645−16)/7.83 = 80.3 → 80 列；(436−16)/18.16 = 23.1 → 23 行
        let size = gpui::size(px(645.0), px(436.0));
        assert_eq!(
            grid_size_within(size, padding, px(7.83), px(18.16)),
            (80, 23)
        );
        // 恰好整除：正好 22 列 2 行，不多算
        let exact = gpui::size(px(176.0), px(40.0));
        assert_eq!(
            grid_size_within(exact, Edges::all(px(0.0)), px(8.0), px(20.0)),
            (22, 2)
        );
        // 容器比内边距还小 → 钳到 1×1
        let tiny = gpui::size(px(4.0), px(0.0));
        assert_eq!(grid_size_within(tiny, padding, px(7.83), px(18.16)), (1, 1));
    }

    /// resize 参数录制器（`(cols, rows, pixel_width, pixel_height)`）。
    type ResizeLog = Arc<std::sync::Mutex<Vec<(usize, usize, u16, u16)>>>;
    struct ResizeProbe(ResizeLog);
    impl TerminalSession for ResizeProbe {
        fn backend(&self) -> BackendKind {
            BackendKind::Local
        }
        fn title(&self) -> String {
            String::new()
        }
        fn take_streams(&self) -> std::io::Result<SessionStreams> {
            Ok(SessionStreams {
                reader: Box::new(std::io::empty()),
                writer: Box::new(std::io::sink()),
            })
        }
        fn resize(
            &self,
            cols: u16,
            rows: u16,
            pixel_width: u16,
            pixel_height: u16,
        ) -> std::io::Result<()> {
            self.0
                .lock()
                .unwrap()
                .push((cols as usize, rows as usize, pixel_width, pixel_height));
            Ok(())
        }
        fn kill(&self) {}
    }

    /// 宿主预估接口：视图占满给定尺寸的容器时，预估应**逐位等于**首帧实际
    /// 报给会话的 resize 参数——宿主拿它当 PTY 初始尺寸，PTY 才不会被首帧
    /// resize。度量置脏（字体/缩放变更待重测）时不给数。
    #[gpui::test]
    fn grid_size_for_matches_first_frame_resize(cx: &mut TestAppContext) {
        let resizes: ResizeLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let config = TerminalConfig {
                padding: gpui::Edges::all(gpui::px(8.0)),
                ..Default::default()
            };
            TerminalView::new(Arc::new(ResizeProbe(Arc::clone(&resizes))), config, cx)
        });
        use gpui::px;
        cx.simulate_resize(gpui::size(px(645.0), px(436.0)));
        cx.run_until_parked();
        let asked = *resizes
            .lock()
            .unwrap()
            .last()
            .expect("首帧应向会话报网格尺寸");
        terminal.update_in(cx, |view, _, _| {
            let size = gpui::size(px(645.0), px(436.0));
            assert_eq!(
                view.grid_size_for(size),
                Some(asked),
                "预估应逐位等于首帧报给会话的尺寸"
            );
            view.renderer.invalidate_measurement();
            assert!(
                view.grid_size_for(size).is_none(),
                "度量置脏期间不得拿过期度量预估"
            );
        });
    }

    /// 录制写入字节的 stdin 替身；断言鼠标上报编码用。
    struct RecordingWriter(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for RecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// 首写挂住的 stdin 替身：首次 write 先发 `first_in_flight` 标记（测试
    /// 据此确认首块已进入泵线程的 write_all），再自旋等 `released` 放行；
    /// 之后的 write 直接落地。用于把泵线程确定性钉在 write 里，观测「入队
    /// →取消优先→gate 泵出复核」的交错顺序。
    struct HangingWriter {
        record: Arc<std::sync::Mutex<Vec<u8>>>,
        first_in_flight: flume::Sender<()>,
        released: Arc<std::sync::atomic::AtomicBool>,
        armed: std::sync::atomic::AtomicBool,
    }
    impl std::io::Write for HangingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let _ = self.first_in_flight.send(());
                while !self.released.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
            self.record.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// 轮询等待谓词成立（泵线程异步落地的字节），超时即 panic。
    fn wait_for(timeout: std::time::Duration, predicate: impl FnMut() -> bool) {
        let mut predicate = predicate;
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if predicate() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("等待 stdin 泵线程落地超时");
    }

    /// 固定网格度量，并用真实 VTE 解析置位鼠标模式后清空字节缓冲。
    fn enable_mouse_reporting(
        view: &mut TerminalView,
        enable_sequence: &[u8],
        buffer: &Arc<std::sync::Mutex<Vec<u8>>>,
    ) {
        view.state.process_bytes(b"hello selection\r\n$ ");
        view.state.process_bytes(enable_sequence);
        view.last_content_origin = Some(gpui::Point {
            x: gpui::px(0.0),
            y: gpui::px(0.0),
        });
        view.renderer.cell_width = gpui::px(10.0);
        view.renderer.cell_height = gpui::px(20.0);
        buffer.lock().unwrap().clear();
    }

    #[gpui::test]
    fn sgr_click_reports_bytes_and_suppresses_local_selection(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseMoveEvent, MouseUpEvent};
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            enable_mouse_reporting(view, b"\x1b[?1000;1006h", &buffer);
            let term_mode = alacritty_terminal::term::TermMode::MOUSE_REPORT_CLICK
                | alacritty_terminal::term::TermMode::SGR_MOUSE;
            assert!(
                view.state.mode().contains(term_mode),
                "?1000;1006h 必须真实置位 CLICK|SGR"
            );

            let down = MouseDownEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            };
            view.on_mouse_down(&down, window, cx);
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M",
                "按下上报 SGR press"
            );
            assert!(!view.has_selection(), "上报接管时本地选区让位");

            // 1000 模式不报移动
            let motion = MouseMoveEvent {
                position: gpui::point(gpui::px(45.0), gpui::px(10.0)),
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            };
            view.on_mouse_move(&motion, window, cx);
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M",
                "1000 模式移动不上报"
            );
            assert!(!view.has_selection(), "上报接管期间不建本地选区");

            let up = MouseUpEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
            };
            view.on_mouse_up(&up, window, cx);
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M\x1b[<0;1;1m",
                "松开上报 SGR release"
            );
            assert!(
                view.mouse_down_reported.is_none(),
                "release 后不得悬挂按下标记"
            );
        });
    }

    #[gpui::test]
    fn sgr_drag_reports_motion_bytes_without_local_selection(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseMoveEvent, MouseUpEvent};
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            enable_mouse_reporting(view, b"\x1b[?1002;1006h", &buffer);

            let down = |position| MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            };
            let drag_to = |position| MouseMoveEvent {
                position,
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            };
            let up = |position| MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count: 1,
            };

            view.on_mouse_down(
                &down(gpui::point(gpui::px(5.0), gpui::px(10.0))),
                window,
                cx,
            );
            assert_eq!(*buffer.lock().unwrap(), b"\x1b[<0;1;1M", "press 上报");

            // 拖到 col 4 → 32;5;1
            view.on_mouse_move(
                &drag_to(gpui::point(gpui::px(45.0), gpui::px(10.0))),
                window,
                cx,
            );
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M\x1b[<32;5;1M",
                "拖拽移动按 32 上报"
            );
            assert!(!view.has_selection(), "拖拽期间不建本地选区");

            // 同格重复移动去重，不重发
            view.on_mouse_move(
                &drag_to(gpui::point(gpui::px(45.0), gpui::px(10.0))),
                window,
                cx,
            );
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M\x1b[<32;5;1M",
                "同格移动不重发"
            );

            // 跨格移动再次上报（col 6 → 7）
            view.on_mouse_move(
                &drag_to(gpui::point(gpui::px(65.0), gpui::px(10.0))),
                window,
                cx,
            );
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M\x1b[<32;5;1M\x1b[<32;7;1M"
            );

            view.on_mouse_up(&up(gpui::point(gpui::px(65.0), gpui::px(10.0))), window, cx);
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M\x1b[<32;5;1M\x1b[<32;7;1M\x1b[<0;7;1m",
                "release 与 press 配对上报"
            );
            assert!(!view.has_selection(), "全程无本地选区");
        });
    }

    #[gpui::test]
    fn shift_bypass_keeps_local_selection_while_reporting(cx: &mut TestAppContext) {
        use gpui::{MouseMoveEvent, MouseUpEvent};
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            enable_mouse_reporting(view, b"\x1b[?1000;1006h", &buffer);

            let shift = gpui::Modifiers {
                shift: true,
                ..Default::default()
            };
            let down = MouseDownEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: shift,
                click_count: 1,
                first_mouse: false,
            };
            let drag_to = MouseMoveEvent {
                position: gpui::point(gpui::px(45.0), gpui::px(10.0)),
                pressed_button: Some(MouseButton::Left),
                modifiers: shift,
            };
            let up = MouseUpEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(45.0), gpui::px(10.0)),
                modifiers: shift,
                click_count: 1,
            };

            view.on_mouse_down(&down, window, cx);
            view.on_mouse_move(&drag_to, window, cx);
            view.on_mouse_up(&up, window, cx);
            assert!(
                buffer.lock().unwrap().is_empty(),
                "Shift 绕过：全程零上报字节"
            );
            assert!(view.has_selection(), "Shift 绕过走本地选区");
            let text = view.state.with_term(|term| term.selection_to_string());
            assert_eq!(text.as_deref(), Some("hello"));
            assert!(view.mouse_down_reported.is_none());
        });
    }

    #[gpui::test]
    fn disabled_reporting_restores_local_selection(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseMoveEvent, MouseUpEvent};
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            enable_mouse_reporting(view, b"\x1b[?1000;1006h", &buffer);
            view.state.process_bytes(b"\x1b[?1000l\x1b[?1006l");
            buffer.lock().unwrap().clear();

            let down = |position, click_count| MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count,
                first_mouse: false,
            };
            let drag_to = |position| MouseMoveEvent {
                position,
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            };
            let up = |position| MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count: 1,
            };

            // 关闭后 down/move/up 重建本地选区，零上报字节
            view.on_mouse_down(
                &down(gpui::point(gpui::px(5.0), gpui::px(10.0)), 1),
                window,
                cx,
            );
            view.on_mouse_move(
                &drag_to(gpui::point(gpui::px(45.0), gpui::px(10.0))),
                window,
                cx,
            );
            view.on_mouse_up(&up(gpui::point(gpui::px(45.0), gpui::px(10.0))), window, cx);
            assert!(buffer.lock().unwrap().is_empty(), "关闭上报后零字节");
            assert!(view.has_selection(), "关闭后恢复本地选区");
            let text = view.state.with_term(|term| term.selection_to_string());
            assert_eq!(text.as_deref(), Some("hello"));
        });
    }

    #[gpui::test]
    fn mode_flip_mid_press_drops_release_without_dangling_flag(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseUpEvent};
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            enable_mouse_reporting(view, b"\x1b[?1000;1006h", &buffer);

            let down = MouseDownEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            };
            view.on_mouse_down(&down, window, cx);
            assert_eq!(*buffer.lock().unwrap(), b"\x1b[<0;1;1M");

            // 应用在按住期间退出鼠标模式：release 静默丢弃、无悬挂标记
            view.state.process_bytes(b"\x1b[?1000l");
            let up = MouseUpEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
            };
            view.on_mouse_up(&up, window, cx);
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M",
                "模式翻转后 release 不写字节"
            );
            assert!(view.mouse_down_reported.is_none(), "无悬挂按下标记");
            assert!(!view.has_selection(), "翻转路径不落本地选区");
        });
    }

    #[gpui::test]
    fn sgr_flip_mid_press_never_feeds_1000_only_app(cx: &mut TestAppContext) {
        // 回归钉子（2026-11-06）：按住期间应用单独退订 SGR（?1006l，1000 保留）
        // 时，release 旧实现只查 mouse_down_reported 就发 SGR 字节——违反
        // mouse_reporting_active 门控不变量。up 分支补门控后零新字节。
        use gpui::{Modifiers, MouseUpEvent};
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            enable_mouse_reporting(view, b"\x1b[?1000;1006h", &buffer);

            let down = MouseDownEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            };
            view.on_mouse_down(&down, window, cx);
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M",
                "按下上报 SGR press"
            );

            // 应用按住期间单独发 ?1006l（保留 1000）：模式仍含 CLICK 但已无 SGR
            view.state.process_bytes(b"\x1b[?1006l");
            let mode = view.state.mode();
            assert!(
                mode.contains(alacritty_terminal::term::TermMode::MOUSE_REPORT_CLICK)
                    && !mode.contains(alacritty_terminal::term::TermMode::SGR_MOUSE),
                "1006l 后应为 1000-only（CLICK 置位、SGR 清除）"
            );

            // release 被门控拦下：零新字节、无悬挂标记、无本地选区
            let up = MouseUpEvent {
                button: MouseButton::Left,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
            };
            view.on_mouse_up(&up, window, cx);
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<0;1;1M",
                "1000-only 下 release 绝不补发 SGR 字节"
            );
            assert!(view.mouse_down_reported.is_none(), "无悬挂按下标记");
            assert!(!view.has_selection(), "门控路径不落本地选区");
        });
    }

    #[gpui::test]
    fn scroll_reports_wheel_in_sgr_mode_and_falls_back_locally_when_off(cx: &mut TestAppContext) {
        use gpui::{ScrollDelta, ScrollWheelEvent, TouchPhase};
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            // 显式固定小网格并灌出回滚历史，供本地滚动断言（测试窗口首帧会
            // 按窗口尺寸重排网格，必须显式 resize，照既有 grid_point_at 测试）
            view.resize(10, 5);
            for i in 0..20 {
                view.state.process_bytes(format!("line {i}\r\n").as_bytes());
            }
            view.state.process_bytes(b"\x1b[?1000;1006h");
            view.last_content_origin = Some(gpui::Point {
                x: gpui::px(0.0),
                y: gpui::px(0.0),
            });
            view.renderer.cell_width = gpui::px(10.0);
            view.renderer.cell_height = gpui::px(20.0);
            buffer.lock().unwrap().clear();

            let wheel = |lines: f32| ScrollWheelEvent {
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                delta: ScrollDelta::Lines(gpui::point(0.0, lines)),
                modifiers: Default::default(),
                touch_phase: TouchPhase::Moved,
            };
            let display_offset =
                |view: &TerminalView| view.state.with_term(|term| term.grid().display_offset());
            assert_eq!(display_offset(view), 0);

            view.on_scroll(&wheel(1.0), window, cx);
            assert_eq!(
                *buffer.lock().unwrap(),
                b"\x1b[<64;1;1M",
                "滚轮按 64 上报真实格点"
            );
            assert_eq!(display_offset(view), 0, "上报接管时本地回滚不动");

            // 关闭上报：同事件回落本地滚动，零字节
            view.state.process_bytes(b"\x1b[?1000l\x1b[?1006l");
            buffer.lock().unwrap().clear();
            view.on_scroll(&wheel(1.0), window, cx);
            assert!(buffer.lock().unwrap().is_empty(), "关闭后滚轮零字节");
            assert_eq!(display_offset(view), 1, "关闭后滚轮走本地回滚");
        });
    }

    /// 传输期键盘接管：stdin 全部生产写点（广播/快捷命令/键入/滚轮上报）
    /// 一律静默吞；传输窗格不再收广播键入属有意收敛。gate 关闭后逐字节
    /// 恢复直写（无行为回归）。
    #[gpui::test]
    fn transfer_gate_swallows_all_stdin_write_points(cx: &mut TestAppContext) {
        use gpui::{ScrollDelta, ScrollWheelEvent, TouchPhase};
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let broadcast = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let received = broadcast.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
                .with_input_callback(move |bytes| received.lock().unwrap().push(bytes.to_vec()));
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        terminal.update_in(cx, |view, window, cx| {
            view.resize(10, 5);
            // 鼠标上报模式 + 网格度量（滚轮上报路径的前提）
            view.state.process_bytes(b"\x1b[?1000;1006h");
            view.last_content_origin = Some(gpui::Point {
                x: gpui::px(0.0),
                y: gpui::px(0.0),
            });
            view.renderer.cell_width = gpui::px(10.0);
            view.renderer.cell_height = gpui::px(20.0);

            // 开启接管（模拟 trzsz Started 事件落地）
            view.set_transfer_active(Some(TransferFlavor::Trzsz));
            buffer.lock().unwrap().clear();

            // ① 广播（write_input）
            view.write_input(b"broadcast text");
            // ② 快捷命令（send_text）
            view.send_text("ls -la\r");
            // ③ 键入（commit_input，非 Esc）
            view.commit_input(b"typed bytes", cx);
            // ④ 滚轮上报（SGR 1000+1006 已协商：走 write_input 生产写点）
            let wheel = ScrollWheelEvent {
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                delta: ScrollDelta::Lines(gpui::point(0.0, 1.0)),
                modifiers: Default::default(),
                touch_phase: TouchPhase::Moved,
            };
            view.on_scroll(&wheel, window, cx);

            assert!(
                buffer.lock().unwrap().is_empty(),
                "传输期四个写点必须全部静默吞: {:?}",
                std::str::from_utf8(&buffer.lock().unwrap())
            );
            assert!(
                broadcast.lock().unwrap().is_empty(),
                "传输期被吞的键入不得触发广播回调"
            );
            // 滚轮上报被吞后不回落本地滚动（字节已消费，非编码拒绝）
            assert_eq!(
                view.state.with_term(|term| term.grid().display_offset()),
                0,
                "gate 吞滚轮上报属「已接管」，不应再本地回滚"
            );

            // gate 关闭（Finished/Failed 事件落地）：逐字节恢复直写
            view.set_transfer_active(None);
            view.write_input(b"after");
            assert_eq!(*buffer.lock().unwrap(), b"after", "gate 关闭后恢复直写");
        });
    }

    /// 传输期 Esc 取消特判：commit_input 收到单字节 ESC 时改写为对应协议的
    /// 取消序列绕过 gate 直写，并立即解除接管（后续键入照常通过）。
    #[gpui::test]
    fn esc_during_transfer_sends_cancel_sequence_per_flavor(cx: &mut TestAppContext) {
        use std::sync::Mutex;

        for (flavor, cancel) in [
            (TransferFlavor::Trzsz, &b"\x03"[..]),
            (TransferFlavor::Zmodem, &b"\x18\x18\x18\x18\x18"[..]),
        ] {
            let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
            let recorded = buffer.clone();
            let (terminal, cx) = cx.add_window_view(|_, cx| {
                let view =
                    TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
                *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
                view
            });
            terminal.update_in(cx, |view, _window, _cx| {
                view.set_transfer_active(Some(flavor));
                view.commit_input_bytes(b"\x1b");
                assert_eq!(*buffer.lock().unwrap(), cancel, "{flavor:?} 的取消序列");
                // 取消即解除接管：后续写点不再被吞
                view.write_input(b"ok");
                assert_eq!(
                    *buffer.lock().unwrap(),
                    [cancel, b"ok".as_slice()].concat(),
                    "取消后 gate 必须已解除"
                );
            });
        }
    }

    /// 大段粘贴走后台泵（超 STDIN_INLINE_MAX 入队懒启动的泵线程）：挂写
    /// 替身把泵钉在首块 write_all 里——paste_input 仍能立即返回并继续键入
    /// （同步直写实现会在这里挂死测试），泵随后按序落地完整载荷；泵存活
    /// 期间的小块键入排队尾——单消费者 FIFO，键入不得插进粘贴中段。
    #[gpui::test]
    fn oversized_paste_pumps_in_background_and_keeps_keystroke_ordering(cx: &mut TestAppContext) {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (in_flight_tx, in_flight_rx) = flume::unbounded::<()>();
        let released = Arc::new(AtomicBool::new(false));
        let release = released.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(HangingWriter {
                record: recorded,
                first_in_flight: in_flight_tx,
                released,
                armed: std::sync::atomic::AtomicBool::new(true),
            });
            view
        });
        // 载荷跨多个泵块（8KiB = 4×2KiB）
        let payload: Vec<u8> = (0..8 * 1024).map(|i| b'A' + (i % 26) as u8).collect();
        terminal.update_in(cx, |view, _window, _cx| {
            view.paste_input(&payload);
            // 首块挂在泵线程的 write_all 里，主线程不被拖住：这里能继续
            // 键入即「主线程只入队」的直接证明（同步直写会冻住本 update）
            view.commit_input_bytes(b"B");
        });
        // paste_input 已返回而首块尚未落地 = 写出不在主线程
        in_flight_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("首块应在泵线程进入 write 并挂住");
        release.store(true, AtomicOrdering::SeqCst);
        let mut expected = payload;
        expected.push(b'B');
        wait_for(std::time::Duration::from_secs(5), || {
            buffer.lock().unwrap().len() >= expected.len()
        });
        assert_eq!(
            *buffer.lock().unwrap(),
            expected,
            "粘贴与键入必须按序完整落地，键入不得插进粘贴中段"
        );
    }

    /// gate 泵出复核（入队后才开启的传输）：首块已出队写入中允许落地，
    /// 队列里剩余的粘贴块必须在泵出时刻被 gate 丢弃——已入队的粘贴不得
    /// 污染传输协议流。
    #[gpui::test]
    fn paste_enqueued_before_transfer_never_pollutes_protocol_stream(cx: &mut TestAppContext) {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (in_flight_tx, in_flight_rx) = flume::unbounded::<()>();
        let released = Arc::new(AtomicBool::new(false));
        let release = released.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(HangingWriter {
                record: recorded,
                first_in_flight: in_flight_tx,
                released,
                armed: std::sync::atomic::AtomicBool::new(true),
            });
            view
        });
        let payload: Vec<u8> = vec![b'P'; 8 * 1024];
        terminal.update_in(cx, |view, _window, _cx| {
            view.paste_input(&payload);
        });
        // 等首块真正进入泵线程的 write（挂住）：之后的操作与它在 fd 上的
        // 先后序即确定
        in_flight_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("首块应在泵线程进入 write 并挂住");
        terminal.update_in(cx, |view, _window, _cx| {
            view.set_transfer_active(Some(TransferFlavor::Trzsz));
        });
        release.store(true, AtomicOrdering::SeqCst);
        wait_for(std::time::Duration::from_secs(5), || {
            buffer.lock().unwrap().len() >= super::STDIN_INLINE_MAX
        });
        // 稳态窗口：剩余块若未被丢弃早已落地（替身写入瞬时完成）
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(
            *buffer.lock().unwrap(),
            &payload[..super::STDIN_INLINE_MAX],
            "仅入队时已在途的首块可落地，其余块必须在泵出时刻被 gate 丢弃"
        );
    }

    /// 取消优先（泵被大粘贴占住时按 Esc）：取消序列走取消通道优先投递，
    /// 落在首块之后、剩余粘贴块之前——不得被粘贴洪流压住。若取消误走
    /// stdin 锁直写，本测试会死锁（泵挂写期间持有该锁）= 用例失败。
    #[gpui::test]
    fn cancel_sequence_jumps_ahead_of_queued_paste(cx: &mut TestAppContext) {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (in_flight_tx, in_flight_rx) = flume::unbounded::<()>();
        let released = Arc::new(AtomicBool::new(false));
        let release = released.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(HangingWriter {
                record: recorded,
                first_in_flight: in_flight_tx,
                released,
                armed: std::sync::atomic::AtomicBool::new(true),
            });
            view
        });
        let payload: Vec<u8> = vec![b'Q'; 8 * 1024];
        terminal.update_in(cx, |view, _window, _cx| {
            view.paste_input(&payload);
        });
        in_flight_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("首块应在泵线程进入 write 并挂住");
        terminal.update_in(cx, |view, _window, _cx| {
            // 传输中（Started 已落地）按 Esc 取消：取序列优先投递并关 gate
            view.set_transfer_active(Some(TransferFlavor::Trzsz));
            view.commit_input_bytes(b"\x1b");
        });
        release.store(true, AtomicOrdering::SeqCst);
        // 取消关掉 gate：剩余粘贴块（gate 已 None）照常按序落地
        let mut expected = payload[..super::STDIN_INLINE_MAX].to_vec();
        expected.push(0x03);
        expected.extend_from_slice(&payload[super::STDIN_INLINE_MAX..]);
        wait_for(std::time::Duration::from_secs(5), || {
            buffer.lock().unwrap().len() >= expected.len()
        });
        assert_eq!(
            *buffer.lock().unwrap(),
            expected,
            "取消序列必须插在首块与剩余粘贴块之间（优先于队列尾）"
        );
    }

    #[gpui::test]
    fn right_click_stays_local_menu_while_reporting(cx: &mut TestAppContext) {
        use super::TerminalMenuRequested;
        use gpui::Modifiers;
        use std::sync::Mutex;

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        let menus = Arc::new(AtomicUsize::new(0));
        let count = menus.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&terminal, move |_, _: &TerminalMenuRequested, _| {
                count.fetch_add(1, Ordering::SeqCst);
            })
        });
        terminal.update_in(cx, |view, window, cx| {
            enable_mouse_reporting(view, b"\x1b[?1000;1006h", &buffer);

            let right_down = MouseDownEvent {
                button: MouseButton::Right,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            };
            view.on_right_click(&right_down, window, cx);

            // Ctrl+右键 = macOS 合成右键（Ctrl+左键被 AppKit 路由成
            // rightMouseDown:）。未命中 URL 的空白格：回落本地菜单，不直开。
            let ctrl_right_down = MouseDownEvent {
                button: MouseButton::Right,
                position: gpui::point(gpui::px(5.0), gpui::px(10.0)),
                modifiers: Modifiers {
                    control: true,
                    ..Modifiers::default()
                },
                click_count: 1,
                first_mouse: false,
            };
            view.on_right_click(&ctrl_right_down, window, cx);
        });
        // GPUI 事件经 effect flush 送达订阅者，先跑空任务队列再断言
        cx.run_until_parked();
        terminal.read_with(cx, |view, _| {
            assert_eq!(menus.load(Ordering::SeqCst), 2, "两次右键都发本地菜单请求");
            assert!(!view.has_selection(), "右键不建选区");
        });
        assert!(
            buffer.lock().unwrap().is_empty(),
            "右键不上报字节（既定决策）"
        );
    }

    /// 提示符跳转（OSC 133）：Alt+Shift+Up/Down 键绑定与直调同效；
    /// 额外修饰键不触发（精确匹配口径）。视口位置经 display_offset 断言。
    #[gpui::test]
    fn prompt_jump_shortcuts_scroll_between_marks(cx: &mut TestAppContext) {
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, window, cx| {
            // 两条提示符标记：测试窗口会在首帧布局后 resize（默认窗口下
            // 可远大于配置 24 行），行数按实际网格取，确保首标记滚进历史。
            terminal.state.process_bytes(b"\x1b]133;A\x07");
            let output_lines = terminal.state.with_term(|term| term.grid().screen_lines()) + 8;
            for line in 0..output_lines {
                terminal
                    .state
                    .process_bytes(format!("row-{line}\r\n").as_bytes());
            }
            terminal.state.process_bytes(b"\x1b]133;A\x07");
            assert_eq!(
                terminal
                    .state
                    .with_term(|term| term.grid().display_offset()),
                0,
                "新输出后视口应钉在底部"
            );

            // Alt+Shift+Up → 上一条提示符（视口离开底部）
            press_key(terminal, "alt-shift-up", window, cx);
            let up_offset = terminal
                .state
                .with_term(|term| term.grid().display_offset());
            assert!(up_offset > 0, "Alt+Shift+Up 应滚回上一提示符");

            // Alt+Shift+Down → 下一条提示符（滚回底部）
            press_key(terminal, "alt-shift-down", window, cx);
            let down_offset = terminal
                .state
                .with_term(|term| term.grid().display_offset());
            assert!(down_offset < up_offset, "Alt+Shift+Down 应回到底部");

            // 带额外修饰键不触发（也不透传 PTY，视口不动）
            press_key(terminal, "ctrl-alt-shift-up", window, cx);
            assert_eq!(
                terminal
                    .state
                    .with_term(|term| term.grid().display_offset()),
                down_offset,
                "额外修饰键不触发跳转"
            );
        });
    }

    /// cwd 继承判别：本地会话记录并经视图暴露（OSC 7 percent 解码口径）；
    /// SSH 会话即便远端 shell 上报 OSC 7，`TerminalView::cwd` 也恒 None
    ///（远端路径不能喂本地 spawn，TODO 留给 laterterm-ssh）。
    #[gpui::test]
    fn cwd_reported_only_for_local_backend(cx: &mut TestAppContext) {
        // 本地会话：OSC 7 → 视图 cwd（含 percent 解码的中文与空格路径）
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, _, _| {
            assert!(terminal.cwd().is_none(), "未上报时 cwd 为 None");
            terminal.state.process_bytes(
                "\x1b]7;file://myhost/home/u/%E4%B8%AD%E6%96%87%20dir\x07".as_bytes(),
            );
            assert_eq!(
                terminal.cwd().as_deref(),
                Some("/home/u/中文 dir"),
                "本地会话 cwd 应记录解码后的路径"
            );
        });

        // SSH 会话：状态层照单记录，视图层按后端门控不暴露
        let (remote, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(SshSession), TerminalConfig::default(), cx)
        });
        remote.update_in(cx, |terminal, _, _| {
            terminal.state.process_bytes(b"\x1b]7;file:///srv/www\x07");
            assert!(terminal.cwd().is_none(), "SSH 会话不对外暴露 cwd");
        });
    }

    /// URL 解析优先级（OSC 8 项）：显式超链接优先于文本自动检测，无
    /// 超链接时回落自动检测。三条入口共用 resolve_url_at，此处钉其口径。
    #[gpui::test]
    fn url_resolution_prefers_osc8_hyperlink_then_falls_back(cx: &mut TestAppContext) {
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, _, _| {
            // 第一行：OSC 8 段「click」（列 0-4，展示文本无 URL 特征）+
            // 空格（列 5）+ 纯文本 URL（列 6 起，无 OSC 8 包裹）
            terminal.state.process_bytes(
                b"\x1b]8;;https://hyper.example\x1b\\click\x1b]8;;\x1b\\ https://text.example",
            );
            // 段内：展示文本不是 URL 形态 → 仅超链接命中
            assert_eq!(
                terminal.resolve_url_at(0, 0).as_deref(),
                Some("https://hyper.example"),
                "OSC 8 段内优先返回声明 URI"
            );
            assert_eq!(
                terminal.resolve_url_at(0, 4).as_deref(),
                Some("https://hyper.example"),
                "段内任意列命中同一段"
            );
            // 段外：纯文本 URL → 回落文本自动检测
            assert_eq!(
                terminal.resolve_url_at(0, 8).as_deref(),
                Some("https://text.example"),
                "段外回落文本自动检测"
            );
            assert_eq!(terminal.resolve_url_at(0, 5), None, "空格列两者皆不命中");

            // 第二行（并存优先级）：URL 样文本「https://fake.example」被
            // OSC 8 包住但声明 URI 不同 → 超链接胜出（文本检测返回 fake，
            // resolve 返回 real——分层由 state 层测试钉，此处钉 view 取用序）
            terminal.state.process_bytes(
                b"\r\n\x1b]8;;https://real.example\x07https://fake.example\x1b]8;;\x07",
            );
            assert_eq!(
                terminal.resolve_url_at(1, 0).as_deref(),
                Some("https://real.example"),
                "并存时超链接声明优先"
            );
        });
    }

    /// 通知文本助手：AppleScript 转义（\ 与 "）、截断与换行拍平。
    /// PowerShell 分支的 ' 翻倍在 send_desktop_notification 内联，
    /// 同一转义口径由本测试钉 AppleScript 侧的顺序敏感性。
    #[test]
    fn notification_text_helpers_escape_and_truncate() {
        use super::{escape_applescript_string, truncate_notification_text};
        // \ → \\ 与 " → \"，且反斜杠先转义（顺序反了会产生歧义序列）
        assert_eq!(escape_applescript_string("a\"b\\c"), "a\\\"b\\\\c");
        assert_eq!(escape_applescript_string("plain"), "plain");
        // 截断 + 换行拍平（桌面通知单行短文案口径）
        assert_eq!(truncate_notification_text("中文"), "中文");
        assert_eq!(truncate_notification_text("a\nb\rc"), "a b c");
        assert_eq!(
            truncate_notification_text(&"x".repeat(200)),
            "x".repeat(128),
            "超长正文截到 128 字符"
        );
    }

    /// 计数三分支 + 非法正则红字替代（纯函数，无需 GPUI 上下文）。
    #[test]
    fn search_counter_text_branches() {
        use super::SearchState;

        let base = SearchState {
            query: String::new(),
            matches: Vec::new(),
            current: 0,
            case_sensitive: false,
            regex: false,
            whole_word: false,
            regex_error: None,
            search_pending: false,
        };
        // 分支一：空查询
        assert_eq!(super::search_counter_text(&base), "0/0");
        // 分支二：有查询但无命中
        let mut no_match = base.clone();
        no_match.query = "zzz".into();
        assert_eq!(super::search_counter_text(&no_match), "无命中");
        // 分支三：n/m（current 循环移动后计数跟随）
        let mut hits = base.clone();
        hits.query = "ab".into();
        hits.matches = vec![
            crate::terminal::SearchMatch {
                line: 0,
                column: 0,
                len: 2
            };
            3
        ];
        hits.current = 2;
        assert_eq!(super::search_counter_text(&hits), "3/3");
        // 非法正则：红字「正则无效：<msg>」替代计数槽位
        let mut invalid = hits;
        invalid.regex_error = Some("(unclosed".into());
        assert_eq!(super::search_counter_text(&invalid), "正则无效：(unclosed");
    }

    #[gpui::test]
    fn search_alt_r_w_toggles_are_mutually_exclusive(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.state.process_bytes(b"xab ab\n");
            terminal.open_search(cx);
            terminal.replace_text_in_range(None, "ab", window, cx);
            assert!(
                terminal.search.as_ref().unwrap().search_pending,
                "输入后挂起 150ms 防抖"
            );
            // Alt+R 开正则：开关切换即时发起扫描（唯一绕过防抖路径），
            // 结果经后台写回（下方 run_until_parked 后断言）
            press_key(terminal, "alt-r", window, cx);
            {
                let search = terminal.search.as_ref().unwrap();
                assert!(search.regex, "Alt+R 开启正则");
                assert!(!search.search_pending, "开关切换即时消费挂起");
            }
            // 互斥：正则开启时 Alt+W 无效（W 钮置灰同语义）
            press_key(terminal, "alt-w", window, cx);
            assert!(
                !terminal.search.as_ref().unwrap().whole_word,
                "正则开启时 Alt+W 无效"
            );
        });
        cx.run_until_parked();
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(
                terminal.search.as_ref().unwrap().matches.len(),
                2,
                "正则搜索生效（xab/ab 各一处）"
            );
        });
        terminal.update_in(cx, |terminal, window, cx| {
            // 关正则后 Alt+W 生效；全字口径下 xab 的 ab 被排除
            press_key(terminal, "alt-r", window, cx);
            assert!(!terminal.search.as_ref().unwrap().regex);
            press_key(terminal, "alt-w", window, cx);
            assert!(terminal.search.as_ref().unwrap().whole_word);
        });
        cx.run_until_parked();
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(
                terminal.search.as_ref().unwrap().matches.len(),
                1,
                "全字排除 xab 中的 ab"
            );
        });
    }

    #[gpui::test]
    fn search_invalid_regex_keeps_previous_matches(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.state.process_bytes(b"ab ab\n");
            terminal.open_search(cx);
            terminal.replace_text_in_range(None, "ab", window, cx);
            press_key(terminal, "alt-r", window, cx);
            assert!(terminal.search.as_ref().unwrap().regex_error.is_none());
        });
        // 首次正则扫描写回
        cx.run_until_parked();
        terminal.update_in(cx, |terminal, window, cx| {
            // 追加 "(" 使正则非法（查询 "ab("），Enter 在防抖窗口内提交
            terminal.replace_text_in_range(None, "(", window, cx);
            assert!(terminal.search.as_ref().unwrap().search_pending);
            press_key(terminal, "enter", window, cx);
            // Enter 已消费挂起（结果经后台写回，同步可见的只有挂起态翻转）
            assert!(!terminal.search.as_ref().unwrap().search_pending);
        });
        cx.run_until_parked();
        terminal.update_in(cx, |terminal, window, cx| {
            {
                let search = terminal.search.as_ref().unwrap();
                assert!(search.regex_error.is_some(), "非法正则内联报错");
                assert_eq!(search.matches.len(), 2, "保留上次有效结果");
                assert_eq!(
                    super::search_counter_text(search),
                    format!("正则无效：{}", search.regex_error.as_ref().unwrap()),
                    "计数槽位换红字错误文案"
                );
            }

            // 修正查询（退格弹出括号）后 Enter 再次提交：报错清除
            terminal.search_backspace(cx);
            press_key(terminal, "enter", window, cx);
        });
        cx.run_until_parked();
        terminal.read_with(cx, |terminal, _| {
            let search = terminal.search.as_ref().unwrap();
            assert!(search.regex_error.is_none(), "合法正则刷新后清除报错");
            assert_eq!(search.matches.len(), 2);
        });
    }

    #[gpui::test]
    fn search_bar_button_actions_never_create_selection(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.state.process_bytes(b"ab ab\n");
            terminal.open_search(cx);
            terminal.replace_text_in_range(None, "ab", window, cx);
            // 按钮动作链直驱（on_right_click 直调先例同口径）；真正的
            // stop_propagation 挂在 search_bar_button 的 on_mouse_down 注册里，
            // 处理器本体只改搜索态，绝不触碰 selection / PTY。
            terminal.toggle_search_case(cx); // Aa
            terminal.toggle_search_regex(cx); // .*
            terminal.toggle_search_whole_word(cx); // W（正则开启 → 无动作）
            terminal.toggle_search_regex(cx); // .* 关
            terminal.toggle_search_whole_word(cx); // W 开
            terminal.search_select_prev(cx); // ▲
            terminal.search_select_next(cx); // ▼
            assert!(!terminal.has_selection(), "搜索栏按钮点击不建选区");
            let search = terminal.search.as_ref().unwrap();
            assert!(search.case_sensitive, "Aa 动作生效");
            assert!(search.whole_word, "W 动作生效（正则已关）");
            assert!(!search.regex, ".* 开关往返复原");
        });
    }

    #[gpui::test]
    fn search_enter_flushes_pending_and_jumps_without_pending(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.state.process_bytes(b"ab ab ab\n");
            terminal.open_search(cx);
            terminal.replace_text_in_range(None, "ab", window, cx);
            assert!(terminal.search.as_ref().unwrap().search_pending);
        });
        // 防抖到期：假时钟推进 150ms 后挂起任务执行（先例 scroll 防抖测试）
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        terminal.update_in(cx, |terminal, window, cx| {
            let search = terminal.search.as_ref().unwrap();
            assert!(!search.search_pending, "防抖到期已执行");
            assert_eq!(search.matches.len(), 3);
            assert_eq!(search.current, 0, "防抖刷新落首命中");
            // 分支一（无挂起）：Enter 维持历史行为——在既有 matches 上循环跳转
            press_key(terminal, "enter", window, cx);
            assert_eq!(
                terminal.search.as_ref().unwrap().current,
                1,
                "无挂起 Enter=跳下一命中"
            );
            press_key(terminal, "enter", window, cx);
            assert_eq!(terminal.search.as_ref().unwrap().current, 2);
            assert_eq!(
                terminal.search.as_ref().unwrap().matches.len(),
                3,
                "跳转不重算 matches"
            );

            // 分支二（有挂起）：改查询后 150ms 内按 Enter → 消费挂起并发起
            // 新扫描（后台化；结果经下方 run_until_parked 写回）
            terminal.replace_text_in_range(None, "a", window, cx);
            assert!(terminal.search.as_ref().unwrap().search_pending);
            press_key(terminal, "enter", window, cx);
            assert!(
                !terminal.search.as_ref().unwrap().search_pending,
                "Enter 同步消费挂起"
            );
        });
        cx.run_until_parked();
        terminal.update(cx, |terminal, _| {
            let search = terminal.search.as_ref().unwrap();
            assert_eq!(search.query, "aba");
            assert!(search.matches.is_empty(), "flush 按新查询重算");
            assert_eq!(search.current, 0, "flush 落首命中");
        });
        // Enter 消费挂起后，原防抖任务醒来必须直接丢弃（不复活旧结果）
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        terminal.update(cx, |terminal, _| {
            let search = terminal.search.as_ref().unwrap();
            assert!(!search.search_pending);
            assert!(search.matches.is_empty(), "迟到的防抖任务不得复活旧结果");
        });
    }

    /// Shift+Enter 在挂起消费时记录补跳诉求：写回落首命中后 wrap 到末条
    /// （同步版「先出结果再上移」的后台化两步，终态一致）。
    #[gpui::test]
    fn shift_enter_flush_applies_prev_after_write_back(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.state.process_bytes(b"ab ab ab\n");
            terminal.open_search(cx);
            terminal.replace_text_in_range(None, "ab", window, cx);
            assert!(terminal.search.as_ref().unwrap().search_pending);
            // Shift+Enter：消费挂起并发起扫描，记补跳诉求（同步可见的只有挂起态翻转）
            press_key(terminal, "shift-enter", window, cx);
            assert!(!terminal.search.as_ref().unwrap().search_pending);
        });
        cx.run_until_parked();
        terminal.read_with(cx, |terminal, _| {
            let search = terminal.search.as_ref().unwrap();
            assert_eq!(search.matches.len(), 3, "flush 按新查询重算");
            assert_eq!(search.current, 2, "补跳诉求：落首命中后 wrap 到末条");
        });
    }

    /// 世代门禁：在飞扫描期间关闭搜索（close_search bump 世代作废）再
    /// 重新打开，完成后旧会话结果不得写进新搜索态——防旧命中复活。
    #[gpui::test]
    fn stale_search_completion_does_not_write_back(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.state.process_bytes(b"ab ab\n");
            terminal.open_search(cx);
            terminal.replace_text_in_range(None, "ab", window, cx);
            assert!(terminal.search.as_ref().unwrap().search_pending);
            // Enter 消费挂起并发起后台扫描
            press_key(terminal, "enter", window, cx);
            assert!(terminal.search_inflight, "扫描在飞");
        });
        // 在飞期间关闭搜索（bump 世代作废）再重新打开。重开本会回填上次
        // 查询词并重扫（reopen_search_restores_last_query_and_rescans 专测），
        // 此处显式清空存档，专测「旧会话在飞结果不写进新态」的世代门禁。
        terminal.update_in(cx, |terminal, window, cx| {
            press_key(terminal, "escape", window, cx);
            assert!(terminal.search.is_none());
            terminal.search_last_query.clear();
            terminal.open_search(cx);
            assert_eq!(terminal.search.as_ref().unwrap().query, "");
        });
        cx.run_until_parked();
        terminal.read_with(cx, |terminal, _| {
            let search = terminal.search.as_ref().unwrap();
            assert!(search.matches.is_empty(), "旧会话扫描结果不得写进新搜索态");
            assert!(!terminal.search_inflight, "在飞标记已释放");
        });
    }

    /// 重开搜索回填上次查询词并立即扫描：toggle 二次按下关闭（查询词经
    /// close_search 存档），再次按下重开即见上次命中，无需重敲。
    #[gpui::test]
    fn reopen_search_restores_last_query_and_rescans(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.state.process_bytes(b"ab ab\n");
            terminal.open_search(cx);
            terminal.replace_text_in_range(None, "ab", window, cx);
            // Enter 消费挂起并发起扫描
            press_key(terminal, "enter", window, cx);
        });
        cx.run_until_parked();
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.search.as_ref().unwrap().matches.len(), 2);
        });
        // 二次按下关闭 → 三次按下重开：查询词回填且重开即扫描
        terminal.update(cx, |terminal, cx| {
            terminal.toggle_search(cx);
            assert!(terminal.search.is_none(), "二次按下关闭搜索");
            terminal.toggle_search(cx);
            assert_eq!(
                terminal.search.as_ref().unwrap().query,
                "ab",
                "重开回填上次查询词"
            );
        });
        cx.run_until_parked();
        terminal.read_with(cx, |terminal, _| {
            let search = terminal.search.as_ref().unwrap();
            assert_eq!(search.matches.len(), 2, "重开即见上次命中");
        });
    }

    /// blink 停摆门控（纯函数）：启用闪烁且 >1500ms 未渲染 → 冻结；阈值
    /// 边界（恰 1500ms）不冻结；禁用闪烁不受门控。
    #[test]
    fn blink_frozen_gates_only_when_enabled_and_idle() {
        use super::blink_frozen;
        assert!(!blink_frozen(true, 1_000, 1_000 + 1_499));
        assert!(!blink_frozen(true, 1_000, 1_000 + 1_500), "阈值边界不冻结");
        assert!(blink_frozen(true, 1_000, 1_000 + 1_501));
        assert!(blink_frozen(true, 0, 10_000));
        assert!(!blink_frozen(false, 0, 10_000), "关闭闪烁不受门控");
    }

    /// 绘制停摆判定（纯函数）：与 blink_frozen 同阈值、同原始判据
    /// `now - last_paint > BLINK_IDLE_GATE_MS`，但不受 cursor_blink 开关
    /// 门控——关闭闪烁的隐藏页签仍须被 PTY 泵跳过 notify/refresh。
    #[test]
    fn paint_idle_ignores_blink_switch() {
        use super::paint_idle;
        assert!(!paint_idle(1_000, 1_000 + 1_499));
        assert!(!paint_idle(1_000, 1_000 + 1_500), "阈值边界不判停摆");
        assert!(paint_idle(1_000, 1_000 + 1_501));
        assert!(paint_idle(0, 10_000));
        // 与 blink_frozen 的关键分叉：blink_frozen(false, 0, 10_000) == false
        // （闪烁关闭永不冻结），paint_idle 同参数必须 == true（泵门控与闪烁
        // 设置无关）。若有人把 paint_idle 改成复用 blink_frozen，此断言即挂。
        assert!(paint_idle(0, 10_000));
        assert!(!super::blink_frozen(false, 0, 10_000));
    }

    /// PTY 泵停摆门控回归：隐藏窗格（last_paint 长期未刷新 → paint_idle）
    /// 下，ingest 必须照常驱动旁路 UI——输出观察回调（workspace 侧挂工作流
    /// tap，事件经通道回 workspace 级 pump_flow_events 消费）在 ingest 内部
    /// 同步下发，不经过泵自身的 notify/refresh；同时网格版本照常推进并与已
    /// 渲染版本拉开差值，作为 sync_task 200ms 对账兜底 notify 的前置条件。
    #[gpui::test]
    fn ingest_under_paint_idle_still_drives_output_callback_and_epoch(cx: &mut TestAppContext) {
        const HIDDEN_OUTPUT: &[u8] = b"hidden tab output\r\n";
        let seen = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&seen);
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
                .with_output_callback(move |bytes| {
                    observed.fetch_add(bytes.len(), Ordering::Relaxed);
                })
        });
        terminal.update_in(cx, |view, _window, _cx| {
            // 模拟隐藏页签：从未渲染（last_paint 停在初值 0），停摆判定命中。
            view.last_paint = 0;
            assert!(
                super::paint_idle(view.last_paint, super::now_millis()),
                "前置条件：last_paint 过期应判绘制停摆"
            );
            let rendered_before = view.rendered_epoch;
            view.ingest_output(HIDDEN_OUTPUT);
            assert_eq!(
                seen.load(Ordering::Relaxed),
                HIDDEN_OUTPUT.len(),
                "停摆期 ingest 仍须下发输出回调（旁路 UI 不受泵门控影响）"
            );
            assert_ne!(
                view.state.data_epoch(),
                rendered_before,
                "停摆期网格版本仍须推进（ingest 无条件，见泵处注记）"
            );
            assert_ne!(
                view.state.data_epoch(),
                view.rendered_epoch,
                "数据与已渲染版本应存在差值：sync_task 200ms 对账据此兜底补 notify"
            );
        });
    }

    /// 兜底色板钉值：与地基线 laterterm-ui `palette_tests::
    /// tokyo_night_palette_pinned` 锁定的 Tokyo Night 值逐一对应
    /// （该测试改动需同步 fallback_ui_palette 的字面值，反之亦然）。
    #[test]
    fn fallback_ui_palette_pins_foundation_values() {
        use gpui::Hsla;
        let ui = super::fallback_ui_palette();
        assert_eq!(ui.base_bg, Hsla::from(gpui::rgb(0x0E0E14)));
        assert_eq!(ui.terminal_bg, Hsla::from(gpui::rgb(0x1A1B26)));
        assert_eq!(ui.panel_bg, Hsla::from(gpui::rgb(0x222432)));
        assert_eq!(ui.card_bg, Hsla::from(gpui::rgb(0x2B2C3E)));
        assert_eq!(ui.hover_bg, Hsla::from(gpui::rgb(0x33354A)));
        assert_eq!(ui.selected_bg, Hsla::from(gpui::rgb(0x354161)));
        assert_eq!(ui.border, Hsla::from(gpui::rgb(0x1A1D29)));
        assert_eq!(ui.border_strong, Hsla::from(gpui::rgb(0x59628E)));
        assert_eq!(ui.text, Hsla::from(gpui::rgb(0xC0CAF5)));
        assert_eq!(ui.text_secondary, Hsla::from(gpui::rgb(0x888CA0)));
        assert_eq!(ui.text_muted, Hsla::from(gpui::rgb(0x414868)));
        assert_eq!(ui.accent, Hsla::from(gpui::rgb(0x7AA2F7)));
        assert_eq!(ui.danger, Hsla::from(gpui::rgb(0xF7768E)));
        assert_eq!(ui.success, Hsla::from(gpui::rgb(0x9ECE6A)));
        assert_eq!(ui.hover_tint, Hsla::from(gpui::rgba(0xA9B1D61F)));
        assert_eq!(
            ui.overlay_scrim,
            Hsla::from(gpui::rgb(0x161720)).opacity(0.96)
        );
    }

    #[gpui::test]
    fn committed_keyboard_and_ime_input_share_one_callback(cx: &mut TestAppContext) {
        let input = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
        let received = input.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
                .with_input_callback(move |bytes| received.lock().unwrap().push(bytes.to_vec()))
        });
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            terminal.on_key_down(
                &gpui::KeyDownEvent {
                    keystroke: gpui::Keystroke::parse("enter").unwrap(),
                    is_held: false,
                },
                window,
                cx,
            );
            terminal.on_key_down(
                &gpui::KeyDownEvent {
                    keystroke: gpui::Keystroke::parse("a").unwrap(),
                    is_held: false,
                },
                window,
                cx,
            );
            assert_eq!(input.lock().unwrap().len(), 1, "普通按键等待文本提交");
            terminal.replace_text_in_range(None, "a", window, cx);
            terminal.replace_and_mark_text_in_range(None, "zhong", None, window, cx);
            assert_eq!(input.lock().unwrap().len(), 2, "预编辑不能广播");
            terminal.replace_text_in_range(None, "中文", window, cx);
            assert!(terminal.marked_text.is_empty());

            // 广播目标入口不可再次广播；搜索态只改本地查询。
            terminal.write_input(b"remote broadcast");
            terminal.open_search(cx);
            terminal.replace_text_in_range(None, "query", window, cx);
            terminal.on_key_down(
                &gpui::KeyDownEvent {
                    keystroke: gpui::Keystroke::parse("ctrl-c").unwrap(),
                    is_held: false,
                },
                window,
                cx,
            );
        });
        assert_eq!(
            *input.lock().unwrap(),
            vec![b"\r".to_vec(), b"a".to_vec(), "中文".as_bytes().to_vec()],
            "控制键、ASCII 与 IME 提交各广播一次"
        );
    }

    #[gpui::test]
    fn input_callback_runs_outside_writer_lock_and_respects_key_handler(cx: &mut TestAppContext) {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let terminal =
                TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            let writer = terminal.stdin_writer.clone();
            terminal
                .with_key_handler(|event| event.keystroke.key == "escape")
                .with_input_callback(move |_| {
                    assert!(writer.try_lock().is_some(), "回调前必须释放本端写锁");
                    observed.fetch_add(1, Ordering::SeqCst);
                })
        });
        terminal.update_in(cx, |terminal, window, cx| {
            for key in ["escape", "enter"] {
                terminal.on_key_down(
                    &gpui::KeyDownEvent {
                        keystroke: gpui::Keystroke::parse(key).unwrap(),
                        is_held: false,
                    },
                    window,
                    cx,
                );
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1, "拦截的按键不广播");
    }

    #[gpui::test]
    fn input_callback_ignores_write_and_flush_failures(cx: &mut TestAppContext) {
        struct FailingWriter {
            fail_on_flush: bool,
        }
        impl std::io::Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.fail_on_flush {
                    Ok(bytes.len())
                } else {
                    Err(std::io::ErrorKind::BrokenPipe.into())
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
                .with_input_callback(move |_| {
                    observed.fetch_add(1, Ordering::SeqCst);
                })
        });
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            for fail_on_flush in [false, true] {
                *terminal.stdin_writer.lock() = Box::new(FailingWriter { fail_on_flush });
                terminal.on_key_down(
                    &gpui::KeyDownEvent {
                        keystroke: gpui::Keystroke::parse("enter").unwrap(),
                        is_held: false,
                    },
                    window,
                    cx,
                );
                terminal.replace_text_in_range(None, "中文", window, cx);
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 0, "失败输入不广播");
    }

    // ───────────── 命令行采集（历史面板数据源，见 crate::cmdline） ─────────────

    /// 带预置输出的会话替身：读线程读到 `0` 里的全部字节后即 EOF。
    struct PresetOutputSession(Vec<u8>);
    impl TerminalSession for PresetOutputSession {
        fn backend(&self) -> BackendKind {
            BackendKind::Local
        }
        fn title(&self) -> String {
            String::new()
        }
        fn take_streams(&self) -> std::io::Result<SessionStreams> {
            Ok(SessionStreams {
                reader: Box::new(std::io::Cursor::new(self.0.clone())),
                writer: Box::new(std::io::sink()),
            })
        }
        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn kill(&self) {}
    }

    type CapturedCommands = Vec<super::CapturedCommand>;

    /// 采集回调收集端：返回（共享收集向量，可直接挂到 builder 的回调）。
    fn command_recorder() -> (
        Arc<std::sync::Mutex<CapturedCommands>>,
        impl Fn(super::CapturedCommand) + Send + Sync + 'static,
    ) {
        let captured: Arc<std::sync::Mutex<CapturedCommands>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = captured.clone();
        (captured, move |command| sink.lock().unwrap().push(command))
    }

    fn captured_command(text: &str, prompt: &str, alt_screen: bool) -> super::CapturedCommand {
        super::CapturedCommand {
            text: text.to_owned(),
            prompt: prompt.to_owned(),
            alt_screen,
        }
    }

    /// 带采集回调的测试终端。
    fn capturing_terminal(
        cx: &mut TestAppContext,
        config: TerminalConfig,
    ) -> (
        gpui::Entity<TerminalView>,
        &mut gpui::VisualTestContext,
        Arc<std::sync::Mutex<CapturedCommands>>,
    ) {
        let (captured, record) = command_recorder();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), config, cx).with_command_callback(record)
        });
        (terminal, cx, captured)
    }

    /// 模拟「键入文本并看到回显」：键入只写 PTY 不改网格，回显必须整段喂入
    /// （只喂增量会得到错误的提示符前缀——真实 shell 对每个键都回显）。
    fn type_echoed(
        terminal: &mut TerminalView,
        typed: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<TerminalView>,
    ) {
        use gpui::EntityInputHandler;
        terminal.replace_text_in_range(None, typed, window, cx);
        terminal.state.process_bytes(typed.as_bytes());
    }

    /// 真实网格的 (列数, 行数, 总行数)。测试窗口在 `add_window_view` 的首帧
    /// 布局就把网格量成窗口尺寸（canvas 直连 Term::resize，`dimensions()` 会
    /// 滞后），需要固定尺寸的用例先显式 `resize` 并在同一個 update 内完成。
    fn grid_size(terminal: &TerminalView) -> (usize, usize, usize) {
        terminal.state.with_term(|term| {
            (
                term.columns(),
                term.screen_lines(),
                term.grid().total_lines(),
            )
        })
    }

    /// 光标的 (行, 列)。
    fn cursor_point(terminal: &TerminalView) -> (i32, usize) {
        terminal.state.with_term(|term| {
            (
                term.grid().cursor.point.line.0,
                term.grid().cursor.point.column.0,
            )
        })
    }

    fn row_text(row: &super::CmdlineRow) -> String {
        row.cells.iter().map(|&(_, ch)| ch).collect()
    }

    /// (a) 光标停在行尾时命令文本取自「提示符末列到光标」的回显，提示符原文随参下发。
    #[gpui::test]
    fn command_capture_reads_echo_between_prompt_and_cursor(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            terminal.state.process_bytes(b"$ ");
            // 首键 `a`：只写 PTY，不改网格
            terminal.replace_text_in_range(None, "a", window, cx);
            assert_eq!(cursor_point(terminal), (0, 2), "键入本身不移动光标");
            // 回显完整命令
            terminal.state.process_bytes(b"ls -la");
            assert_eq!(cursor_point(terminal), (0, 8), "回显后光标停在命令末尾");
            press_key(terminal, "enter", window, cx);
        });
        assert_eq!(
            *captured.lock().unwrap(),
            vec![captured_command("ls -la", "$ ", false)]
        );
    }

    /// 采集挂在 pty_write 成功之后、既有广播回调之前；广播字节逐字节不变。
    #[gpui::test]
    fn command_capture_runs_before_broadcast_without_changing_it(cx: &mut TestAppContext) {
        use std::sync::Mutex;

        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let commands = log.clone();
        let inputs = log.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
                .with_command_callback(move |command| {
                    commands
                        .lock()
                        .unwrap()
                        .push(format!("命令={}", command.text));
                })
                .with_input_callback(move |bytes| {
                    inputs.lock().unwrap().push(format!("输入={bytes:?}"));
                })
        });
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            terminal.state.process_bytes(b"$ ");
            terminal.replace_text_in_range(None, "a", window, cx);
            terminal.state.process_bytes(b"ls -la");
            press_key(terminal, "enter", window, cx);
        });
        assert_eq!(
            *log.lock().unwrap(),
            vec!["输入=[97]", "命令=ls -la", "输入=[13]"],
            "先跑采集引擎，再触发广播；回车那次广播仍是被写入的原始字节"
        );
    }

    /// 回显在途时回车放弃采集（宁漏勿错）：SSH 高延迟下快速打字后立即回车，
    /// 尾部回显可能还在「读线程 → 主线程摄取」的路上，此刻读网格会截断命令
    /// 尾部——放弃本条（起点清掉），回车字节照常写入与广播；批次消化后下一
    /// 行重新标起点，照常入史。
    #[gpui::test]
    fn echo_in_flight_enter_abandons_capture_and_next_line_recovers(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;
            use std::sync::atomic::Ordering;

            terminal.state.process_bytes(b"$ ");
            terminal.replace_text_in_range(None, "echo hello", window, cx);
            terminal.state.process_bytes(b"echo hello");
            // 模拟「已到读线程、尚未上屏」：在途计数 +1（真实链路里读线程
            // send 时 +1、reader_task 摄取后按块数 -1；测试直接置数钉判定）。
            terminal.pending_echo_batches.store(1, Ordering::Relaxed);
            press_key(terminal, "enter", window, cx);
        });
        assert!(
            captured.lock().unwrap().is_empty(),
            "回显在途的回车放弃采集，不得记下截断命令"
        );
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;
            use std::sync::atomic::Ordering;

            // 批次已消化：shell 回显换行 + 新提示符，下一行照常采集。
            terminal.pending_echo_batches.store(0, Ordering::Relaxed);
            terminal.state.process_bytes(b"\r\n$ ");
            terminal.replace_text_in_range(None, "pwd", window, cx);
            terminal.state.process_bytes(b"pwd");
            press_key(terminal, "enter", window, cx);
        });
        assert_eq!(
            *captured.lock().unwrap(),
            vec![captured_command("pwd", "$ ", false)],
            "在途回显消化后，下一行重新标起点并正常入史"
        );
    }

    /// (b) 输入法整段提交：首字提交时标起点，回车读到含中文的完整回显。
    #[gpui::test]
    fn command_capture_takes_ime_commit_verbatim(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            terminal.state.process_bytes(b"$ ");
            // 预编辑不提交、不标起点
            terminal.replace_and_mark_text_in_range(None, "ni", None, window, cx);
            assert!(!terminal.marked_text.is_empty());
            // 整段提交（宽字符在网格里占两格，探针须跳过占位列）
            terminal.replace_text_in_range(None, "echo 你好", window, cx);
            assert!(terminal.marked_text.is_empty());
            terminal.state.process_bytes("echo 你好".as_bytes());
            press_key(terminal, "enter", window, cx);
        });
        assert_eq!(
            *captured.lock().unwrap(),
            vec![captured_command("echo 你好", "$ ", false)]
        );
    }

    /// (c) 起点后没有任何回显就回车：取文区间（起点列到回显末尾/光标列较大者）为空，回调不被调用。
    #[gpui::test]
    fn command_capture_skips_enter_without_echo(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            terminal.state.process_bytes(b"$ ");
            terminal.replace_text_in_range(None, "a", window, cx);
            press_key(terminal, "enter", window, cx);
        });
        assert!(captured.lock().unwrap().is_empty(), "无回显的输入不入史");
    }

    /// (d) 粘贴走 paste_input：空行上标起点，回显后回车入史；write_input 不标起点。
    #[gpui::test]
    fn paste_input_captures_but_write_input_does_not(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.state.process_bytes(b"$ ");
            terminal.paste_input(b"git status");
            terminal.state.process_bytes(b"git status");
            press_key(terminal, "enter", window, cx);
            assert_eq!(
                *captured.lock().unwrap(),
                vec![captured_command("git status", "$ ", false)],
                "不带换行的粘贴等同键入，入史"
            );

            // 广播目标 / 协议应答走 write_input：不是用户在本窗格键入
            terminal.state.process_bytes(b"\r\n$ ");
            terminal.write_input(b"ls");
            terminal.state.process_bytes(b"ls");
            press_key(terminal, "enter", window, cx);
            assert_eq!(
                captured.lock().unwrap().len(),
                1,
                "write_input 不标起点，之后的回车不入史"
            );
        });
    }

    /// 括号粘贴替身终端：stdin_writer 换成记录器，断言 PTY 实收字节。
    fn recording_paste_terminal(
        cx: &mut TestAppContext,
    ) -> (
        gpui::Entity<TerminalView>,
        &mut gpui::VisualTestContext,
        Arc<std::sync::Mutex<Vec<u8>>>,
    ) {
        use std::sync::Mutex;
        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let recorded = buffer.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx);
            *view.stdin_writer.lock() = Box::new(RecordingWriter(recorded));
            view
        });
        (terminal, cx, buffer)
    }

    /// 括号粘贴（DECSET 2004）：应用开启 2004 后粘贴须以 \e[200~ … \e[201~
    /// 包裹透传——否则 vim 把每个换行当真实回车，触发注释续行（每行补 #）。
    #[gpui::test]
    fn bracketed_paste_wraps_when_mode_enabled(cx: &mut TestAppContext) {
        let (terminal, cx, buffer) = recording_paste_terminal(cx);
        terminal.update_in(cx, |terminal, _window, _| {
            terminal.state.process_bytes(b"\x1b[?2004h");
            terminal.paste_input(b"line1\nline2");
        });
        assert_eq!(
            buffer.lock().unwrap().as_slice(),
            b"\x1b[200~line1\nline2\x1b[201~",
            "2004 开启时粘贴必须带括号标记"
        );
    }

    /// 未开启 2004（传统 vi 等不识别括号标记的应用）时粘贴原样透传，
    /// 不混入应用无法理解的包裹序列。
    #[gpui::test]
    fn plain_paste_passes_through_without_mode(cx: &mut TestAppContext) {
        let (terminal, cx, buffer) = recording_paste_terminal(cx);
        terminal.update_in(cx, |terminal, _window, _| {
            terminal.paste_input(b"line1\nline2");
        });
        assert_eq!(buffer.lock().unwrap().as_slice(), b"line1\nline2");
    }

    /// 粘贴内容夹带 \e[201~（剪贴板投毒伪造粘贴结束、越出粘贴区注入）时
    /// 被剥离，收尾标记只保留我们追加的那一个。
    #[gpui::test]
    fn bracketed_paste_strips_embedded_end_marker(cx: &mut TestAppContext) {
        let (terminal, cx, buffer) = recording_paste_terminal(cx);
        terminal.update_in(cx, |terminal, _window, _| {
            terminal.state.process_bytes(b"\x1b[?2004h");
            terminal.paste_input(b"a\x1b[201~evil\x1b[201~b");
        });
        assert_eq!(
            buffer.lock().unwrap().as_slice(),
            b"\x1b[200~aevilb\x1b[201~",
            "夹带的结束标记须剥离"
        );
    }

    /// 滚上去翻历史时按回车：视图吸附回最新输出（回车后 offset 归零）。
    #[gpui::test]
    fn enter_snap_scrolls_to_bottom(cx: &mut TestAppContext) {
        let (terminal, cx, _captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, _window, cx| {
            // 造足够回滚历史（网格 30 行，喂 60 行）
            let feed = b"output line\r\n".repeat(60);
            terminal.state.process_bytes(&feed);
            // 测试窗口布局后的网格行数不可控（可能远高于 24），喂足量行
            // 保证有回滚历史
            let feed = b"output line\r\n".repeat(2000);
            terminal.state.process_bytes(&feed);
            terminal.state.with_term_mut(|term| {
                term.scroll_display(alacritty_terminal::grid::Scroll::Delta(2))
            });
            assert!(
                terminal
                    .state
                    .with_term(|term| term.grid().display_offset())
                    > 0,
                "前置：已滚离底部"
            );
            terminal.commit_input(b"\r", cx);
            assert_eq!(
                terminal
                    .state
                    .with_term(|term| term.grid().display_offset()),
                0,
                "回车后应吸附回底部"
            );
        });
    }

    /// 已滚离底部时按 End：跳到最新输出且不透传 PTY（行内编辑语义让位）。
    #[gpui::test]
    fn end_key_scrolled_up_jumps_without_pty_write(cx: &mut TestAppContext) {
        let (terminal, cx, buffer) = recording_paste_terminal(cx);
        terminal.update_in(cx, |terminal, window, cx| {
            // 同上：喂足量行保证回滚历史（测试窗口行数不可控）
            let feed = b"output line\r\n".repeat(2000);
            terminal.state.process_bytes(&feed);
            terminal.state.with_term_mut(|term| {
                term.scroll_display(alacritty_terminal::grid::Scroll::Delta(3))
            });
            terminal.state.process_bytes(b"$ ");
            press_key(terminal, "end", window, cx);
            assert_eq!(
                terminal
                    .state
                    .with_term(|term| term.grid().display_offset()),
                0,
                "End 应吸附回底部"
            );
            assert!(
                buffer.lock().unwrap().is_empty(),
                "滚离底部时 End 不透传 PTY"
            );
        });
    }

    /// 在底部时按 End：照常透传 shell（readline 行内编辑依赖），不劫持。
    #[gpui::test]
    fn end_key_at_bottom_passes_through_to_pty(cx: &mut TestAppContext) {
        let (terminal, cx, buffer) = recording_paste_terminal(cx);
        terminal.update_in(cx, |terminal, window, cx| {
            assert_eq!(
                terminal
                    .state
                    .with_term(|term| term.grid().display_offset()),
                0,
                "前置：处于底部"
            );
            press_key(terminal, "end", window, cx);
            assert_eq!(
                buffer.lock().unwrap().as_slice(),
                b"\x1b[F",
                "底部时 End 原样透传 shell"
            );
        });
    }

    /// (e) 历史「填入」走 paste_input：追加键入再回车得到完整命令。
    #[gpui::test]
    fn fill_in_then_typing_captures_full_command(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            terminal.state.process_bytes(b"$ ");
            terminal.paste_input(b"ls -la");
            terminal.state.process_bytes(b"ls -la");
            terminal.replace_text_in_range(None, " | wc", window, cx);
            terminal.state.process_bytes(b" | wc");
            press_key(terminal, "enter", window, cx);
        });
        assert_eq!(
            *captured.lock().unwrap(),
            vec![captured_command("ls -la | wc", "$ ", false)],
            "填入后追加键入再回车 = 完整命令"
        );
    }

    /// (f) 对照：同样的步骤改走不带换行的 send_text——起点落在填入文本的末尾，
    /// 回车只记下追加部分。钉死「填入必须走 paste_input」。
    #[gpui::test]
    fn send_text_without_newline_only_captures_the_appended_part(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            terminal.state.process_bytes(b"$ ");
            terminal.send_text("ls -la");
            terminal.state.process_bytes(b"ls -la");
            terminal.replace_text_in_range(None, " | wc", window, cx);
            terminal.state.process_bytes(b" | wc");
            press_key(terminal, "enter", window, cx);
        });
        assert_eq!(
            *captured.lock().unwrap(),
            vec![captured_command("| wc", "$ ls -la", false)],
            "send_text 绕过采集引擎：只得到残缺的追加部分"
        );
    }

    /// (g) 真实 alacritty 复现评审场景：回滚已满、提示符在底行、长命令折行。
    /// 绝对行号此刻会漂移，光标相对锚点还原完整 100 字符。
    #[gpui::test]
    fn command_capture_survives_full_scrollback_and_wrapping(cx: &mut TestAppContext) {
        let config = TerminalConfig {
            cols: 20,
            rows: 4,
            scrollback: 8,
            ..TerminalConfig::default()
        };
        let (terminal, cx, captured) = capturing_terminal(cx, config);
        terminal.update_in(cx, |terminal, window, cx| {
            use super::GridProbe;
            use gpui::EntityInputHandler;

            // 首帧布局已把网格量成窗口尺寸：显式恢复评审场景的 20×4。整个用例在
            // 这一个 update 内同步完成，期间不会绘制，网格不再被重排。
            terminal.resize(20, 4);
            for line in 0..30 {
                terminal
                    .state
                    .process_bytes(format!("row-{line:02}\r\n").as_bytes());
            }
            terminal.state.process_bytes(b"$ ");
            assert_eq!(
                grid_size(terminal),
                (20, 4, 12),
                "4 行屏幕 + 8 行回滚，缓冲已满"
            );
            assert_eq!(cursor_point(terminal), (3, 2), "提示符在底行");

            terminal.replace_text_in_range(None, "a", window, cx);
            // 100 字符折成 6 行：提示符行被顶进回滚，期间屏幕滚动 5 次并淘汰更老的行
            let typed = "a".repeat(100);
            terminal.state.process_bytes(typed.as_bytes());
            assert_eq!(grid_size(terminal), (20, 4, 12));
            assert_eq!(cursor_point(terminal), (3, 2), "光标行只剩最后 2 个字符");
            press_key(terminal, "enter", window, cx);
            assert_eq!(
                *captured.lock().unwrap(),
                vec![captured_command(&typed, "$ ", false)]
            );

            // 历史顶之外取不到行（越界索引会触发 alacritty 的 debug_assert）
            let probe = super::TermProbe(&terminal.state);
            assert!(
                probe.row_above(11).is_some(),
                "光标在底行时回滚 8 行 = 第 11 行仍可达"
            );
            assert!(probe.row_above(12).is_none(), "再往上一行越过历史顶");
        });
    }

    /// (h) 起点标下后发生 reset_terminal / resize / 滚动上限变化：这一行不再采，
    /// 下一行照常入史。
    #[gpui::test]
    fn command_capture_skips_line_interrupted_by_layout_change(cx: &mut TestAppContext) {
        for change in ["reset", "resize", "scrollback"] {
            let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
            terminal.update_in(cx, |terminal, window, cx| {
                use gpui::EntityInputHandler;

                terminal.state.process_bytes(b"$ ");
                terminal.replace_text_in_range(None, "l", window, cx);
                match change {
                    "reset" => terminal.reset_terminal(cx),
                    "resize" => terminal.resize(100, 30),
                    _ => {
                        let mut config = terminal.config().clone();
                        config.scrollback *= 2;
                        terminal.update_config(config, cx);
                    }
                }
                // shell 重绘提示符，用户继续键入并回车：作废的行不采
                terminal.state.process_bytes(b"$ ");
                type_echoed(terminal, "s", window, cx);
                press_key(terminal, "enter", window, cx);
                assert!(
                    captured.lock().unwrap().is_empty(),
                    "{change} 之后进行中的那一行不采"
                );

                // 下一行：起点重新标在提示符末列
                terminal.state.process_bytes(b"\r\n$ ");
                type_echoed(terminal, "pwd", window, cx);
                press_key(terminal, "enter", window, cx);
            });
            assert_eq!(
                *captured.lock().unwrap(),
                vec![captured_command("pwd", "$ ", false)],
                "{change} 之后下一行照常入史"
            );
        }
    }

    /// (h) 的第四条失效路径：canvas 在绘制期直接 resize 网格（字体变大 →
    /// 列数变化）。绘制发生在每次顶层 update 的收尾，失效也发生在那一刻。
    #[gpui::test]
    fn command_capture_skips_line_interrupted_by_canvas_resize(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            terminal.state.process_bytes(b"$ ");
            terminal.replace_text_in_range(None, "l", window, cx);
        });
        let before = terminal.read_with(cx, |terminal, _| grid_size(terminal));

        // 字体变大 → 下一帧 canvas 重新量出更小的网格（needs_resize 分支）
        terminal.update(cx, |terminal, cx| {
            let mut config = terminal.config().clone();
            config.font_size = gpui::px(48.0);
            terminal.update_config(config, cx);
        });
        cx.run_until_parked();
        let after = terminal.read_with(cx, |terminal, _| grid_size(terminal));
        assert_ne!(before, after, "字体变大后网格应被 canvas 重新量尺寸");

        terminal.update_in(cx, |terminal, window, cx| {
            // shell 重绘提示符，用户继续键入并回车：作废的行不采
            terminal.state.process_bytes(b"$ ");
            type_echoed(terminal, "s", window, cx);
            press_key(terminal, "enter", window, cx);
            assert!(
                captured.lock().unwrap().is_empty(),
                "canvas 重排网格后进行中的那一行不采"
            );
            terminal.state.process_bytes(b"\r\n$ ");
            type_echoed(terminal, "pwd", window, cx);
            press_key(terminal, "enter", window, cx);
        });
        assert_eq!(
            *captured.lock().unwrap(),
            vec![captured_command("pwd", "$ ", false)],
            "canvas 重排后下一行照常入史"
        );
    }

    /// (i) 备用屏内照常采集，并以 alt_screen = true 交宿主追加门控。
    #[gpui::test]
    fn command_capture_reports_alt_screen(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.state.process_bytes(b"\x1b[?1049h");
            terminal.state.process_bytes(b"$ ");
            type_echoed(terminal, "ls", window, cx);
            press_key(terminal, "enter", window, cx);
        });
        assert_eq!(
            *captured.lock().unwrap(),
            vec![captured_command("ls", "$ ", true)],
            "备用屏内入史并带上 alt_screen"
        );
    }

    /// (j) send_text 下发整行：当前输入行视作已提交，下一条键入重新标起点——
    /// 即便提示符原文变了（目录变化）也不会因旧起点对不上而漏记。
    #[gpui::test]
    fn send_text_with_newline_resets_capture_for_next_line(cx: &mut TestAppContext) {
        let (terminal, cx, captured) = capturing_terminal(cx, TerminalConfig::default());
        terminal.update_in(cx, |terminal, window, cx| {
            use gpui::EntityInputHandler;

            terminal.state.process_bytes(b"$ ");
            // 用户键入半截后改用命令面板下发
            terminal.replace_text_in_range(None, "ec", window, cx);
            terminal.send_text("echo hi\n");
            assert!(captured.lock().unwrap().is_empty(), "程序下发不采集");
            // 回显、新提示符（原文已变）
            terminal.state.process_bytes(b"echo hi\r\n/tmp $ ");
            type_echoed(terminal, "ls", window, cx);
            press_key(terminal, "enter", window, cx);
        });
        assert_eq!(
            *captured.lock().unwrap(),
            vec![captured_command("ls", "/tmp $ ", false)]
        );
    }

    /// (k) 输出回调拿到的字节与喂给网格的逐字节一致，且在网格更新之后执行。
    #[gpui::test]
    fn output_callback_receives_grid_input_bytes(cx: &mut TestAppContext) {
        use std::sync::Mutex;

        let preset = b"$ ls -la\r\n$ ".to_vec();
        type Observed = Vec<(Vec<u8>, i32, usize)>;
        let observed: Arc<Mutex<Observed>> = Arc::new(Mutex::new(Vec::new()));
        let sink = observed.clone();
        // 视图实体由窗口持有；本用例只经回调与网格副作用断言，不需要实体句柄
        let (_view, cx) = cx.add_window_view(|_, cx| {
            let view = TerminalView::new(
                Arc::new(PresetOutputSession(preset.clone())),
                TerminalConfig::default(),
                cx,
            );
            let term = view.state.term_arc();
            view.with_output_callback(move |bytes| {
                // 回调若早于 process_bytes，此刻网格还是空白首帧
                let term = term.lock();
                let cursor = term.grid().cursor.point;
                sink.lock()
                    .unwrap()
                    .push((bytes.to_vec(), cursor.line.0, cursor.column.0));
            })
        });
        // 读线程是真实 OS 线程：仿 hidden_terminal_exits_without_render 轮询等待
        for _ in 0..200 {
            cx.run_until_parked();
            if !observed.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let observed = observed.lock().unwrap();
        assert_eq!(observed.len(), 1, "一次读到的字节合为一批");
        assert_eq!(observed[0].0, preset, "回调字节与喂给网格的字节一致");
        assert_eq!(
            (observed[0].1, observed[0].2),
            (1, 2),
            "回调执行时网格已消化本批字节（光标停在新提示符末列）"
        );
    }

    /// 探针读行口径：跳过宽字符占位列、NUL 归一为空格、末列 WRAPLINE 即 wrapped，
    /// 且不越过历史顶（越界索引会触发 alacritty 的 debug_assert）。
    #[gpui::test]
    fn term_probe_reads_cells_wrap_flags_and_bounds(cx: &mut TestAppContext) {
        use super::{CmdlineRow, GridProbe, TermProbe};

        let config = TerminalConfig {
            cols: 10,
            rows: 4,
            scrollback: 2,
            ..TerminalConfig::default()
        };
        let (terminal, cx) =
            cx.add_window_view(|_, cx| TerminalView::new(Arc::new(FinishedSession), config, cx));
        terminal.update_in(cx, |terminal, _window, _cx| {
            // 首帧布局已把网格量成窗口尺寸：显式恢复 10×4（回滚上限 2）
            terminal.resize(10, 4);

            // 写满首行恰到末列：alacritty 停在末列待折行，尚未置 WRAPLINE
            terminal.state.process_bytes(b"ABCDEFGHIJ");
            {
                let probe = TermProbe(&terminal.state);
                assert_eq!(probe.cursor(), (9, false));
                let row: CmdlineRow = probe.row_above(0).unwrap();
                assert_eq!(row_text(&row), "ABCDEFGHIJ");
                assert_eq!(row.columns, 10);
                assert!(!row.wrapped, "末列待折行不等于已折行");
            }

            // 再写一个字符才真正软换行：首行标 WRAPLINE，光标到下一行行首
            terminal.state.process_bytes("K你".as_bytes());
            {
                let probe = TermProbe(&terminal.state);
                let row = probe.row_above(1).unwrap();
                assert!(row.wrapped, "末列带 WRAPLINE");
                let row = probe.row_above(0).unwrap();
                assert_eq!(
                    row_text(&row),
                    format!("K你{}", " ".repeat(7)),
                    "跳过宽字符占位列，空格为 NUL 归一"
                );
                assert_eq!(row.cells[1], (1, '你'), "宽字符以其起始列代表");
                assert!(!row.wrapped);
                assert_eq!(probe.cursor(), (3, false));
                assert!(!probe.command_running(), "无 OSC 133 集成时恒为 false");
            }

            // 进备用屏：cursor 的备用屏标志随模式翻转
            terminal.state.process_bytes(b"\x1b[?1049h");
            assert!(TermProbe(&terminal.state).cursor().1);
            terminal.state.process_bytes(b"\x1b[?1049l");

            // 历史顶之外取不到行：可达深度 = 光标行 − 历史顶行
            let (cursor_line, topmost) = terminal.state.with_term(|term| {
                (
                    term.grid().cursor.point.line.0,
                    term.grid().topmost_line().0,
                )
            });
            let depth = (cursor_line - topmost) as usize;
            let probe = TermProbe(&terminal.state);
            assert!(probe.row_above(depth).is_some(), "历史顶那一行可达");
            assert!(
                probe.row_above(depth + 1).is_none(),
                "越过历史顶返回 None 而不是触发 debug_assert"
            );
        });
    }

    /// visible_text 读视口口径（AI 上下文附加，AI 设计 §5.3）：宽字符以其
    /// 起始列出现（占位列不产生伪影）、空 cell 归一空格、行尾填充与尾部
    /// 空行裁除。
    #[gpui::test]
    fn visible_text_reads_viewport_with_wide_chars(cx: &mut TestAppContext) {
        let config = TerminalConfig {
            cols: 10,
            rows: 4,
            ..TerminalConfig::default()
        };
        let (terminal, cx) =
            cx.add_window_view(|_, cx| TerminalView::new(Arc::new(FinishedSession), config, cx));
        terminal.update_in(cx, |view, _window, _cx| {
            // 首帧布局已把网格量成窗口尺寸：显式恢复 10×4
            view.resize(10, 4);
            // 「你」占两列（WIDE_CHAR + 占位列），「a」在第三列；行内其余
            // cell 是 NUL 填充
            view.state.process_bytes("你a\r\n".as_bytes());
            assert_eq!(
                view.visible_text().as_deref(),
                Some("你a"),
                "宽字符不产生伪影，行尾填充裁除"
            );
        });
    }

    /// visible_text 只取视口且随回滚偏移走（所见即所发口径）：底部读到最新
    /// 三行 + 尾部空行裁除；上滚后视口移进历史区，读到滚上去的内容。
    #[gpui::test]
    fn visible_text_follows_display_offset(cx: &mut TestAppContext) {
        let config = TerminalConfig {
            cols: 10,
            rows: 4,
            scrollback: 8,
            ..TerminalConfig::default()
        };
        let (terminal, cx) =
            cx.add_window_view(|_, cx| TerminalView::new(Arc::new(FinishedSession), config, cx));
        terminal.update_in(cx, |view, _window, _cx| {
            view.resize(10, 4);
            for i in 0..10 {
                view.state.process_bytes(format!("line {i}\r\n").as_bytes());
            }
            // 10 行灌入 4 行视口：屏上 line 7/8/9 + 一行空白
            assert_eq!(
                view.visible_text().as_deref(),
                Some("line 7\nline 8\nline 9"),
                "视口底部内容，尾部空行裁除"
            );
            // 上滚 3 行：视口整体移进历史区（可见首行 = Line(-3) = line 4）
            view.state.with_term_mut(|term| {
                term.scroll_display(alacritty_terminal::grid::Scroll::Delta(3));
            });
            assert_eq!(
                view.visible_text().as_deref(),
                Some("line 4\nline 5\nline 6\nline 7"),
                "回滚后读到的是滚上去的历史区内容"
            );
        });
    }

    /// 备用屏（vim/htop 等）无可附加内容：进入返回 None，退出恢复主屏内容
    /// （current_prompt_line_text 同判先例）。
    #[gpui::test]
    fn visible_text_is_none_on_alt_screen(cx: &mut TestAppContext) {
        let config = TerminalConfig {
            cols: 10,
            rows: 4,
            ..TerminalConfig::default()
        };
        let (terminal, cx) =
            cx.add_window_view(|_, cx| TerminalView::new(Arc::new(FinishedSession), config, cx));
        terminal.update_in(cx, |view, _window, _cx| {
            view.resize(10, 4);
            view.state.process_bytes(b"primary content");
            assert!(view.visible_text().is_some(), "主屏可读");
            view.state.process_bytes(b"\x1b[?1049h");
            assert_eq!(view.visible_text(), None, "备用屏返回 None");
            view.state.process_bytes(b"\x1b[?1049l");
            assert_eq!(
                view.visible_text().as_deref(),
                // 15 字符在 10 列网格软折行为两行（网格真实口径）
                Some("primary co\nntent"),
                "退出备用屏恢复主屏内容"
            );
        });
    }

    #[gpui::test]
    fn scroll_callback_stays_debounced_and_only_reports_changes(cx: &mut TestAppContext) {
        use std::time::Duration;

        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let terminal = cx.new(|cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
                .with_scroll_callback(move |_, _| {
                    observed.fetch_add(1, Ordering::SeqCst);
                })
        });
        cx.background_executor.allow_parking();
        terminal.update(cx, |terminal, cx| {
            for _ in 0..10 {
                terminal.schedule_scroll_report(cx);
            }
        });
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(Duration::from_millis(149));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "150ms 内不刷新宿主");
        cx.background_executor
            .advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "同一洪峰只报告一次");

        terminal.update(cx, |terminal, cx| terminal.schedule_scroll_report(cx));
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(Duration::from_millis(150));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1, "摘要未变不重复报告");

        terminal.update(cx, |terminal, cx| {
            terminal
                .state
                .process_bytes("line\r\n".repeat(40).as_bytes());
            terminal.schedule_scroll_report(cx);
        });
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(Duration::from_millis(150));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "历史变化必须上报");
    }

    #[gpui::test]
    fn font_invalidation_is_consumed_by_next_render(cx: &mut TestAppContext) {
        use gpui::px;

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        cx.update(|window, cx| window.draw(cx).clear());
        terminal.read_with(cx, |terminal, _| {
            assert!(!terminal.renderer.needs_measurement());
            assert!(!terminal.font_trace_changed);
        });

        terminal.update(cx, |terminal, cx| {
            let mut config = terminal.config().clone();
            config.font_size += px(1.0);
            terminal.update_config(config, cx);
            assert!(terminal.renderer.needs_measurement());
            assert!(terminal.font_trace_changed);
        });
        cx.update(|window, cx| window.draw(cx).clear());
        terminal.read_with(cx, |terminal, _| {
            assert!(!terminal.renderer.needs_measurement());
            assert!(!terminal.font_trace_changed);
        });

        terminal.update(cx, |terminal, cx| {
            let mut config = terminal.config().clone();
            config.ligatures = !config.ligatures;
            terminal.update_config(config, cx);
            assert!(!terminal.renderer.needs_measurement());
            assert!(!terminal.font_trace_changed);
        });
    }

    #[gpui::test]
    fn hidden_terminal_exits_without_render(cx: &mut TestAppContext) {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let terminal = cx
            .new(|cx| TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx));
        let _subscription = cx.update(|cx| {
            cx.subscribe(&terminal, move |_, _: &TerminalExited, _| {
                count.fetch_add(1, Ordering::SeqCst);
            })
        });
        // 不挂载到窗口：模拟非活动标签的终端。读泵 EOF 必须独立于 render 消费。
        for _ in 0..100 {
            cx.run_until_parked();
            if calls.load(Ordering::SeqCst) > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(terminal);
    }

    /// 手动基准（默认 `#[ignore]`）：采集 `LATERTERM_RENDER_TRACE` 的锁窗口对照数据。
    ///
    /// ```text
    /// LATERTERM_RENDER_TRACE=1 cargo test --release -p laterterm-termview --lib \
    ///     render_trace_lock_window_benchmark -- --ignored --nocapture
    /// ```
    ///
    /// 隔离测试窗口逐帧 `window.draw`（不经真实 GPU/合成器，文本整形走同一文本系统），
    /// stderr 的 `[render-trace]` 行即为样本。对照口径只认 `paint_lock_hold_ms`
    /// （快照前=整段持锁绘制，快照后=仅快照复制，见 `render_trace_enabled` 注记）；
    /// 该数据只作锁窗口对照，非真机帧率基准（真机口径见 roadmap M1 注记）。
    #[gpui::test]
    #[ignore]
    fn render_trace_lock_window_benchmark(cx: &mut TestAppContext) {
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        // 灌入近似持续输出的网格：大量行 + 少量 SGR 着色/加粗，制造真实负载形态
        terminal.update(cx, |view, _| {
            for i in 0..2000 {
                let line =
                    format!("\x1b[1;34mrow {i:06}\x1b[0m 0123456789abcdefghijklmnopqrstuvwxyz\r\n");
                view.state.process_bytes(line.as_bytes());
            }
        });
        // 预热：首帧含字体测量与网格 resize，不计入样本
        for _ in 0..5 {
            cx.update(|window, cx| window.draw(cx).clear());
        }
        let frames = 200;
        for _ in 0..frames {
            cx.update(|window, cx| window.draw(cx).clear());
        }
    }

    #[test]
    fn paste_shortcut_matches_only_exact_two_combos() {
        use super::paste_shortcut_matches;

        for hit in ["ctrl-shift-v", "ctrl-shift-V", "shift-insert", "cmd-v"] {
            assert!(
                paste_shortcut_matches(&gpui::Keystroke::parse(hit).unwrap()),
                "{hit} 应命中粘贴快捷键"
            );
        }
        // 单 Ctrl+V 是终端 0x16 惯例、Ctrl+C/Ctrl+Shift+C 等均不命中；
        // 附加修饰（Alt/Fn）与 Shift+其它键也不命中；Shift+Insert 带平台
        // 修饰也不命中（macOS Cmd+Shift+Insert 非粘贴惯例）。
        for miss in [
            "ctrl-v",
            "ctrl-c",
            "ctrl-shift-c",
            "ctrl-alt-shift-v",
            "ctrl-shift-super-v",
            "ctrl-shift-fn-v",
            "insert",
            "ctrl-insert",
            "shift-v",
            "cmd-shift-v",
            "cmd-c",
            "super-shift-v",
        ] {
            assert!(
                !paste_shortcut_matches(&gpui::Keystroke::parse(miss).unwrap()),
                "{miss} 不应命中粘贴快捷键"
            );
        }
    }

    #[gpui::test]
    fn copy_selection_reports_char_count_and_notice_callback(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseMoveEvent, MouseUpEvent};
        use std::sync::Mutex;

        let noticed = Arc::new(Mutex::new(Vec::<usize>::new()));
        let observed = noticed.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
                .with_copy_notice_callback(move |_, _, chars| {
                    observed.lock().unwrap().push(chars);
                })
        });
        terminal.update_in(cx, |view, window, cx| {
            view.state.process_bytes(b"hello selection\r\n$ ");
            view.last_content_origin = Some(gpui::Point {
                x: gpui::px(0.0),
                y: gpui::px(0.0),
            });
            view.renderer.cell_width = gpui::px(10.0);
            view.renderer.cell_height = gpui::px(20.0);

            let down = |position, click_count| MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count,
                first_mouse: false,
            };
            let move_to = |position| MouseMoveEvent {
                position,
                pressed_button: Some(MouseButton::Left),
                modifiers: Modifiers::default(),
            };
            let up = |position| MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: Modifiers::default(),
                click_count: 1,
            };

            // 拖拽松开：copy_on_select 路径写剪贴板并回调字符数
            view.on_mouse_down(
                &down(gpui::point(gpui::px(5.0), gpui::px(10.0)), 1),
                window,
                cx,
            );
            view.on_mouse_move(
                &move_to(gpui::point(gpui::px(45.0), gpui::px(10.0))),
                window,
                cx,
            );
            view.on_mouse_up(&up(gpui::point(gpui::px(45.0), gpui::px(10.0))), window, cx);
            assert_eq!(*noticed.lock().unwrap(), vec![5], "应回调已复制的字符数");

            // 公开 API 返回字符数；无选区时返回 None
            assert_eq!(view.copy_selection(cx), Some(5));
            view.state.with_term_mut(|term| term.selection = None);
            assert_eq!(view.copy_selection(cx), None);
        });
    }

    #[gpui::test]
    fn copy_selection_skips_whitespace_only_selection(cx: &mut TestAppContext) {
        use alacritty_terminal::index::{Column, Line, Point as AlacPoint, Side};
        use alacritty_terminal::selection::{
            Selection as AlacSelection, SelectionType as AlacSelectionType,
        };

        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
        });
        terminal.update(cx, |view, cx| {
            view.state.process_bytes(b"   \r\n  \r\n");
            view.state.with_term_mut(|term| {
                let mut selection = AlacSelection::new(
                    AlacSelectionType::Lines,
                    AlacPoint::new(Line(0), Column(0)),
                    Side::Left,
                );
                selection.update(AlacPoint::new(Line(1), Column(1)), Side::Right);
                term.selection = Some(selection);
            });
            assert_eq!(
                view.copy_selection(cx),
                None,
                "纯空白（空格/换行）选区不写剪贴板、不报字符数"
            );
        });
    }

    #[gpui::test]
    fn paste_request_callback_fires_only_outside_search(cx: &mut TestAppContext) {
        use std::sync::Mutex;

        let requests = Arc::new(Mutex::new(0usize));
        let observed = requests.clone();
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(Arc::new(FinishedSession), TerminalConfig::default(), cx)
                .with_paste_request_callback(move |_, _| {
                    *observed.lock().unwrap() += 1;
                })
        });
        terminal.update_in(cx, |view, window, cx| {
            for key in ["ctrl-shift-v", "shift-insert"] {
                view.on_key_down(
                    &gpui::KeyDownEvent {
                        keystroke: gpui::Keystroke::parse(key).unwrap(),
                        is_held: false,
                    },
                    window,
                    cx,
                );
            }
            assert_eq!(*requests.lock().unwrap(), 2, "两种粘贴快捷键都应触发回调");

            // 搜索打开时快捷键被搜索分支吞掉，不触发粘贴请求
            view.open_search(cx);
            view.on_key_down(
                &gpui::KeyDownEvent {
                    keystroke: gpui::Keystroke::parse("ctrl-shift-v").unwrap(),
                    is_held: false,
                },
                window,
                cx,
            );
            assert_eq!(
                *requests.lock().unwrap(),
                2,
                "搜索态粘贴快捷键被拦截，不触发回调"
            );
        });
    }

    /// 键入稳显窗口（纯函数）：未键入不进窗口；窗口内（不足一个闪烁间隔）
    /// 判真以跳过相位翻转保持常亮；恰好一个间隔的边界与超过后均判假
    /// （判据为严格小于 `now - last < CURSOR_BLINK_INTERVAL`）。回拨时刻
    /// 构造而不用 sleep：同一 `now` 锚点回推，断言无计时抖动。
    #[test]
    fn blink_steady_window_covers_one_interval_since_last_input() {
        use super::{CURSOR_BLINK_INTERVAL, blink_steady_window};
        use std::time::Duration;

        let now = std::time::Instant::now();
        assert!(!blink_steady_window(None, now), "从未键入不进稳显窗口");
        assert!(
            blink_steady_window(Some(now - Duration::from_millis(100)), now),
            "刚键入（100ms 前）应保持常亮"
        );
        assert!(
            !blink_steady_window(
                Some(now - (CURSOR_BLINK_INTERVAL + Duration::from_millis(1))),
                now
            ),
            "超过一个闪烁间隔应恢复相位翻转"
        );
        assert!(
            !blink_steady_window(Some(now - CURSOR_BLINK_INTERVAL), now),
            "恰好一个间隔（边界）不在窗口内：判据为严格小于"
        );
    }

    /// commit_input 行为：熄灭相位下键入应立即翻回可见相位并记录键入时刻
    /// （稳显窗口起点）——否则熄灭窗口里画出的新光标位置最长一个间隔
    /// （530ms）不上屏，体感即「按了没反应」。
    #[gpui::test]
    fn commit_input_relights_extinguished_blink_and_records_input_time(cx: &mut TestAppContext) {
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(
                Arc::new(FinishedSession),
                TerminalConfig {
                    cursor_blink: true,
                    ..TerminalConfig::default()
                },
                cx,
            )
        });
        terminal.update_in(cx, |view, _window, cx| {
            view.blink_on.store(false, Ordering::Relaxed);
            view.last_input_at = None;
            view.commit_input(b"x", cx);
            assert!(
                view.blink_on.load(Ordering::Relaxed),
                "熄灭相位键入应立即恢复常亮"
            );
            assert!(
                view.last_input_at.is_some(),
                "键入应记录稳显窗口起点（last_input_at）"
            );
        });
    }

    /// commit_input 行为：相位本就可见时保持可见、不翻灭，仅刷新键入时刻
    /// （打字期间零额外重绘的前提——可见即不动、不发 notify）。
    #[gpui::test]
    fn commit_input_keeps_visible_blink_phase_and_refreshes_input_time(cx: &mut TestAppContext) {
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(
                Arc::new(FinishedSession),
                TerminalConfig {
                    cursor_blink: true,
                    ..TerminalConfig::default()
                },
                cx,
            )
        });
        terminal.update_in(cx, |view, _window, cx| {
            view.blink_on.store(true, Ordering::Relaxed);
            let stale = std::time::Instant::now() - std::time::Duration::from_secs(2);
            view.last_input_at = Some(stale);
            view.commit_input(b"x", cx);
            assert!(
                view.blink_on.load(Ordering::Relaxed),
                "可见相位键入后仍应可见"
            );
            let refreshed = view
                .last_input_at
                .expect("键入应刷新稳显窗口起点（last_input_at）");
            assert!(refreshed > stale, "last_input_at 应更新为本次键入时刻");
        });
    }

    /// paste_input 行为：熄灭相位下粘贴应立即翻回可见相位并记录键入时刻——
    /// 否则熄灭窗口里粘贴，回显重绘画出的新光标位置最长一个间隔（530ms）
    /// 不可见；历史「填入」/跨窗格粘贴等无 cx 路径全靠此处点亮。
    #[gpui::test]
    fn paste_input_relights_extinguished_blink_and_records_input_time(cx: &mut TestAppContext) {
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(
                Arc::new(FinishedSession),
                TerminalConfig {
                    cursor_blink: true,
                    ..TerminalConfig::default()
                },
                cx,
            )
        });
        terminal.update(cx, |view, _| {
            view.blink_on.store(false, Ordering::Relaxed);
            view.last_input_at = None;
            assert!(view.paste_input(b"x"), "熄灭相位粘贴应点亮并返回 true");
            assert!(
                view.blink_on.load(Ordering::Relaxed),
                "熄灭相位粘贴应立即恢复常亮"
            );
            assert!(
                view.last_input_at.is_some(),
                "粘贴应记录稳显窗口起点（last_input_at）"
            );
        });
    }

    /// paste_input 行为：相位本就可见时保持可见、不翻灭，仅刷新键入时刻，
    /// 返回 false（可见即不动，调用方无需补 notify）。
    #[gpui::test]
    fn paste_input_keeps_visible_blink_phase_and_refreshes_input_time(cx: &mut TestAppContext) {
        let (terminal, cx) = cx.add_window_view(|_, cx| {
            TerminalView::new(
                Arc::new(FinishedSession),
                TerminalConfig {
                    cursor_blink: true,
                    ..TerminalConfig::default()
                },
                cx,
            )
        });
        terminal.update(cx, |view, _| {
            view.blink_on.store(true, Ordering::Relaxed);
            let stale = std::time::Instant::now() - std::time::Duration::from_secs(2);
            view.last_input_at = Some(stale);
            assert!(!view.paste_input(b"x"), "可见相位粘贴不应报点亮");
            assert!(
                view.blink_on.load(Ordering::Relaxed),
                "可见相位粘贴后仍应可见"
            );
            let refreshed = view
                .last_input_at
                .expect("粘贴应刷新稳显窗口起点（last_input_at）");
            assert!(refreshed > stale, "last_input_at 应更新为本次粘贴时刻");
        });
    }
}
