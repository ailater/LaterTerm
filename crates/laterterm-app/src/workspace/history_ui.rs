//! 右面板「历史」页签：搜索、多选、五个条目操作与「存为工作流」。
//!
//! 挂为 workspace 子模块的原因同 settings_ui：渲染要访问 WorkspaceView 私有
//! 字段/方法（history / history_view / history_selection 等）与 workspace.rs
//! 的私有面板件（sidebar_empty / panel_caption / setting_button_keyed）。
//!
//! 数据分三层（帧间只克隆 Arc，仿 SFTP 双栏的快照口径）：
//! - `WorkspaceView.history`（内存表，最新在前，权威数据）；
//! - `history_rows`：按条目 id 的行缓存，text_lower 建行时算好、masked 首次
//!   渲染时才算（1 万条打开页签的重建只是过滤 + Arc 克隆，不做全表正则）；
//! - `history_view`：过滤后的视图快照，uniform_list 的 'static 闭包只捕获它
//!   与选择快照。重建是惰性的——history_changed 只置脏，页签可见时才在
//!   render 期重算。

use crate::command_text_field::{CommandTextChanged, CommandTextField};
use gpui::{
    AppContext, Context, Entity, InteractiveElement, IntoElement, ListSizingBehavior, MouseButton,
    MouseDownEvent, ParentElement, SharedString, Styled, Window, div, prelude::FluentBuilder, px,
    uniform_list,
};
use laterterm_config::{HistoryEntry, workflows};
use laterterm_ui::tokens::mono_family;
use laterterm_ui::{ButtonKind, UiPalette, ui_button};
use regex::Regex;
use std::sync::{Arc, LazyLock, OnceLock};

use super::WorkspaceView;
use super::panel_caption;
use super::settings_ui::setting_button_keyed;
use super::sidebar_empty;
use super::unix_time_secs;
use super::{TabStatus, sidebar_icon_button};

/// 打码后的占位（替换命中片段的「值」；键名保留）。
const MASK_PLACEHOLDER: &str = "••••";

/// 关键字赋值与环境变量前缀：命中即保留键名与分隔符、值打码。覆盖
/// `password=x` / `PASSWORD: x` / `--token=x` / `api_key: abc`，以及带前缀
/// 的环境变量形态 `PGPASSWORD=x` / `MYSQL_PWD=x` / `REDISCLI_AUTH=x`——
/// 键名允许关键字前后带词字符（`\w*`），自造变量名（`FOO_TOKEN`）同样命中。
static MASK_KEYWORD_ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(\b(?:\w*(?:password|passwd|pwd|passphrase|passcode|secret|token|api[_-]key|access[_-]key|private[_-]key|credentials?)\w*|rediscli_auth)\s*[=:]\s*)(\S+)",
    )
    .expect("关键字赋值打码正则合法")
});

/// `--password x` 这类空格分隔的长选项（`=` 分隔已由关键字赋值规则覆盖）。
static MASK_LONG_OPTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(--(?:password|passwd|passphrase|passcode|secret|token|api-key|access-key|private-key|credentials?)\s+)(\S+)",
    )
    .expect("长选项打码正则合法")
});

/// `--user` / `--username` 后的 `名:口令` 整体打码（纯用户名不敏感，不打）。
static MASK_USER_OPTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(--user(?:name)?\s+)([^\s]+:[^\s]+)").expect("用户选项打码正则合法")
});

/// curl / wget 的 `-u 名:口令`（同义长选项 --user 由上一条覆盖）。
static MASK_CURL_USER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\b(?:curl|wget)\b[^\n;|&]{0,200}?\s-u\s+)([^\s]+:[^\s]+)")
        .expect("curl -u 打码正则合法")
});

/// `sshpass -p 口令`。
static MASK_SSHPASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(sshpass\s+-p\s+)(\S+)").expect("sshpass 打码正则合法"));

/// Authorization 头的 Bearer/Basic/Token 值。
static MASK_AUTH_HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)((?:authorization|auth)\s*[=:]\s*(?:bearer|basic|token)\s+)(\S+)")
        .expect("Authorization 打码正则合法")
});

/// 独立的 Bearer/Basic/Token 后接长值（避免把「token 刷新」这类散文打码，
/// 值至少 12 个令牌字符）。
static MASK_BEARER_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\b(?:bearer|basic|token)\s+)([A-Za-z0-9_\-./+=]{12,})")
        .expect("Bearer 值打码正则合法")
});

/// `requirepass 值`（redis-cli 的明文口令）。
static MASK_REQUIREPASS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(requirepass\s+)(\S+)").expect("requirepass 打码正则合法"));

/// URL 内嵌凭据：`scheme://user:pass@` 与 `scheme://token@host`——@ 并入
/// 匹配、补回在替换串里，userinfo 整段打码。
static MASK_URL_CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([a-z][a-z0-9+.\-]*://)([^\s/@]+)@").expect("URL 凭据打码正则合法")
});

/// 令牌形态整段替换（没有键名可保留，命中即整段 ••••）。
static MASK_TOKEN_SHAPES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        // OpenAI 风格 sk-…
        r"\bsk-[A-Za-z0-9_\-]{16,}",
        // GitHub App / OAuth：gh[pousr]_…
        r"\bgh[pousr]_[A-Za-z0-9]{16,}",
        // GitHub fine-grained PAT：github_pat_…
        r"\bgithub_pat_[A-Za-z0-9_]{20,}",
        // Slack：xox[baprs]-…
        r"\bxox[baprs]-[A-Za-z0-9\-]{10,}",
        // AWS Access Key Id（恒全大写，不加 (?i)）
        r"\bAKIA[0-9A-Z]{16}\b",
        // JWT 三段式（header 以 eyJ 起头）
        r"\beyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}",
        // PEM 私钥头
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
    ]
    .into_iter()
    .map(|pattern| Regex::new(pattern).expect("令牌形态打码正则合法"))
    .collect()
});

/// 面板打码（纯函数，启发式）：命中的「值」替换为 ••••、键名保留；令牌
/// 形态整段替换。一条都不命中返回 None（行数据按无敏感处理）。
///
/// 只影响面板显示与「存为工作流」的提示；文件里始终是原文（0600）。规则
/// 覆盖不了全部形态（如不含关键字的口令参数），面板提供删除与清空兜底。
pub(crate) fn mask_sensitive(text: &str) -> Option<String> {
    let value_replacement = format!("${{1}}{MASK_PLACEHOLDER}");
    let mut masked = text.to_string();
    for rule in MASK_TOKEN_SHAPES.iter() {
        masked = rule.replace_all(&masked, MASK_PLACEHOLDER).into_owned();
    }
    for rule in [
        &MASK_KEYWORD_ASSIGN,
        &MASK_LONG_OPTION,
        &MASK_USER_OPTION,
        &MASK_CURL_USER,
        &MASK_SSHPASS,
        &MASK_AUTH_HEADER,
        &MASK_BEARER_TOKEN,
        &MASK_REQUIREPASS,
    ] {
        masked = rule
            .replace_all(&masked, value_replacement.as_str())
            .into_owned();
    }
    // URL 凭据单独收尾：@ 并入了匹配，替换时补回（scheme://••••@host）
    masked = MASK_URL_CREDENTIAL
        .replace_all(&masked, format!("${{1}}{MASK_PLACEHOLDER}@").as_str())
        .into_owned();
    (masked != text).then_some(masked)
}

/// 搜索匹配（纯函数）：命令原文小写含子串，或来源标签含子串（来源标签在
/// 函数内转小写——输入服务器名即只留该服务器的命令，不分大小写）。空搜索
/// 词放行全部。
pub(crate) fn matches_query(text_lower: &str, source_label: &str, query_lower: &str) -> bool {
    query_lower.is_empty()
        || text_lower.contains(query_lower)
        || source_label.to_lowercase().contains(query_lower)
}

/// 相对时间标签（纯函数，渲染期按可见行计算，不需要时区库）：
/// <1 分钟「刚刚」→ <1 小时「N 分钟前」→ <1 天「N 小时前」→ 其余「N 天前」。
/// 未来时间戳（时钟回拨）按 0 处理，落「刚刚」。
pub(crate) fn relative_time_label(ts: u64, now: u64) -> String {
    let elapsed = now.saturating_sub(ts);
    if elapsed < 60 {
        "刚刚".to_string()
    } else if elapsed < 3600 {
        format!("{} 分钟前", elapsed / 60)
    } else if elapsed < 86400 {
        format!("{} 小时前", elapsed / 3600)
    } else {
        format!("{} 天前", elapsed / 86400)
    }
}

/// 历史列表的单行渲染数据（按 id 缓存于 [`super::WorkspaceView::history_rows`]）。
/// 条目入库后不可变（重复执行是删旧插新、id 单调不复用），缓存因此永不失真。
pub(crate) struct HistoryRowData {
    /// 运行期句柄（点击顺序即选择顺序，删除按它定位）。
    pub(crate) id: u64,
    /// 命令原文（填入/执行/复制始终用它）。
    pub(crate) text: gpui::SharedString,
    /// 建行时算好的小写原文（搜索匹配不做全表正则/重复 to_lowercase）。
    pub(crate) text_lower: String,
    /// 来源标签（「本地」或服务器条目名）。
    pub(crate) source_label: gpui::SharedString,
    /// 提交时刻（Unix 秒），相对时间按它算。
    pub(crate) ts: u64,
    /// 打码文本缓存：该行第一次被渲染时才用 mask_sensitive 计算并冻结。
    pub(crate) masked: OnceLock<Option<gpui::SharedString>>,
}

impl HistoryRowData {
    fn new(entry: &HistoryEntry) -> Self {
        Self {
            id: entry.id,
            text: entry.text.clone().into(),
            text_lower: entry.text.to_lowercase(),
            source_label: entry.source.label().into(),
            ts: entry.ts,
            masked: OnceLock::new(),
        }
    }

    /// 是否疑似敏感（触发第一行的「疑似敏感」小标）。
    fn is_masked(&self) -> bool {
        self.masked
            .get_or_init(|| mask_sensitive(&self.text).map(Into::into))
            .is_some()
    }

    /// 面板展示文本：默认打码（有命中时），「显示原文」开着则始终原文。
    fn display_text(&self, reveal: bool) -> SharedString {
        if reveal {
            return self.text.clone();
        }
        self.masked
            .get_or_init(|| mask_sensitive(&self.text).map(Into::into))
            .clone()
            .unwrap_or_else(|| self.text.clone())
    }
}

/// 历史页签整页（绕开 quick_panel 的公共滚动容器：uniform_list 需要确定
/// 高度才能虚拟化，列表自身 flex_1 + min_h(0) 作滚动容器）。自上而下：
/// 搜索框 → 工具行（全部选择/显示原文）→ 动作行 A（填入/执行/复制/删除）
/// → 动作行 B（存为工作流/清空）→ 列表。
pub(super) fn history_section(
    workspace: &mut WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    // 惰性重建：内存表或搜索词有变才重算（1 万条 + 页签关着时零开销）。
    if workspace.history_view_dirty {
        workspace.rebuild_history_view();
    }
    // 搜索框随页签首帧懒建；订阅存进 WorkspaceView（Subscription 析构即退订）。
    if workspace.history_search.is_none() {
        let field = cx.new(|cx| CommandTextField::new(String::new(), "搜索命令或服务器", cx));
        workspace.history_search_subscription = Some(cx.subscribe(
            &field,
            |workspace, field: Entity<CommandTextField>, _: &CommandTextChanged, cx| {
                workspace.history_query = field.read(cx).value().to_lowercase();
                workspace.history_view_dirty = true;
                cx.notify();
            },
        ));
        workspace.history_search = Some(field);
    }

    let view = workspace.history_view.clone();
    let selection = workspace.history_selection_snapshot.clone();
    let reveal = workspace.history_reveal;
    let mono = mono_family(&workspace.settings.appearance.font_family);
    let weak = cx.weak_entity();
    let ui = *ui;
    let has_selection = !selection.is_empty();
    let selected_count = selection.len();
    let table_empty = workspace.history.is_empty();

    // 列表区：空表/无匹配两种空态文案；否则虚拟化列表（行等高 44px）。
    // 列表区：空表/无匹配两种空态文案；否则虚拟化列表（行等高 44px）。
    // 高度必须落在 uniform_list 自身（flex_1 + min_h(0)、外层 flex-col）：
    // 它是 taffy 叶子、不由子元素撑高——Auto 尺寸 + 无高度样式会得到 0 高、
    // 一行都不画（本阶段实测踩过）。
    let list_area = div()
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .child(if view.is_empty() {
            if table_empty {
                sidebar_empty(
                    "还没有命令历史",
                    "在终端里键入并回车的命令会记录在这里",
                    &ui,
                )
                .into_any_element()
            } else {
                sidebar_empty("没有匹配的命令", "换个搜索词，或输入服务器名按来源筛", &ui)
                    .into_any_element()
            }
        } else {
            uniform_list("history-list", view.len(), move |range, _window, _cx| {
                range
                    .filter_map(|index| {
                        let row = view.get(index)?;
                        Some(history_row(
                            weak.clone(),
                            row.clone(),
                            selection.contains(&row.id),
                            reveal,
                            mono.clone(),
                            &ui,
                        ))
                    })
                    .collect::<Vec<_>>()
            })
            .with_sizing_behavior(ListSizingBehavior::Auto)
            .flex_1()
            .min_h(px(0.0))
            .into_any_element()
        });

    gpui::div()
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .px_2()
        .pb_3()
        // 搜索框（懒建于上方；debug_selector 供测试取界）+ 右侧 ✕ 清空钮：
        // 有搜索词才显示，一键还原全量列表。set_value 不发 CommandTextChanged
        // （不伪造编辑事件），故订阅之外直接复位 history_query 并置脏重建；
        // 清空后焦点归还输入框（继续输入是高频后续动作）。
        .child(
            div()
                .debug_selector(|| "history-search".into())
                .pb_1()
                .flex()
                .items_center()
                .gap_1()
                .when_some(workspace.history_search.clone(), |bar, field| {
                    bar.child(div().flex_1().min_w(px(0.0)).child(field))
                })
                .when(!workspace.history_query.is_empty(), |bar| {
                    bar.child(
                        sidebar_icon_button(
                            "history-search-clear",
                            "icons/close.svg",
                            ui.accent,
                            None,
                            &ui,
                            "清空搜索",
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _event, window, cx| {
                                cx.stop_propagation();
                                if let Some(field) = this.history_search.clone() {
                                    field.update(cx, |field, cx| field.set_value("", cx));
                                    field.read(cx).focus_handle().focus(window);
                                }
                                this.history_query.clear();
                                this.history_view_dirty = true;
                                cx.notify();
                            }),
                        ),
                    )
                }),
        )
        // 工具行
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(div().flex_1().min_w(px(0.0)).child(setting_button_keyed(
                    &ui,
                    "history-select-all",
                    "全部选择",
                    false,
                    cx.listener(|this, _event, _window, cx| this.history_select_all(cx)),
                )))
                .child(div().flex_1().min_w(px(0.0)).child(setting_button_keyed(
                    &ui,
                    "history-reveal",
                    "显示原文",
                    workspace.history_reveal,
                    cx.listener(|this, _event, _window, cx| this.history_toggle_reveal(cx)),
                ))),
        )
        .child(panel_caption("填入不执行；执行立即发送整行", &ui))
        // 动作行 A
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .pt_1()
                .child(
                    sidebar_icon_button(
                        "history-fill",
                        "icons/pen.svg",
                        ui.accent,
                        Some("history-fill"),
                        &ui,
                        "填入（不执行）",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _event, window, cx| this.history_fill(window, cx)),
                    ),
                )
                .child(
                    sidebar_icon_button(
                        "history-run",
                        "icons/play.svg",
                        ui.accent,
                        Some("history-run"),
                        &ui,
                        "执行",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _event, window, cx| this.history_run(window, cx)),
                    ),
                )
                .child(
                    sidebar_icon_button(
                        "history-copy",
                        "icons/copy.svg",
                        ui.accent,
                        Some("history-copy"),
                        &ui,
                        "复制",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _event, _window, cx| this.history_copy(cx)),
                    ),
                )
                .child(
                    sidebar_icon_button(
                        "history-delete",
                        "icons/trash.svg",
                        ui.danger,
                        Some("history-delete"),
                        &ui,
                        "删除",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _event, _window, cx| this.history_delete(cx)),
                    ),
                ),
        )
        // 动作行 B：主操作占满一行，清空随后
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .pt_1()
                .child(
                    ui_button(
                        "history-save-workflow",
                        format!("存为工作流 ({selected_count})"),
                        ButtonKind::Primary,
                        &ui,
                        !has_selection,
                        cx.listener(|this, _event, window, cx| {
                            this.history_save_as_workflow(window, cx)
                        }),
                    )
                    .flex_1()
                    .min_w(px(0.0)),
                )
                .child(ui_button(
                    "history-clear",
                    "清空",
                    ButtonKind::Secondary,
                    &ui,
                    false,
                    cx.listener(|this, _event, _window, cx| this.history_clear(cx)),
                )),
        )
        .child(list_area)
}

/// 单条历史行（44px 等高，uniform_list 虚拟化要求）：第一行勾选框 + 来源 +
/// 相对时间 + 敏感小标；第二行等宽单行截断的命令（默认打码显示）。
fn history_row(
    view: gpui::WeakEntity<WorkspaceView>,
    row: Arc<HistoryRowData>,
    selected: bool,
    reveal: bool,
    mono: SharedString,
    ui: &UiPalette,
) -> gpui::Div {
    let now = unix_time_secs();
    let display = row.display_text(reveal);
    let masked = row.is_masked();
    let row_id = row.id;
    let source_label = row.source_label.clone();
    div()
        .debug_selector(move || format!("history-row-{row_id}"))
        // uniform_list 以 Definite 可用宽逐项布局，auto 宽会收缩到内容宽；
        // 行底色要铺满列表必须显式 w_full。
        .w_full()
        .h(px(44.0))
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(2.0))
        .px_2()
        .cursor_pointer()
        .bg(if selected {
            ui.selected_bg
        } else {
            ui.terminal_bg
        })
        .hover(|style| {
            style.bg(if selected {
                ui.selected_bg
            } else {
                ui.hover_bg
            })
        })
        .on_mouse_down(
            MouseButton::Left,
            move |_event: &MouseDownEvent, _window, cx| {
                cx.stop_propagation();
                let _ = view.update(cx, |workspace, cx| workspace.history_row_click(row_id, cx));
            },
        )
        .child(
            gpui::div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    gpui::div()
                        .text_size(px(11.0))
                        .text_color(ui.text_secondary)
                        .child(if selected { "☑" } else { "☐" }),
                )
                .child(
                    gpui::div()
                        .max_w(px(72.0))
                        .text_size(px(11.0))
                        .text_color(ui.text_secondary)
                        .truncate()
                        .child(source_label),
                )
                .child(gpui::div().flex_1())
                .when(masked, |line| {
                    line.child(
                        gpui::div()
                            .text_size(px(10.0))
                            .text_color(ui.warning)
                            .child("疑似敏感"),
                    )
                })
                .child(
                    gpui::div()
                        .text_size(px(11.0))
                        .text_color(ui.text_muted)
                        .child(relative_time_label(row.ts, now)),
                ),
        )
        .child(
            gpui::div()
                .font_family(mono)
                .text_size(px(12.0))
                .text_color(ui.text)
                .truncate()
                .child(display),
        )
}

impl WorkspaceView {
    /// 点击历史行：切换选中（点击顺序即选择顺序），并复位删除确认。
    pub(super) fn history_row_click(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(position) = self.history_selection.iter().position(|item| *item == id) {
            self.history_selection.remove(position);
        } else {
            self.history_selection.push(id);
        }
        self.history_delete_confirm = false;
        self.refresh_history_selection_snapshot();
        cx.notify();
    }

    /// 「全部选择」= 当前过滤结果（history_view）的全部 id，按视图顺序。
    pub(super) fn history_select_all(&mut self, cx: &mut Context<Self>) {
        self.history_selection = self.history_view.iter().map(|row| row.id).collect();
        self.history_delete_confirm = false;
        self.refresh_history_selection_snapshot();
        cx.notify();
    }

    /// 「显示原文」会话级开关（不持久化）：填入/执行/复制始终用原文。
    pub(super) fn history_toggle_reveal(&mut self, cx: &mut Context<Self>) {
        self.history_reveal = !self.history_reveal;
        cx.notify();
    }

    fn refresh_history_selection_snapshot(&mut self) {
        self.history_selection_snapshot = Arc::new(self.history_selection.clone());
    }

    /// 选中条目（按点击顺序；id 已不在表里时跳过——删除/清空后选择残留）。
    ///
    /// 先对整表建一次 id 索引再按选择序取条目：全选 1 万条时复制 / 存为
    /// 工作流的每次点击是 O(表长 + 选择数)，逐条 `find` 的 O(选择数 × 表长)
    /// 在上限场景是 10^8 量级比较。
    pub(crate) fn history_selected_entries(&self) -> Vec<HistoryEntry> {
        let by_id: std::collections::HashMap<u64, &HistoryEntry> = self
            .history
            .entries()
            .iter()
            .map(|entry| (entry.id, entry))
            .collect();
        self.history_selection
            .iter()
            .filter_map(|id| by_id.get(id).copied())
            .cloned()
            .collect()
    }

    /// 「填入」「执行」共用的前置检查：恰一条 + 有焦点窗格 + 窗格运行中。
    /// Ok 返回 (窗格, 不带换行的命令原文)。
    pub(crate) fn history_fill_plan(&self) -> Result<(super::PaneId, String), &'static str> {
        let entries = self.history_selected_entries();
        if entries.len() != 1 {
            return Err("请只选择一条命令");
        }
        let text = entries[0].text.clone();
        let Some((pane_id, pane)) = self.focused_pane_entry() else {
            return Err("没有可用的窗格");
        };
        if !matches!(pane.status, TabStatus::Running) {
            return Err("窗格已退出");
        }
        Ok((pane_id, text))
    }

    /// 填入焦点窗格的输入行（不自动执行）：写入走与粘贴同语义的
    /// `TerminalView::paste_input`——先按「其它键」标起点再 pty_write、不带
    /// 换行，之后追加键入再回车才入史为完整命令。不得改用 send_text：它直写
    /// pty_write、绕过采集引擎，填入后追加的部分会被单独记成残缺命令。
    pub(super) fn history_fill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (pane_id, text) = match self.history_fill_plan() {
            Ok(plan) => plan,
            Err(message) => {
                self.show_server_error_toast(message, cx);
                return;
            }
        };
        let Some(pane) = self.pane(pane_id) else {
            return;
        };
        let terminal = pane.terminal.clone();
        terminal.update(cx, |terminal, _cx| terminal.paste_input(text.as_bytes()));
        self.focus_pane(pane_id, window, cx);
    }

    /// 直接执行（不自动填充输入行）：send_command_to_pane 发整行（命令面板
    /// 下发同款口径，不入史）。
    pub(super) fn history_run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (pane_id, text) = match self.history_fill_plan() {
            Ok(plan) => plan,
            Err(message) => {
                self.show_server_error_toast(message, cx);
                return;
            }
        };
        // 历史「执行」：默认发送整行并回车执行；设置关闭自动回车时只敲入
        // 命令（回车交给用户——长命令先目检再提交）
        let submit = self.settings.appearance.history_auto_execute;
        self.send_command_to_pane(pane_id, text, submit, window, cx);
    }

    /// 复制全部选中（按选择顺序、换行连接）写剪贴板。None = 无选中。
    pub(crate) fn history_copy_text(&self, cx: &Context<Self>) -> Option<String> {
        let entries = self.history_selected_entries();
        if entries.is_empty() {
            return None;
        }
        let text = entries
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
        Some(text)
    }

    pub(super) fn history_copy(&mut self, cx: &mut Context<Self>) {
        match self.history_copy_text(cx) {
            Some(text) => self.show_copy_toast(text.chars().count(), cx),
            None => self.show_server_error_toast("请先选择命令", cx),
        }
    }

    /// 删除选中（两段确认）：第二次调 `HistoryLog::remove`，返回的墓碑键并入
    /// history_deleted_keys——多实例合并磁盘时跳过，防别的进程把删掉的条目
    /// 写回。落盘走 history_changed 的 2s 防抖。
    pub(super) fn history_delete(&mut self, cx: &mut Context<Self>) {
        if !self.history_delete_confirm {
            self.history_delete_confirm = true;
            cx.notify();
            return;
        }
        self.history_delete_confirm = false;
        let ids = std::mem::take(&mut self.history_selection);
        if !ids.is_empty() {
            let removed = self.history.remove(&ids);
            self.history_deleted_keys.extend(removed);
            self.refresh_history_selection_snapshot();
            self.history_changed(cx);
            return;
        }
        self.refresh_history_selection_snapshot();
        cx.notify();
    }

    /// 清空历史（两段确认，与设置卡「清空历史」共用同一标志）：复用
    /// clear_history（clear + 清墓碑 + 立即同步落盘 + toast），并清掉选择。
    pub(super) fn history_clear(&mut self, cx: &mut Context<Self>) {
        if !self.history_clear_confirm {
            self.history_clear_confirm = true;
            cx.notify();
            return;
        }
        self.history_clear_confirm = false;
        self.history_selection.clear();
        self.refresh_history_selection_snapshot();
        self.clear_history(cx);
    }

    /// 「存为工作流」：空选择 toast；超过 MAX_STEPS_PER_WORKFLOW toast；否则
    /// 开预填编辑弹窗（每条命令一步，顺序 = 点击选择顺序）。
    pub(super) fn history_save_as_workflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.history_selected_entries();
        if entries.is_empty() {
            self.show_server_error_toast("请先选择命令", cx);
            return;
        }
        if entries.len() > workflows::MAX_STEPS_PER_WORKFLOW {
            self.show_server_error_toast(
                format!(
                    "工作流最多 {} 步，请减少选择",
                    workflows::MAX_STEPS_PER_WORKFLOW
                ),
                cx,
            );
            return;
        }
        let commands = entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect::<Vec<_>>();
        self.new_workflow_from_history(&commands, window, cx);
    }

    /// Esc 归还焦点（on_key_down 的搜索框早退分支调用）。
    pub(super) fn history_blur_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_active(window, cx);
    }

    /// 重建面板视图（惰性，见 history_view_dirty）：增量刷新行缓存 → 按搜索
    /// 词过滤 → 剔除已不在视图里的选中 id（保持点击顺序）→ 清脏标记。
    /// 行缓存增量更新：条目 id 单调不复用，旧行永不失效；已删条目的行顺带
    /// 清出缓存。选中集回收走视图 id 索引：全选 1 万条 + 页签常开 + 持续
    /// 录入时，逐条线性扫描是每条新命令一次 O(选中数 × 视图长)（10^8 量级
    /// 比较）的渲染期开销，建一次 HashSet 即 O(视图长 + 选中数)。
    pub(super) fn rebuild_history_view(&mut self) {
        let live: std::collections::HashSet<u64> = self
            .history
            .entries()
            .iter()
            .map(|entry| entry.id)
            .collect();
        for entry in self.history.entries() {
            self.history_rows
                .entry(entry.id)
                .or_insert_with(|| Arc::new(HistoryRowData::new(entry)));
        }
        self.history_rows.retain(|id, _| live.contains(id));
        let view: Vec<Arc<HistoryRowData>> = self
            .history
            .entries()
            .iter()
            .filter_map(|entry| self.history_rows.get(&entry.id).cloned())
            .filter(|row| matches_query(&row.text_lower, &row.source_label, &self.history_query))
            .collect();
        let view_ids: std::collections::HashSet<u64> = view.iter().map(|row| row.id).collect();
        self.history_selection.retain(|id| view_ids.contains(id));
        self.refresh_history_selection_snapshot();
        self.history_view = Arc::new(view);
        self.history_view_dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::super::WorkspaceView;
    use super::super::{PaneId, RightPanelTab, SshLink, WorkflowDialog, WorkflowDraftKind};
    use super::{mask_sensitive, matches_query, relative_time_label};
    use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
    use laterterm_config::ServerEntry;
    use laterterm_termview::CapturedCommand;

    /// 构造前注入默认 StartupSettings（口径同其它测试模块：避免回退读取真实配置目录）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        cx.set_global(crate::StartupSettings(crate::Settings::default()));
    }

    /// 打开工作区并打开「历史」页签。未注入 history_path：cfg(test) 下
    /// history_file() 返回 None，全部用例对真实历史路径零 IO。
    fn open_history_tab(
        cx: &mut TestAppContext,
    ) -> (Entity<WorkspaceView>, &mut VisualTestContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _window, cx| {
            view.right_panel = true;
            // 历史页签默认停用（tool_tabs 可选化）：测试要页签真实可见，
            // 先开开关，否则渲染头钳制会切回命令页
            view.settings.tool_tabs.history = true;
            view.right_panel_tab = RightPanelTab::History;
            cx.notify();
        });
        cx.run_until_parked();
        (workspace, cx)
    }

    fn captured(text: &str, prompt: &str) -> CapturedCommand {
        CapturedCommand {
            text: text.into(),
            prompt: prompt.into(),
            alt_screen: false,
        }
    }

    fn close_sessions(view: &WorkspaceView) {
        for pane in &view.panes {
            pane.session.close();
        }
    }

    /// 注入 3 条本地命令（tx → 采集泵 → 门控 → 内存表）。
    fn seed_three_local(workspace: &Entity<WorkspaceView>, cx: &mut VisualTestContext) {
        workspace.update(cx, |view, _| {
            for text in ["alpha -la", "uptime", "gamma status"] {
                let _ = view.history_tx.send((PaneId(1), captured(text, "$ ")));
            }
        });
        cx.run_until_parked();
    }

    // ---------- 纯函数单测 ----------

    /// 打码规则：普通命令不打包；`curl -u`、`--password=`、URL 内嵌凭据、
    /// `requirepass`、JWT 命中（键名保留、值换 ••••）。
    #[test]
    fn mask_sensitive_rules() {
        // 不命中 → None
        assert_eq!(
            mask_sensitive("git commit -m 'password reset logic'"),
            None,
            "「password reset」没有赋值分隔符，不得打包"
        );
        assert_eq!(mask_sensitive("mkdir -p src"), None);
        assert_eq!(mask_sensitive("ls -la"), None);

        // 命中 → Some，键名保留、值替换
        assert_eq!(
            mask_sensitive("curl -u a:b https://api.example.com"),
            Some("curl -u •••• https://api.example.com".into())
        );
        assert_eq!(
            mask_sensitive("pg_dump --password=x db"),
            Some("pg_dump --password=•••• db".into())
        );
        assert_eq!(
            mask_sensitive("git clone https://tok@h/repo"),
            Some("git clone https://••••@h/repo".into())
        );
        assert_eq!(
            mask_sensitive("CONFIG SET requirepass x"),
            Some("CONFIG SET requirepass ••••".into())
        );
        assert!(
            mask_sensitive(
                "curl -H 'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.SflKxwRJSMeKKF2QT4'"
            )
            .is_some(),
            "JWT 应命中"
        );

        // 环境变量前缀形态：关键字前后带词字符的变量名同样命中，键名保留
        // （PGPASSWORD / MYSQL_PWD / REDISCLI_AUTH 是官方文档的标准用法）。
        assert_eq!(
            mask_sensitive("PGPASSWORD=s3cret psql -h db"),
            Some("PGPASSWORD=•••• psql -h db".into())
        );
        assert_eq!(
            mask_sensitive("MYSQL_PWD=s3cret mysql -h db"),
            Some("MYSQL_PWD=•••• mysql -h db".into())
        );
        assert_eq!(
            mask_sensitive("REDISCLI_AUTH=s3cret redis-cli -h db"),
            Some("REDISCLI_AUTH=•••• redis-cli -h db".into())
        );
        assert_eq!(
            mask_sensitive("GITHUB_TOKEN=abc gh api user"),
            Some("GITHUB_TOKEN=•••• gh api user".into())
        );
    }

    /// 搜索匹配：大小写不敏感（来源标签在函数内转小写）与来源筛选。
    #[test]
    fn matches_query_case_and_source() {
        assert!(matches_query("ls -la", "本地", ""), "空搜索词放行全部");
        assert!(matches_query("systemctl status", "本地", "status"));
        assert!(
            matches_query("uptime", "Prod-Box", "prod"),
            "输入服务器名即按来源筛（不分大小写）"
        );
        assert!(!matches_query("uptime", "本地", "zzz"));
        assert!(
            !matches_query("uptime", "本地", "UP"),
            "契约：query_lower 由调用方（订阅回调）统一小写后传入"
        );
        assert!(matches_query("uptime", "本地", "up"));
    }

    /// 相对时间四段：刚刚 / 分钟 / 小时 / 天。
    #[test]
    fn relative_time_label_segments() {
        let now = 1_000_000_u64;
        assert_eq!(relative_time_label(now, now), "刚刚");
        assert_eq!(relative_time_label(now - 59, now), "刚刚");
        assert_eq!(relative_time_label(now - 60, now), "1 分钟前");
        assert_eq!(relative_time_label(now - 125, now), "2 分钟前");
        assert_eq!(relative_time_label(now - 3600, now), "1 小时前");
        assert_eq!(relative_time_label(now - 7200, now), "2 小时前");
        assert_eq!(relative_time_label(now - 86400, now), "1 天前");
        assert_eq!(relative_time_label(now - 3 * 86400, now), "3 天前");
        // 时钟回拨：未来时间戳按 0 处理
        assert_eq!(relative_time_label(now + 10, now), "刚刚");
    }

    // ---------- gpui 用例 ----------

    /// (1) 历史页签渲染：搜索框可见、视图条数正确、渲染不 panic。
    #[gpui::test]
    fn history_tab_renders_search_and_view(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        seed_three_local(&workspace, cx);
        assert!(
            cx.debug_bounds("history-search").is_some(),
            "搜索框必须渲染"
        );
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.history.len(), 3);
            assert_eq!(view.history_view.len(), 3, "无搜索词时视图 = 全表");
            assert!(!view.history_view_dirty, "打开页签已重建");
            close_sessions(view);
        });
    }

    /// (2) 依次点击行：选择顺序 = 点击顺序；再点一次取消。
    #[gpui::test]
    fn history_row_click_order_and_toggle(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        seed_three_local(&workspace, cx);
        // 视图顺序 = 最新在前：id 2(gamma) / 1(uptime) / 0(alpha)
        let ids: Vec<u64> = workspace.read_with(cx, |view, _| {
            view.history_view.iter().map(|row| row.id).collect()
        });
        assert_eq!(ids.len(), 3);
        for id in &ids {
            let selector: &'static str = Box::leak(format!("history-row-{id}").into_boxed_str());
            let bounds = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("history-row-{id} 必须渲染"));
            cx.simulate_click(bounds.center(), Modifiers::none());
            cx.run_until_parked();
        }
        workspace.read_with(cx, |view, _| {
            let texts: Vec<String> = view
                .history_selected_entries()
                .iter()
                .map(|entry| entry.text.clone())
                .collect();
            assert_eq!(
                texts,
                ["gamma status", "uptime", "alpha -la"],
                "选择顺序 = 点击顺序（与视图新旧无关）"
            );
        });
        // 再点第一下点过的行 → 取消
        let first = ids[0];
        let selector: &'static str = Box::leak(format!("history-row-{first}").into_boxed_str());
        let bounds = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.history_selection.len(), 2);
            close_sessions(view);
        });
    }

    /// (3) fill 前置检查：0 条 / 2 条拒绝；1 条返回不带换行的原文与目标窗格。
    #[gpui::test]
    fn history_fill_plan_requires_single_selection(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        seed_three_local(&workspace, cx);
        workspace.update(cx, |view, _| {
            let ids: Vec<u64> = view.history.entries().iter().map(|e| e.id).collect();
            assert!(view.history_fill_plan().is_err(), "0 条选择必须拒绝");
            view.history_selection = vec![ids[0], ids[1]];
            assert_eq!(
                view.history_fill_plan().unwrap_err(),
                "请只选择一条命令",
                "2 条选择必须拒绝"
            );
            view.history_selection = vec![ids[0]];
            let (pane_id, text) = view.history_fill_plan().expect("恰一条应通过");
            assert_eq!(pane_id, PaneId(1), "目标 = 焦点窗格");
            assert!(!text.ends_with('\n'), "填入文本不带换行");
            assert_eq!(text, "gamma status", "ids[0] = 内存表最新一条");
            close_sessions(view);
        });
    }

    /// (4) 复制：全部选中按选择顺序换行连接。
    #[gpui::test]
    fn history_copy_text_joins_selection_with_newlines(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        seed_three_local(&workspace, cx);
        workspace.update(cx, |view, cx| {
            let ids: Vec<u64> = view.history.entries().iter().map(|e| e.id).collect();
            view.history_selection = vec![ids[0], ids[2]];
            let text = view.history_copy_text(cx).expect("有选中必须可复制");
            assert_eq!(text, "gamma status\nalpha -la", "按选择顺序换行连接");
            close_sessions(view);
        });
    }

    /// (5) 搜索：命令文本与来源标签都能命中（大小写不敏感），清空恢复。
    #[gpui::test]
    fn history_search_filters_by_text_and_source(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        // 本地 2 条 + SSH（服务器 prod-box）1 条
        workspace.update(cx, |view, _| {
            view.panes[0].ssh_link = Some(SshLink {
                entry: ServerEntry {
                    name: "prod-box".into(),
                    ..ServerEntry::default()
                },
                jump: Vec::new(),
                workflow: None,
            });
            let _ = view.history_tx.send((
                PaneId(1),
                captured("systemctl status nginx", "user@prod-box:~$ "),
            ));
        });
        cx.run_until_parked();
        workspace.update(cx, |view, _| {
            view.panes[0].ssh_link = None;
            let _ = view.history_tx.send((PaneId(1), captured("ls -la", "$ ")));
            let _ = view.history_tx.send((PaneId(1), captured("uptime", "$ ")));
        });
        cx.run_until_parked();
        // 聚焦搜索框并输入来源名（小写保存、来源标签不分大小写）
        workspace.update_in(cx, |view, window, _cx| {
            window.activate_window();
            let field = view.history_search.clone().expect("页签已开，搜索框必建");
            field.read(_cx).focus_handle().focus(window);
        });
        cx.simulate_keystrokes("p r o d");
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.history_query, "prod");
            assert_eq!(view.history_view.len(), 1, "只留 prod-box 的命令");
            assert_eq!(view.history_view[0].text, "systemctl status nginx");
        });
        // 大小写不敏感：清空后输入大写
        cx.simulate_keystrokes("ctrl-a shift-u p t i m e");
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.history_query, "uptime");
            assert_eq!(view.history_view.len(), 1);
            assert_eq!(view.history_view[0].text, "uptime");
        });
        // 清空恢复全表
        cx.simulate_keystrokes("ctrl-a backspace");
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.history_view.len(), 3);
            close_sessions(view);
        });
    }

    /// (6) 删除与清空都需两次点击：第一次只进入确认态、数据不动。
    #[gpui::test]
    fn history_delete_and_clear_need_second_click(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        seed_three_local(&workspace, cx);
        workspace.update(cx, |view, cx| {
            view.history_select_all(cx);
            assert_eq!(view.history_selection.len(), 3);
        });
        workspace.update(cx, |view, cx| {
            view.history_delete(cx);
            assert!(view.history_delete_confirm, "第一次点击只确认");
            assert_eq!(view.history.len(), 3, "确认前数据不动");
        });
        workspace.update(cx, |view, cx| {
            view.history_delete(cx);
            assert!(!view.history_delete_confirm);
            assert!(view.history.is_empty(), "第二次点击真删");
            assert!(view.history_selection.is_empty(), "删除后清空选择");
            assert!(view.history_view_dirty, "视图待重建");
        });
        cx.run_until_parked();
        // 清空：当前已空，先注一条再走两段
        workspace.update(cx, |view, _| {
            let _ = view.history_tx.send((PaneId(1), captured("fresh", "$ ")));
        });
        cx.run_until_parked();
        workspace.update(cx, |view, cx| {
            view.history_clear(cx);
            assert!(view.history_clear_confirm, "清空第一次点击只确认");
            assert_eq!(view.history.len(), 1);
        });
        workspace.update(cx, |view, cx| {
            view.history_clear(cx);
            assert!(!view.history_clear_confirm);
            assert!(view.history.is_empty());
            close_sessions(view);
        });
    }

    /// (7) 搜索框持焦：Ctrl+T 不新建标签；Esc 后焦点回到终端、快捷键恢复。
    #[gpui::test]
    fn history_search_focus_blocks_workspace_shortcuts_until_escape(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        workspace.update_in(cx, |view, window, _cx| {
            window.activate_window();
            let field = view.history_search.clone().expect("搜索框必建");
            field.read(_cx).focus_handle().focus(window);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-t");
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.tabs.len(), 1, "搜索框持焦时 Ctrl+T 不得新建标签");
        });
        cx.simulate_keystrokes("ctrl-j");
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.tabs[0].layout.leaf_count(),
                1,
                "搜索框持焦时 Ctrl+J 不得分屏"
            );
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        workspace.update_in(cx, |view, window, cx| {
            assert!(
                view.focused_terminal()
                    .read(cx)
                    .focus_handle()
                    .is_focused(window),
                "Esc 后焦点回到窗格"
            );
        });
        cx.simulate_keystrokes("ctrl-t");
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.tabs.len(), 2, "焦点归还后 Ctrl+T 恢复新建标签");
            close_sessions(view);
        });
    }

    /// (8) 搜索框持焦时页签消失（收面板）：render 兜底把焦点还给窗格。
    #[gpui::test]
    fn history_focus_falls_back_to_pane_when_tab_hidden(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        workspace.update_in(cx, |view, window, _cx| {
            window.activate_window();
            let field = view.history_search.clone().expect("搜索框必建");
            field.read(_cx).focus_handle().focus(window);
        });
        cx.run_until_parked();
        // 路径一：收起面板
        workspace.update(cx, |view, cx| {
            view.right_panel = false;
            cx.notify();
        });
        cx.run_until_parked();
        workspace.update_in(cx, |view, window, cx| {
            assert!(
                view.focused_terminal()
                    .read(cx)
                    .focus_handle()
                    .is_focused(window),
                "面板收起后焦点兜底回窗格"
            );
        });
        // 路径二：切到别的页签
        workspace.update_in(cx, |view, window, cx| {
            view.right_panel = true;
            view.right_panel_tab = RightPanelTab::Commands;
            cx.notify();
            // 重新把焦点塞给搜索框（上一段兜底已把它移走）
            if let Some(field) = view.history_search.clone() {
                field.read(cx).focus_handle().focus(window);
            }
        });
        cx.run_until_parked();
        workspace.update_in(cx, |view, window, cx| {
            assert!(
                view.focused_terminal()
                    .read(cx)
                    .focus_handle()
                    .is_focused(window),
                "切页签后焦点兜底回窗格"
            );
        });
        // 焦点在终端：Ctrl+T 恢复新建标签
        cx.simulate_keystrokes("ctrl-t");
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.tabs.len(), 2);
            close_sessions(view);
        });
    }

    /// (9) 存为工作流：3 条 → 弹窗预填 Text 步（顺序 = 选择顺序）；
    /// 17 条 → 不开弹窗、只 toast。
    #[gpui::test]
    fn history_save_as_workflow_prefills_text_steps(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        seed_three_local(&workspace, cx);
        workspace.update(cx, |view, cx| view.history_select_all(cx));
        workspace.update_in(cx, |view, window, cx| {
            view.history_save_as_workflow(window, cx);
        });
        workspace.update(cx, |view, cx| {
            assert!(
                matches!(
                    view.workflow_dialog,
                    Some(WorkflowDialog::Edit { original: None })
                ),
                "历史入口 = 新建态（original None）"
            );
            assert_eq!(view.workflow_step_drafts.len(), 3);
            for draft in &view.workflow_step_drafts {
                assert_eq!(draft.kind, WorkflowDraftKind::Text);
            }
            // 文本框值按选择顺序（视图 = 最新在前）
            let texts: Vec<String> = view
                .workflow_step_drafts
                .iter()
                .map(|draft| {
                    draft
                        .text
                        .as_ref()
                        .expect("Text 步必带文本框")
                        .read(cx)
                        .value()
                        .to_owned()
                })
                .collect();
            assert_eq!(texts, ["gamma status", "uptime", "alpha -la"]);
            // 关掉弹窗还原状态
            view.close_workflow_dialog(cx);
        });
        // 17 条：不开弹窗、有 toast
        workspace.update(cx, |view, _| {
            for index in 0..17 {
                let _ = view
                    .history_tx
                    .send((PaneId(1), captured(&format!("cmd-{index:02}"), "$ ")));
            }
        });
        cx.run_until_parked();
        workspace.update(cx, |view, cx| view.history_select_all(cx));
        workspace.update_in(cx, |view, window, cx| {
            view.history_save_as_workflow(window, cx);
        });
        workspace.read_with(cx, |view, _| {
            assert!(view.workflow_dialog.is_none(), "超限不开弹窗");
            let toast = view
                .notice_toast
                .as_ref()
                .map(|toast| toast.text.clone())
                .unwrap_or_default();
            assert!(toast.contains("16"), "超限应有 toast: {toast}");
            close_sessions(view);
        });
    }

    /// (10) 含密码参数的条目：视图行 masked 为 Some（面板默认打码）。
    #[gpui::test]
    fn history_masked_entry_shows_masked_placeholder(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        workspace.update(cx, |view, _| {
            let _ = view.history_tx.send((
                PaneId(1),
                captured("curl -u admin:s3cret https://api.example.com", "$ "),
            ));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("history-row-0").is_some(), "行已渲染");
        workspace.read_with(cx, |view, _| {
            let row = &view.history_view[0];
            let masked = row.masked.get().expect("渲染过该行，打码已计算");
            let masked = masked.as_ref().expect("含凭据必须命中打码");
            assert!(masked.contains("••••"), "值应被打码: {masked}");
            assert!(masked.contains("curl -u"), "键名保留");
            assert!(!masked.contains("s3cret"), "口令不得出现在展示文本");
            assert_eq!(
                row.text, "curl -u admin:s3cret https://api.example.com",
                "原文不受影响"
            );
            close_sessions(view);
        });
    }

    /// (11) 存为工作流的超长前置提示：历史侧上限 8192 字、工作流单步上限
    /// MAX_TEXT_LEN(4096) 字，超长条目能进面板但保存必被 validate 拒——弹窗
    /// 顶部红字提前说明；预填照常，手动缩短后仍可保存。
    #[gpui::test]
    fn history_save_as_workflow_warns_on_oversized_text(cx: &mut TestAppContext) {
        let (workspace, cx) = open_history_tab(cx);
        let long = "a".repeat(laterterm_config::workflows::MAX_TEXT_LEN + 1);
        workspace.update(cx, |view, _| {
            let _ = view.history_tx.send((PaneId(1), captured("echo ok", "$ ")));
            let _ = view.history_tx.send((PaneId(1), captured(&long, "$ ")));
        });
        cx.run_until_parked();
        workspace.update(cx, |view, cx| view.history_select_all(cx));
        workspace.update_in(cx, |view, window, cx| {
            view.history_save_as_workflow(window, cx);
        });
        workspace.update(cx, |view, cx| {
            let error = view
                .workflow_error
                .clone()
                .expect("所选含超长命令时须有前置红字提示");
            assert!(
                error.contains("缩短"),
                "提示应说明超长条目需缩短再保存：{error}"
            );
            // 预填不受提示影响：两条 Text 步、顺序 = 选择顺序（最新在前）。
            assert_eq!(view.workflow_step_drafts.len(), 2);
            let texts: Vec<String> = view
                .workflow_step_drafts
                .iter()
                .map(|draft| {
                    draft
                        .text
                        .as_ref()
                        .expect("Text 步必带文本框")
                        .read(cx)
                        .value()
                        .to_owned()
                })
                .collect();
            assert_eq!(
                texts,
                [long, "echo ok".to_owned()],
                "超长文本原样预填，交给用户手动缩短"
            );
            view.close_workflow_dialog(cx);
            close_sessions(view);
        });
    }
}
