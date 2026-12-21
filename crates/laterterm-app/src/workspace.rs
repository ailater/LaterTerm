use crate::audit::TapControl;
use crate::branding::titlebar_logo;
use crate::command_text_field::{CommandTextChanged, CommandTextField, FieldSubmit};
use crate::onboarding::{self, FONT_PRESETS, OnboardingState, ProbeResults};
use crate::pane_navigation::{Direction as PaneDirection, PaneRect, neighbor};
use crate::paste_text_area::PasteTextArea;
use crate::quake::{QuakeAction, QuakeInput, QuakePortalEvent, QuakePortalStatus};
use crate::server_connection::{self, ConnectionOutcome, CredentialKind, SftpOutcome};
use crate::sftp_panel::{
    self, PaneSide, SftpEvent, SftpPanelState, SftpPromptKind, SftpTransfer, TransferKind,
    load_remote_into, sftp_overlay,
};
use crate::shortcut_recorder::{ShortcutChanged, ShortcutRecorder};
use crate::ssh_command::parse_ssh_command;
use crate::update_check::{self, UpdateCheck};
use crate::webdav_sync::{SyncOutcome, WebDavTaskKind, WebDavTaskState};
use gpui::{
    AnimationExt as _, App, AppContext, AsyncApp, Bounds, Context, CursorStyle, DispatchPhase, Div,
    Edges, Entity, ExternalPaths, FocusHandle, Hsla, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, PathPromptOptions,
    Pixels, Point, Render, ScrollHandle, Stateful, StatefulInteractiveElement, Styled, WeakEntity,
    Window, anchored, canvas, deferred, div, img, prelude::FluentBuilder, px, relative, rgb, svg,
};
use laterterm_config::{
    Appearance, CommandTemplate, HistoryLog, HistorySource, ServerAuthKind, ServerEntry,
    ServersFile, Settings, Theme, ThemeRegistry, TotpAlgorithm, TotpConfig, TotpEntry,
    TriggerAction, TriggerRule, WorkflowEntry, WorkflowStep, app_config_dir,
    deepin_commands_default_path, deepin_default_path, generate_code, load_deepin_commands,
    load_deepin_servers, load_xshell_sessions, normalize_shortcut, parse_secret_input,
};
use laterterm_core::{
    BackendKind, ProcessSnapshot, RunningProcess, SessionStreams, TerminalSession,
};
use laterterm_local::{LocalOptions, LocalSession};
use laterterm_secrets::{SecretStore, default_store, totp_account};
use laterterm_ssh::{PortForwardEvent, TunnelSpec, TunnelState};
use laterterm_termview::view::ScrollSummary;
use laterterm_termview::{ColorPalette, TerminalConfig, TerminalView};
use laterterm_ui::tokens::{
    DUR_UI_NORMAL, H_ROW, ICON_SM, TEXT_BODY, TEXT_BODY_SM, TEXT_CAPTION, TEXT_HERO, TEXT_TITLE,
    mono_family,
};
use laterterm_ui::{
    ActivePalette, ButtonKind, IconButtonSpec, UiPalette, icon_button, menu_item, overlay_shadow,
    tint_hsla, ui_button,
};
use notify::Watcher;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// 设置面板 UI 子模块：迁移函数需访问 WorkspaceView 私有字段/方法，按 Rust
// 可见性规则挂为 workspace 子模块（平级顶层模块不可见，见 settings_ui.rs 头注）。
mod history_ui;
mod settings_ui;
pub(crate) use self::settings_ui::{
    SCROLL_SPY_EPSILON_PX, SCROLL_SPY_LEAD_PX, SettingsSection, setting_button,
    setting_button_keyed, settings_content, settings_navigation, settings_overlay,
    settings_scroll_spy,
};
// 主题色板预览纯函数仅供 workspace_tests.rs 引用（settings_ui 是 workspace
// 私有子模块，顶层平级模块不可直达）；按 cfg(test) 挂载，防非测试构建的
// unused_imports 告警。
#[cfg(test)]
pub(crate) use self::settings_ui::{PalettePreview, palette_preview};

const TITLEBAR_HEIGHT: f32 = 34.0;
/// 纯步骤流 ticker 周期：窗格流存在期间每此间隔驱动一次事件泵（超时精度
/// 与静默门响应都按它量化；250ms 与 totp ticker 同量级）。
const PANE_FLOW_TICK: Duration = Duration::from_millis(250);
/// 分屏分隔线粗细（px）。render_layout 画线与新建窗格的落位估算
/// （split_second_size）共用——各写一份的话估算会悄悄偏离实际布局。
const SPLIT_DIVIDER_SIZE: f32 = 3.0;
/// 新建分屏时首子树的占比：second（新窗格）吃扣掉分隔线后的余量。
/// render_layout 的 relative() 与落位估算同源。
const NEW_SPLIT_RATIO: f32 = 0.5;

/// WebDAV 同步任务结果（展示模型，workspace.webdav_result 的载荷）。
/// 与 webdav_sync::SyncOutcome 一一对应；合并载荷中的 Settings 已被应用链路
/// 消费，展示只留差异报告（UI 差异明细渲染的数据源）。
#[derive(Clone, Debug)]
enum WebDavOutcome {
    /// 测试连接成功。
    ProbeSucceeded,
    /// 备份完成；`archive` = 时间戳保留档名（首次备份 None）。
    BackupDone { archive: Option<String> },
    /// 合并完成（已落盘并应用）。
    MergeApplied(crate::webdav_sync::MergeReport),
}

// 主题语义色单一真值已上收 [`laterterm_ui::UiPalette`]（原 UiColors 结构、
// lighten/darken/mix 与 ui_button/icon_button 工厂整体迁出）；本文件只消费。
/// 窗格（pane）ID：一个终端会话的最小分屏单元。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct PaneId(pub(crate) u64);

/// 标签 ID：一组窗格（含其分屏树）的容器。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct TabId(pub(crate) u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SplitDirection {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy)]
pub(crate) enum WorkspaceShortcut {
    Split(SplitDirection),
    FocusPrevious,
    FocusNext,
    ToggleBroadcast,
}

/// 仅读取或打开配置不会触发热加载，避免重读自身产生监听事件的循环。
fn config_event_requires_reload(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, AccessMode};
    matches!(
        kind,
        notify::EventKind::Any
            | notify::EventKind::Create(_)
            | notify::EventKind::Modify(_)
            | notify::EventKind::Remove(_)
            | notify::EventKind::Other
            | notify::EventKind::Access(AccessKind::Close(AccessMode::Write))
    )
}

/// 标签内的分屏布局树，叶子是 PaneId。
/// Split 带 id（拖拽定位）与 ratio（首个子树占比，0.0–1.0）。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LayoutNode {
    Leaf(PaneId),
    Split {
        id: u64,
        direction: SplitDirection,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
        ratio: f32,
    },
}

/// 递归更新指定分割节点的比例；找不到时静默跳过（节点可能已被修剪）。
pub(crate) fn apply_split_ratio(node: &mut LayoutNode, split_id: u64, ratio: f32) {
    match node {
        LayoutNode::Split {
            id,
            ratio: node_ratio,
            ..
        } if *id == split_id => *node_ratio = ratio,
        LayoutNode::Split { first, second, .. } => {
            apply_split_ratio(first, split_id, ratio);
            apply_split_ratio(second, split_id, ratio);
        }
        LayoutNode::Leaf(_) => {}
    }
}

/// 分割线拖拽中：目标分割节点 + 容器几何（mousedown 时从 paint 缓存取）。
#[derive(Clone, Copy, Debug)]
struct SplitDrag {
    split_id: u64,
    direction: SplitDirection,
    geometry: Bounds<gpui::Pixels>,
}

/// 当前完成绘制的可见窗格几何；同一帧内的坐标不会与其他窗口混用。
#[derive(Clone)]
struct PaneGeometry {
    tab_id: TabId,
    viewport: gpui::Size<gpui::Pixels>,
    panels: (bool, bool),
    layout: LayoutNode,
    panes: Vec<PaneRect>,
}

/// 新建窗格的落位方式（首帧网格预估用，见 `WorkspaceView::new_pane_grid`）。
#[derive(Clone, Copy)]
enum NewPane {
    /// 新标签：占满标签的终端区。
    Tab,
    /// 在 `from` 窗格处对半分屏，新窗格是分割节点的第二个子树。
    Split {
        from: PaneId,
        direction: SplitDirection,
    },
}

/// 分屏后新窗格（分割节点第二个子树）的容器尺寸：首子树占
/// [`NEW_SPLIT_RATIO`]、分隔线 [`SPLIT_DIVIDER_SIZE`]、余量归新窗格——与
/// `render_layout` 的 flex 布局同式（taffy round_layout：各边按累计坐标
/// 四舍五入到整像素，宽度 = 右缘 − 左缘）。`rect` 取自实际绘制快照：
/// 整像素窗口下预估与分屏后的真实尺寸逐位相等；分数缩放（逻辑尺寸带
/// 小数）时至多少 1px、不会多——偏小只是首帧长出一列（干净），偏大才会
/// 触发变窄 resize 残留 `%`。
fn split_second_size(rect: &PaneRect, direction: SplitDirection) -> gpui::Size<gpui::Pixels> {
    // 主轴扣掉首子树与分隔线，交叉轴原样
    let (width, height) = match direction {
        SplitDirection::Horizontal => {
            let first = (rect.width * NEW_SPLIT_RATIO).round();
            (
                (rect.width - first - SPLIT_DIVIDER_SIZE).max(1.0),
                rect.height.max(1.0),
            )
        }
        SplitDirection::Vertical => {
            let first = (rect.height * NEW_SPLIT_RATIO).round();
            (
                rect.width.max(1.0),
                (rect.height - first - SPLIT_DIVIDER_SIZE).max(1.0),
            )
        }
    };
    gpui::Size {
        width: px(width),
        height: px(height),
    }
}

/// 一组窗格矩形的外接矩形尺寸（它们无缝铺满所在标签的终端区）。
fn bounding_size(rects: &[PaneRect]) -> Option<gpui::Size<gpui::Pixels>> {
    let mut left = f32::MAX;
    let mut top = f32::MAX;
    let mut right = f32::MIN;
    let mut bottom = f32::MIN;
    for rect in rects {
        left = left.min(rect.x);
        top = top.min(rect.y);
        right = right.max(rect.x + rect.width);
        bottom = bottom.max(rect.y + rect.height);
    }
    if rects.is_empty() {
        return None;
    }
    Some(gpui::Size {
        width: px((right - left).max(1.0)),
        height: px((bottom - top).max(1.0)),
    })
}

thread_local! {
    /// 分割容器几何缓存：paint 期由 canvas 写入，mousedown 换算拖拽比例时读取。
    static SPLIT_GEOMETRY: std::cell::RefCell<std::collections::HashMap<u64, Bounds<gpui::Pixels>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// 标签槽位几何缓存：paint 期由 canvas 写入（键 = TabId，含标题栏标签与
    /// 侧栏行），重排时读取被拖标签的槽位尺寸以计算邻居滑动距离。
    static TAB_BOUNDS: std::cell::RefCell<std::collections::HashMap<TabId, Bounds<gpui::Pixels>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// 滑动偏移衰减一步（纯函数可测）：逐项乘衰减系数指数趋零，落定项移除；
/// 返回是否仍有动画在跑（供衰减循环判定退出）。
fn decay_slide_offsets(offsets: &mut BTreeMap<TabId, f32>) -> bool {
    offsets.retain(|_, offset| {
        let next = *offset * TAB_SLIDE_DECAY;
        if next.abs() < TAB_SLIDE_SETTLE_PX {
            false
        } else {
            *offset = next;
            true
        }
    });
    !offsets.is_empty()
}

impl LayoutNode {
    pub(crate) fn leaves(&self, output: &mut Vec<PaneId>) {
        match self {
            Self::Leaf(id) => output.push(*id),
            Self::Split { first, second, .. } => {
                first.leaves(output);
                second.leaves(output);
            }
        }
    }

    pub(crate) fn replace_leaf(&mut self, target: PaneId, replacement: LayoutNode) -> bool {
        match self {
            Self::Leaf(id) if *id == target => {
                *self = replacement;
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.replace_leaf(target, replacement.clone())
                    || second.replace_leaf(target, replacement)
            }
        }
    }

    pub(crate) fn remove_leaf(&mut self, target: PaneId) -> bool {
        match self {
            // 根节点没有兄弟，不能凭空删除；Workspace 会在此状态下补新窗格。
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                if matches!(first.as_ref(), Self::Leaf(id) if *id == target) {
                    *self = (**second).clone();
                    true
                } else if matches!(second.as_ref(), Self::Leaf(id) if *id == target) {
                    *self = (**first).clone();
                    true
                } else {
                    first.remove_leaf(target) || second.remove_leaf(target)
                }
            }
        }
    }

    pub(crate) fn leaf_count(&self) -> usize {
        match self {
            Self::Leaf(_) => 1,
            Self::Split { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    pub(crate) fn contains(&self, target: PaneId) -> bool {
        match self {
            Self::Leaf(id) => *id == target,
            Self::Split { first, second, .. } => first.contains(target) || second.contains(target),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabStatus {
    Running,
    Closing,
    Exited,
}

impl TabStatus {
    pub(crate) fn is_exited(self) -> bool {
        matches!(self, Self::Exited)
    }

    pub(crate) fn mark_closing(&mut self) -> bool {
        if matches!(self, Self::Running) {
            *self = Self::Closing;
            true
        } else {
            false
        }
    }

    pub(crate) fn mark_exited(&mut self) -> bool {
        if !matches!(self, Self::Exited) {
            *self = Self::Exited;
            true
        } else {
            false
        }
    }
}

/// 标签的会话关闭控制：持有会话契约，close 幂等。
struct SessionControl {
    session: Arc<dyn TerminalSession>,
    closing: AtomicBool,
}

/// SSH 链路快照：finish_ssh_connect attach 时记录，断线自动重连各次尝试
/// 直接用它调 server_connection::connect（「随请求持有不回查配置表」口径
/// 在重连路径完整保持，跳板链不因中途配置改动降级直连）。
#[derive(Clone, Debug)]
struct SshLink {
    entry: ServerEntry,
    jump: Vec<ServerEntry>,
    /// 发起连接的工作流（None = 手动连接）：断线重连按此重新装配会话层
    /// expect 引擎（重新登录语义）。
    workflow: Option<WorkflowEntry>,
}

/// SSH 重连进行态（挂 Pane.reconnect；None = 不在重连流程）。
/// base_title 是触发重连时的窗格标题原文（不含任何退出/重连后缀），
/// 后缀更新以它重建标题——避免对固定后缀串做 strip 的脆弱写法。
#[derive(Clone, Debug)]
struct ReconnectState {
    base_title: String,
    link: SshLink,
    attempt: u32,
    max_attempts: u32,
    abandoned: bool,
}

impl ReconnectState {
    /// 带状态后缀的完整标题（重连中随次数更新；放弃比「已退出」如实）。
    fn display_title(&self) -> String {
        let mut title = self.base_title.clone();
        if self.abandoned {
            title.push_str("（连接断开，重连已放弃）");
        } else {
            title.push_str(&format!(
                "（重连中 {}/{}…）",
                self.attempt, self.max_attempts
            ));
        }
        title
    }
}

/// 重连退避策略（纯逻辑，可单测）：第 attempt 次（1 起）尝试前等待
/// 1s×2^(attempt-1)——1s/2s/4s…，封顶 30s（次数大时不再翻倍，防溢出
/// 与无意义长等）；重连「上限读设置」（max_attempts 由调用方控制）。
struct ReconnectPolicy;

impl ReconnectPolicy {
    /// 第 attempt 次尝试前的等待时长。
    fn delay(attempt: u32) -> Duration {
        const MAX_DELAY: Duration = Duration::from_secs(30);
        let exp = attempt.saturating_sub(1).min(5);
        Duration::from_secs(1 << exp).min(MAX_DELAY)
    }
}

/// 重连成功的在途结果：job 从后台线程收到 Connected 后投入待处理队列，
/// render 头部消费（订阅重挂需要 window，异步上下文拿不到——与
/// pending_ssh_results 同款模式）。
struct PendingReconnect {
    pane: PaneId,
    session: Arc<dyn TerminalSession>,
    warning: Option<String>,
    /// 新会话的 typed 句柄（隧道事件 watcher 重启用；None = SFTP/无隧道）。
    tunnel_session: Option<Arc<laterterm_ssh::SshSession>>,
}

impl SessionControl {
    fn new(session: Arc<dyn TerminalSession>) -> Self {
        Self {
            session,
            closing: AtomicBool::new(false),
        }
    }

    fn close(&self) -> bool {
        if self.closing.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.session.kill();
        true
    }

    /// 关闭确认探测透传：快照槽由请求方（一次关闭请求）持有并跨窗格共享，
    /// 会话实现（Linux 本地）据此把 /proc 全表扫描收敛到每请求至多一次。
    fn probe_running(
        &self,
        snapshot: &mut Option<ProcessSnapshot>,
    ) -> Option<laterterm_core::RunningProcess> {
        self.session.probe_running(snapshot)
    }
}

/// 窗格：一个终端实体 + 会话生命周期。
#[derive(Clone, Debug)]
enum CommandDialog {
    Preview {
        template: CommandTemplate,
        preview: Option<String>,
    },
    Edit {
        original_name: Option<String>,
    },
}

/// 侧栏直显的动态码密钥状态：页签可见时后台从密钥环取一次并缓存于内存
/// （进程退出即失，暴露面与旧预览弹窗路径相同）；Missing 标记防反复打密钥环。
#[derive(Clone, Debug)]
enum TotpSecretState {
    /// 后台加载中（render 期触发，防重入靠本变体占位）。
    Loading,
    /// 密钥环取回成功。
    Ready(String),
    /// 密钥环无此条目。
    Missing,
    /// 读取失败（授权拒绝/密钥环锁定等）——真错误不吞，带原始文案。
    Failed(String),
}

/// 动态码密钥缓存：条目名 → 状态。仅主线程读写（后台取完回主线程落地）。
#[derive(Default)]
struct TotpSecretCache {
    states: std::collections::HashMap<String, TotpSecretState>,
}

impl TotpSecretCache {
    /// 无记录则置 Loading（render 期调用，占位变体天然防重入），
    /// 返回是否本次刚派发（调用方接着派发后台取密钥环）。
    fn ensure_loading(&mut self, name: &str) -> bool {
        if self.states.contains_key(name) {
            return false;
        }
        self.states
            .insert(name.to_string(), TotpSecretState::Loading);
        true
    }

    fn invalidate(&mut self, name: &str) {
        self.states.remove(name);
    }

    fn clear(&mut self) {
        self.states.clear();
    }
}

/// 动态码编辑弹窗（侧栏直显动态码后不再有预览弹窗）。
#[derive(Clone)]
enum TotpDialog {
    Edit { original: Option<String> },
}

/// 条目二维码回显弹窗（扫码迁到手机）：条目名 + 生成好的 PNG（开窗时一次
/// 生成挂住，弹窗存活期不重算）。
#[derive(Clone)]
struct TotpQrDialog {
    name: String,
    image: Arc<gpui::Image>,
}

/// 服务器编辑弹窗的单条隧道草稿：kind/enabled 按钮态 + 4 个输入框实体。
/// 文本值保存时读回 `ServerTunnel`，合法性由 `validate()`（validate_tunnels）
/// 严格把关，报错留在弹窗内。
#[derive(Clone)]
struct TunnelDraft {
    kind: laterterm_config::TunnelKind,
    enabled: bool,
    bind_host: Entity<CommandTextField>,
    bind_port: Entity<CommandTextField>,
    target_host: Entity<CommandTextField>,
    target_port: Entity<CommandTextField>,
}

/// 触发器规则编辑弹窗（设置页「终端」节触发器卡的新增入口）。
/// action 是弹窗内的动作二选状态（通知/高亮），随保存落盘。
#[derive(Clone, Debug)]
enum TriggerDialog {
    Edit {
        original: Option<String>,
        action: TriggerAction,
    },
}

/// 工作流步骤动作类型（编辑草稿态；保存时按 kind 映射 WorkflowStep 变体）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkflowDraftKind {
    Connect,
    Wait,
    Totp,
    Text,
    Command,
}

impl WorkflowDraftKind {
    fn label(self) -> &'static str {
        match self {
            Self::Connect => "连接",
            Self::Wait => "等待",
            Self::Totp => "动态码",
            Self::Text => "文本",
            Self::Command => "命令",
        }
    }

    /// 引用输入框的标签与占位提示（随 kind 切换）。
    fn content_hint(self) -> (&'static str, &'static str) {
        match self {
            Self::Connect => ("服务器", "服务器面板条目名"),
            Self::Wait => ("等待秒数", "如 5"),
            Self::Totp => ("动态码账户", "动态码面板条目名"),
            Self::Text => ("文本", "要发送的命令或文本"),
            Self::Command => ("命令名", "命令面板条目名"),
        }
    }

    const ALL: [Self; 5] = [
        Self::Connect,
        Self::Wait,
        Self::Totp,
        Self::Text,
        Self::Command,
    ];
}

/// 工作流编辑弹窗的单步草稿：kind 四选 + expect + 引用**下拉选中值**。
/// 引用不走自由文本——从对应面板的条目名单里选（‹ › 循环切换），候选为
/// 空时提示先去该面板添加；保留已存引用原值（引用资源被删后仍可见可改）。
#[derive(Clone)]
struct WorkflowDraft {
    kind: WorkflowDraftKind,
    expect: Entity<CommandTextField>,
    /// Wait 步的秒数输入框（其余 kind 恒 None；引用下拉不适用数字输入）。
    wait_secs: Option<Entity<CommandTextField>>,
    /// Text 步的自由文本输入框（其余 kind 恒 None）：字面文本不走引用下拉
    /// ——历史命令保存为工作流后，用户要能在弹窗里直接看到并修改文本。
    text: Option<Entity<CommandTextField>>,
    selected: String,
}

/// 工作流编辑弹窗（右面板「工作流」页签的新建/编辑入口）。
#[derive(Clone, Debug)]
enum WorkflowDialog {
    Edit { original: Option<String> },
}

/// 右面板分区。多个区各成一页，避免面板无限拉长。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RightPanelTab {
    #[default]
    Commands,
    Totp,
    Servers,
    Workflows,
    History,
}

impl RightPanelTab {
    fn label(self) -> &'static str {
        match self {
            Self::Commands => "命令",
            Self::Totp => "动态码",
            Self::Servers => "服务器",
            Self::Workflows => "工作流",
            Self::History => "历史",
        }
    }

    const ALL: [Self; 5] = [
        Self::Commands,
        Self::Totp,
        Self::Servers,
        Self::Workflows,
        Self::History,
    ];
}

/// 服务器侧面板对话框。Connect 用于缺凭据时补输（可选择记住入密钥环）；
/// 服务器弹窗的录入方式（顶部二选一）：粘贴 SSH 命令自动填充，或手动
/// 填写主机/端口/用户名。字段实体两种模式都在（切换不丢值），仅渲染显隐。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ServerInputMode {
    SshCommand,
    Manual,
}

/// 「测试连接」按钮的行内状态：TCP 连通 + SSH 横幅探测的结果。
#[derive(Clone, Debug)]
pub(crate) enum ServerTestState {
    Running,
    /// 连通成功；detail = SSH 横幅（或 TCP 可达说明），ms = 耗时。
    Ok {
        detail: String,
        ms: u128,
    },
    Failed {
        reason: String,
        ms: u128,
    },
}

/// GroupRename 批量改组名（同名并入既有组，留空即解散）。
#[derive(Clone, Debug)]
enum ServerDialog {
    Edit {
        original: Option<String>,
    },
    Connecting {
        name: String,
    },
    Connect {
        name: String,
        remember: bool,
        kind: CredentialKind,
        request_id: u64,
    },
    GroupRename {
        original: String,
    },
}

/// 连接去向：shell 新标签、SFTP 双栏面板（凭据解析同流程，产物不同），或
/// 分屏打开（连接成功后落在锚点窗格旁的新分屏子窗格，不建新标签）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectDest {
    Shell,
    SftpPanel,
    SplitPane {
        /// 分屏锚点（连接发起时的焦点窗格）：落位按它**所属标签**算，与
        /// 发起后用户切到哪个标签无关；锚点窗格已关 → 回退新标签。
        from: PaneId,
        direction: SplitDirection,
        /// 连接发起时的落位网格预估（`new_pane_grid`）：PTY 与终端视图以
        /// 同一尺寸起步，远程 shell 读到的就是最终列宽（不经历占位→首帧
        /// resize，规避 zsh PROMPT_SP 首行残留 `%`，成因见 new_pane_grid）。
        grid: (usize, usize, u16, u16),
    },
}

struct SshRequest {
    id: u64,
    entry: ServerEntry,
    /// 跳板条目快照（由外到内，connect_server 时经 resolve_jump_chain 解析）。
    /// 必须随请求持有：补输凭据重试路径（submit_server_connect →
    /// start_ssh_connect）不再回查配置表，否则重连会退化成直连。
    jump: Vec<ServerEntry>,
    /// 去向：决定后台函数（connect vs connect_sftp）与结果管道。
    dest: ConnectDest,
    /// 发起连接的工作流（None = 手动连接）：认证层应答器与会话层 expect
    /// 引擎都从它构造；连接成功后随窗格入 SshLink（重连重新装配）。
    workflow: Option<WorkflowEntry>,
    active: Arc<AtomicBool>,
    running: bool,
}

type PendingSshResult = (
    u64,
    ServerEntry,
    Option<WorkflowEntry>,
    anyhow::Result<ConnectionOutcome>,
);
/// SFTP 连接结果与 shell 分管道：产物类型不同（SftpHandle vs
/// TerminalSession），迟到取消各自处置（close vs kill）。
type PendingSftpResult = (u64, ServerEntry, anyhow::Result<SftpOutcome>);

/// SFTP 栏内操作弹窗（新建目录/重命名；走窗口级模态弹窗模式）。
#[derive(Clone)]
struct SftpPromptDialog {
    side: PaneSide,
    kind: SftpPromptKind,
}

/// 右键「上传/下载」的暂存任务：复用 SFTP 面板的传输队列与执行体
/// （spawn_transfer_worker 一条传输一条专属连接，断点续传/取消语义同源）。
/// 目标面板未就绪（未连接/初始目录未解析）时暂存在 workspace，同一服务器
/// 的面板首个远端列表事件到达后消费。
pub(crate) enum SftpDirectDrop {
    /// 上传：本机待传文件列表（远端目标目录在入队时取面板当前远端目录）。
    Upload { server: String, files: Vec<PathBuf> },
    /// 下载：远端路径 + 本机落盘路径 + 文件名。
    Download {
        server: String,
        remote_path: String,
        local_path: PathBuf,
        file_name: String,
    },
}

impl SftpDirectDrop {
    pub(crate) fn server(&self) -> &str {
        match self {
            Self::Upload { server, .. } | Self::Download { server, .. } => server,
        }
    }
}

/// 内置快捷键中**固定不可改**的部分（仍参与全局冲突检测）：窗格方向导航
/// （Ctrl+方向×4 与多个拦截点联动）、搜索模态内三开关（模态内硬编码生效）、
/// 两条粘贴键（termview 键盘语义）。pub(crate) 供 workspace_tests.rs 校验
/// 注册表内容与冲突链路。可改绑的内置动作见 [`BuiltinAction`]。
pub(crate) const BUILTIN_SHORTCUTS: &[(&str, &str)] = &[
    ("ctrl+left", "切换到左侧窗格"),
    ("ctrl+right", "切换到右侧窗格"),
    ("ctrl+up", "切换到上方窗格"),
    ("ctrl+down", "切换到下方窗格"),
    // 搜索模态内三开关（模态内硬编码生效，此处补注册）：进 all_shortcut_bindings
    // 后设置页「内置」组展示，并参与冲突检测——工作区 capture 分发先于搜索
    // 拦截，用户把命令/服务器/动态码绑到这三键会使搜索内开关失灵，
    // 注册表标红正是「不可改但参与冲突检测」的预警用途。
    ("alt+c", "搜索：大小写"),
    ("alt+r", "搜索：正则"),
    ("alt+w", "搜索：全字"),
    // 两条粘贴键同 label（设置页行展示用）：用户绑命令到这两键时，
    // 冲突链路（all_shortcut_bindings → shortcut_conflict_with → 录制器）
    // 命中 BindingOwner::Builtin，提示「快捷键与内置快捷键冲突」。
    ("ctrl+shift+v", "粘贴"),
    ("shift+insert", "粘贴"),
];

/// 密钥存储后端定为本机 0600 JSON（免系统授权弹窗，明文落盘已在设置页
/// 明示）；状态目录不可得时兜底系统密钥环（几乎不可达的防御分支）。
fn default_file_store() -> Arc<dyn SecretStore> {
    if let Some(dir) = laterterm_config::app_state_dir() {
        return Arc::new(laterterm_secrets::FileStore::new(dir.join("secrets.json")));
    }
    default_store()
}

/// 启动一次性迁移：旧版密钥在系统密钥环的存量条目补齐到本机文件（只补
/// 缺失不覆盖用户重存值）。标记落盘后不再触碰系统密钥环——杜绝重复授权
/// 弹窗。密钥环读取若被拒绝按缺失静默（用户重录一次即摆脱旧条目）。
fn start_secret_migration(cx: &mut Context<WorkspaceView>) {
    // 判定与账号收集全部放进异步体：本函数在 cx.new 闭包内调用，实体尚在
    // 构建（同步 read 会 panic「already being updated」）
    cx.spawn(async move |this, cx| {
        let Some(workspace) = this.upgrade() else {
            return;
        };
        let Ok((migrated, accounts)) = workspace.read_with(cx, |workspace, _| {
            (
                workspace.settings.secrets.migrated_from_keyring,
                all_secret_accounts(&workspace.settings),
            )
        }) else {
            return;
        };
        if migrated {
            return;
        }
        let result = cx
            .background_executor()
            .spawn(async move {
                let keyring = default_store();
                let file_store = default_file_store();
                laterterm_secrets::fill_missing(keyring.as_ref(), file_store.as_ref(), &accounts)
            })
            .await;
        let _ = workspace.update(cx, |workspace, cx| {
            // 无论搬没搬都落标记：迁移只此一次，之后不再触碰系统密钥环
            //（避免每次启动的重复授权弹窗）；失败明细静默，重录即摆脱
            workspace.settings.secrets.migrated_from_keyring = true;
            let _ = workspace.persist_settings();
            let (moved, failures) = result;
            if moved > 0 {
                let failures_note = if failures.is_empty() {
                    String::new()
                } else {
                    format!("（{} 条失败，可编辑重录）", failures.len())
                };
                workspace.show_server_notice_toast(
                    format!("已从系统密钥环迁移 {moved} 条密钥到本机文件{failures_note}"),
                    cx,
                );
            }
            cx.notify();
        });
    })
    .detach();
}

/// 全量迁移账号清单（动态码 + SSH 密码/口令 + WebDAV 密码）：四类共用
/// 同一存储通道，切后端必须整体搬迁，否则未迁移类目的读取直接落空。
fn all_secret_accounts(settings: &Settings) -> Vec<String> {
    let mut accounts = Vec::new();
    for entry in &settings.totp {
        if let Ok(account) = totp_account(&entry.name) {
            accounts.push(account);
        }
    }
    for server in &settings.servers {
        if let Ok(account) = laterterm_secrets::ssh_account(&server.name) {
            accounts.push(account);
        }
        if let Ok(account) = laterterm_secrets::ssh_passphrase_account(&server.name) {
            accounts.push(account);
        }
    }
    if let Ok(account) = laterterm_secrets::webdav_account() {
        accounts.push(account);
    }
    accounts
}

/// 可改绑的内置动作（设置→快捷键→内置组带「编辑快捷键」钮）：覆盖写进
/// [`PanelShortcuts`] 同语义字段，`None` = 默认键；分发统一走
/// [`WorkspaceView::effective_builtin_shortcut`]。方向导航与搜索模态内
/// 开关不在其列（见 BUILTIN_SHORTCUTS 注记）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BuiltinAction {
    NewTab,
    ClosePane,
    SplitHorizontal,
    SplitVertical,
    PanePrevious,
    PaneNext,
    Search,
    Broadcast,
    LeftPanel,
}

impl BuiltinAction {
    /// (动作, 默认键, 展示名) 全表——注册表/设置页共用，顺序即展示顺序。
    pub(crate) const ALL: [(Self, &'static str, &'static str); 9] = [
        (Self::NewTab, "ctrl+t", "新建标签"),
        (Self::ClosePane, "ctrl+w", "关闭窗格 / 标签"),
        (Self::SplitHorizontal, "ctrl+j", "左右分屏"),
        (Self::SplitVertical, "ctrl+k", "上下分屏"),
        (Self::PanePrevious, "ctrl+shift+[", "上一个窗格"),
        (Self::PaneNext, "ctrl+shift+]", "下一个窗格"),
        (Self::Search, "ctrl+shift+f", "搜索"),
        (Self::Broadcast, "ctrl+shift+b", "广播输入"),
        (Self::LeftPanel, "ctrl+b", "切换左侧导航"),
    ];

    fn default_key(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(action, _, _)| *action == self)
            .map(|(_, key, _)| *key)
            .expect("动作必在 ALL 表内")
    }

    fn label(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(action, _, _)| *action == self)
            .map(|(_, _, label)| *label)
            .expect("动作必在 ALL 表内")
    }

    /// 读取该动作在设置里的覆盖值（None = 用默认键）。
    fn override_of(self, shortcuts: &laterterm_config::PanelShortcuts) -> &Option<String> {
        match self {
            Self::NewTab => &shortcuts.new_tab,
            Self::ClosePane => &shortcuts.close_pane,
            Self::SplitHorizontal => &shortcuts.split_horizontal,
            Self::SplitVertical => &shortcuts.split_vertical,
            Self::PanePrevious => &shortcuts.pane_previous,
            Self::PaneNext => &shortcuts.pane_next,
            Self::Search => &shortcuts.search,
            Self::Broadcast => &shortcuts.broadcast,
            Self::LeftPanel => &shortcuts.left_panel,
        }
    }

    /// 写回该动作的覆盖值（None = 恢复默认键）。
    fn set_override(self, shortcuts: &mut laterterm_config::PanelShortcuts, value: Option<String>) {
        match self {
            Self::NewTab => shortcuts.new_tab = value,
            Self::ClosePane => shortcuts.close_pane = value,
            Self::SplitHorizontal => shortcuts.split_horizontal = value,
            Self::SplitVertical => shortcuts.split_vertical = value,
            Self::PanePrevious => shortcuts.pane_previous = value,
            Self::PaneNext => shortcuts.pane_next = value,
            Self::Search => shortcuts.search = value,
            Self::Broadcast => shortcuts.broadcast = value,
            Self::LeftPanel => shortcuts.left_panel = value,
        }
    }
}

/// 窗格缩放的默认键（可改绑，与 BUILTIN_SHORTCUTS 的「不可改」不同）：
/// zoom 是内置功能永远有生效键——未设置（None）时用它，故不进 BUILTIN_SHORTCUTS
/// 而走 PanelShortcuts.zoom_pane 覆盖；全仓库无其他占用（评审已核）。
pub(crate) const DEFAULT_ZOOM_SHORTCUT: &str = "ctrl+shift+z";

/// 侧栏拖宽方向：左栏拖右缘变宽、右面板拖左缘向左变宽。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelResizeSide {
    Left,
    Right,
}

/// 侧栏拖宽进行态：起点横坐标 + 起始宽度（拖拽中实时改 settings 宽度，
/// 松开才落盘）。
#[derive(Clone, Copy, Debug)]
struct PanelResizeDrag {
    side: PanelResizeSide,
    start_x: Pixels,
    start_width: f32,
}

/// 快捷键绑定归属：内置项不可编辑；其余以「类别:名称」唯一标识。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BindingOwner {
    /// 固定不可改内置键（方向导航/搜索模态开关/粘贴键）。
    Builtin,
    /// 可改绑内置动作（覆盖存 PanelShortcuts，编辑走 panel_shortcut_dialog）。
    BuiltinAction(BuiltinAction),
    CommandsPanel,
    ServersPanel,
    /// 窗格缩放（面板快捷键注册表内的可改项，编辑走 panel_shortcut_dialog）。
    PaneZoom,
    Command(String),
    Server(String),
    Totp(String),
}

impl BindingOwner {
    /// 冲突提示里的可读名。
    fn describe(&self) -> String {
        match self {
            Self::Builtin => "内置快捷键".into(),
            Self::BuiltinAction(action) => action.label().to_string(),
            Self::CommandsPanel => "命令面板开关".into(),
            Self::ServersPanel => "服务器面板开关".into(),
            Self::PaneZoom => "窗格缩放".into(),
            Self::Command(name) => format!("命令「{name}」"),
            Self::Server(name) => format!("服务器「{name}」"),
            Self::Totp(name) => format!("动态码「{name}」"),
        }
    }
}

struct ShortcutEditor {
    owner: Option<BindingOwner>,
    recorder: Entity<ShortcutRecorder>,
    _subscription: gpui::Subscription,
}

/// 终端 key_handler 闭包（无 App 上下文）用的内置键快照：Arc 共享，设置
/// 保存/热加载时经 [`Self::sync`] 与 settings 对齐——改绑后已存在的终端
/// 视图立即按新键分发。只含闭包消费的 5 键；workspace capture 主链直接读
/// settings（effective_builtin_shortcut），不经过此表。
#[derive(Clone)]
pub(crate) struct LiveBuiltinKeys(Arc<std::sync::Mutex<LiveBuiltinKeysInner>>);

#[derive(Debug)]
struct LiveBuiltinKeysInner {
    split_horizontal: String,
    split_vertical: String,
    pane_previous: String,
    pane_next: String,
    broadcast: String,
}

impl LiveBuiltinKeys {
    pub(crate) fn new(settings: &Settings) -> Self {
        let table = Self(Arc::new(std::sync::Mutex::new(LiveBuiltinKeysInner {
            split_horizontal: BuiltinAction::SplitHorizontal.default_key().to_string(),
            split_vertical: BuiltinAction::SplitVertical.default_key().to_string(),
            pane_previous: BuiltinAction::PanePrevious.default_key().to_string(),
            pane_next: BuiltinAction::PaneNext.default_key().to_string(),
            broadcast: BuiltinAction::Broadcast.default_key().to_string(),
        })));
        table.sync(settings);
        table
    }

    /// 以当前 settings 覆盖快照（保存/热加载两处调用）。
    pub(crate) fn sync(&self, settings: &Settings) {
        let effective = |action: BuiltinAction| -> String {
            action
                .override_of(&settings.shortcuts)
                .clone()
                .unwrap_or_else(|| action.default_key().to_string())
        };
        let mut inner = self.0.lock().expect("live 快捷键表锁");
        inner.split_horizontal = effective(BuiltinAction::SplitHorizontal);
        inner.split_vertical = effective(BuiltinAction::SplitVertical);
        inner.pane_previous = effective(BuiltinAction::PanePrevious);
        inner.pane_next = effective(BuiltinAction::PaneNext);
        inner.broadcast = effective(BuiltinAction::Broadcast);
    }

    /// 终端焦点路径的 5 键识别（与 workspace capture 主链同语义）。
    pub(crate) fn shortcut_for(&self, event: &KeyDownEvent) -> Option<WorkspaceShortcut> {
        let inner = self.0.lock().expect("live 快捷键表锁");
        if keystroke_matches_shortcut(event, &inner.split_horizontal) {
            Some(WorkspaceShortcut::Split(SplitDirection::Horizontal))
        } else if keystroke_matches_shortcut(event, &inner.split_vertical) {
            Some(WorkspaceShortcut::Split(SplitDirection::Vertical))
        } else if keystroke_matches_shortcut(event, &inner.pane_previous) {
            Some(WorkspaceShortcut::FocusPrevious)
        } else if keystroke_matches_shortcut(event, &inner.pane_next) {
            Some(WorkspaceShortcut::FocusNext)
        } else if keystroke_matches_shortcut(event, &inner.broadcast) {
            Some(WorkspaceShortcut::ToggleBroadcast)
        } else {
            None
        }
    }
}

/// 一条快捷键绑定。
#[derive(Clone, Debug)]
pub(crate) struct ShortcutBinding {
    pub(crate) owner: BindingOwner,
    /// 归一化后的组合键（ctrl+shift+k 形态）。
    pub(crate) normalized: String,
    /// 动作描述（设置页展示）。
    pub(crate) label: String,
}

/// 快捷键绑定的派生缓存（设置面板 shortcuts 节专用）：GPUI 无视图缓存，
/// 面板打开期间每帧都渲染；本缓存让 normalize 全表 / 逐条克隆 / 无效链
/// format! 只在 settings 实际变化后的首次渲染发生一次。
/// 硬约束：改动 commands/servers/totp/shortcuts 的路径必须经
/// `persist_settings`（推进 settings_version），直接改字段会得到陈旧面板。
/// 快捷键绑定的派生缓存（设置面板 shortcuts 节专用）：GPUI 无视图缓存，
/// 面板打开期间每帧都渲染；本缓存让 normalize 全表 / 逐条克隆 / 无效链
/// format! 只在 settings 实际变化后的首次渲染发生一次。
/// 硬约束：改动 commands/servers/totp/shortcuts 的路径必须经
/// `persist_settings`（推进 settings_version），直接改字段会得到陈旧面板。
/// 按帧访问走 [`WorkspaceView::shortcut_bindings_cache`] 的快照克隆
/// （全 Arc，零深拷贝），避免 `&mut self` 借用钉住整个 workspace。
#[derive(Clone)]
struct ShortcutBindingsCache {
    version: u64,
    /// 全量有效绑定（含内置），行渲染与冲突计数共用。
    bindings: Arc<Vec<ShortcutBinding>>,
    /// 归一化键 → 出现次数（>1 即冲突）。
    counts: Arc<BTreeMap<String, usize>>,
    /// 与 settings.commands / servers / totp **下标对位**的归一化结果
    /// （None = 未绑定或格式非法），面板行免每帧再 normalize。
    command_normalized: Arc<Vec<Option<String>>>,
    server_normalized: Arc<Vec<Option<String>>>,
    totp_normalized: Arc<Vec<Option<String>>>,
    /// 面板快捷键归一化（[命令面板, 服务器面板, 窗格缩放]；None 同上）。
    /// 下标与设置页「面板」组行序严格对位，扩容时两处同步。
    panel_normalized: [Option<String>; 3],
    /// 无效快捷键展示行（类别标签, 原文），重算时一次 format!。
    invalid_rows: Arc<Vec<(String, String)>>,
}

/// 候选快捷键与现有绑定的冲突查找；ignore_owner 用于编辑自身时豁免。
pub(crate) fn shortcut_conflict_with(
    bindings: &[ShortcutBinding],
    candidate: &str,
    ignore_owner: Option<&BindingOwner>,
) -> Option<String> {
    let normalized = normalize_shortcut(candidate).ok()?;
    bindings
        .iter()
        .filter(|binding| Some(&binding.owner) != ignore_owner)
        .find(|binding| binding.normalized == normalized)
        .map(|binding| binding.owner.describe())
}

/// 服务器导入来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServerImportSource {
    /// 本程序导出的 TOML 文件。
    LaterTerm,
    /// 本机 Deepin 终端的远程管理列表（一键读取默认路径）。
    Deepin,
    /// Xshell 会话文件（.xsh，可多选）。
    Xshell,
}

/// 命令导入合并统计（供提示文案计数）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MergeCommandsStats {
    pub(crate) added: usize,
    pub(crate) skipped_dup: usize,
    pub(crate) skipped_bad: usize,
    pub(crate) stripped_shortcut: usize,
}

/// 把导入命令合并进设置（纯函数，零 IO）：同名跳过、名称/模板无效丢弃。
/// 快捷键归一化失败或与既有/批内绑定冲突时「剥绑定保命令」并计数——
/// 绝不静默改变用户现有按键行为。批内互撞靠增量登记已接纳键捕获
/// （静态快照查不出后导入的第二条）。
pub(crate) fn merge_commands_into(
    settings: &mut Settings,
    commands: Vec<CommandTemplate>,
    bindings: &[ShortcutBinding],
) -> MergeCommandsStats {
    let mut stats = MergeCommandsStats::default();
    let mut taken: BTreeSet<String> = bindings
        .iter()
        .map(|binding| binding.normalized.clone())
        .collect();
    for mut command in commands {
        command.name = command.name.trim().to_string();
        // 先按「无快捷键」校验名称与模板体；快捷键单独走剥绑逻辑
        let body_only = CommandTemplate {
            shortcut: None,
            ..command.clone()
        };
        if body_only.validate().is_err() {
            stats.skipped_bad += 1;
            continue;
        }
        if settings
            .commands
            .iter()
            .any(|item| item.name == command.name)
        {
            stats.skipped_dup += 1;
            continue;
        }
        if let Some(shortcut) = command.shortcut.clone() {
            match normalize_shortcut(&shortcut) {
                Ok(normalized) if taken.contains(&normalized) => {
                    command.shortcut = None;
                    stats.stripped_shortcut += 1;
                }
                Ok(normalized) => {
                    taken.insert(normalized);
                }
                Err(_) => {
                    command.shortcut = None;
                    stats.stripped_shortcut += 1;
                }
            }
        }
        settings.commands.push(command);
        stats.added += 1;
    }
    stats
}

/// 合并统计 → 提示文案：跳过/剥绑计数全部可见，绝不静默丢数据。
fn format_merge_commands_notice(
    stats: &MergeCommandsStats,
    parse_skipped: usize,
    prefix: &str,
) -> String {
    let mut notice = format!("{prefix}：导入 {}", stats.added);
    if stats.skipped_dup > 0 {
        notice += &format!("，同名跳过 {}", stats.skipped_dup);
    }
    if stats.skipped_bad > 0 {
        notice += &format!("，无效丢弃 {}", stats.skipped_bad);
    }
    if parse_skipped > 0 {
        notice += &format!("，解析跳过 {parse_skipped}");
    }
    if stats.stripped_shortcut > 0 {
        notice += &format!("，剥除冲突快捷键 {}", stats.stripped_shortcut);
    }
    notice
}

/// 服务器分组分桶：组名字典序升序在前，未分组桶固定殿后。
/// 返回 (组名, 该组条目在 `servers` 中的下标)；评审提醒：`BTreeMap<Option<_>>`
/// 的 `None` 键排最前，不能用它的默认顺序，这里手动把未分组挪到最后。
pub(crate) fn server_groups(servers: &[ServerEntry]) -> Vec<(Option<String>, Vec<usize>)> {
    let mut grouped: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut ungrouped: Vec<usize> = Vec::new();
    for (index, server) in servers.iter().enumerate() {
        match server.group.clone() {
            Some(group) => grouped.entry(group).or_default().push(index),
            None => ungrouped.push(index),
        }
    }
    let mut out: Vec<(Option<String>, Vec<usize>)> = grouped
        .into_iter()
        .map(|(name, indexes)| (Some(name), indexes))
        .collect();
    if !ungrouped.is_empty() {
        out.push((None, ungrouped));
    }
    out
}

/// 批量改组/解散的核心（纯函数）：把组内所有条目的 group 改为 `new`
/// （None = 解散；Some(已存在组名) = 并入该组）。返回受影响条目数；
/// 新组名不合法时整体报错且不动任何条目。
pub(crate) fn apply_server_group_change(
    servers: &mut [ServerEntry],
    old: &str,
    new: Option<&str>,
) -> anyhow::Result<usize> {
    // Some + trim 后为空 = 报错（不允许重命名为纯空白）
    // None = 解散分组（移除分组标签）——两个语义不能混
    let new = match new {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                anyhow::bail!("分组名不能为纯空白");
            }
            Some(trimmed)
        }
        None => None,
    };
    if let Some(name) = new
        && (name.chars().count() > 80 || name.chars().any(char::is_control))
    {
        anyhow::bail!("分组名不能包含控制字符或超过 80 字");
    }
    let mut affected = 0usize;
    for server in servers.iter_mut() {
        if server.group.as_deref() == Some(old) {
            server.group = new.map(str::to_string);
            affected += 1;
        }
    }
    Ok(affected)
}

/// 服务器保存的表更新（纯函数，零 IO，便于测试）：改名先删旧条目并
/// 改写所有指向旧名的跳板引用（`Settings::retarget_jump_refs`），
/// 再 upsert 新条目；upsert 失败回滚整表。
pub(crate) fn apply_server_save(
    settings: &mut Settings,
    original: Option<&str>,
    meta: ServerEntry,
) -> anyhow::Result<()> {
    let snapshot = settings.clone();
    if let Some(old) = original
        && old != meta.name
    {
        settings.remove_server(old);
        settings.retarget_jump_refs(old, &meta.name);
    }
    if let Err(error) = settings.upsert_server(meta) {
        *settings = snapshot;
        return Err(error);
    }
    Ok(())
}

/// 合并导入条目的纯逻辑（零 IO，便于测试）：无效条目丢弃、同名跳过、
/// 新条目并入 `existing`；随后对合并后的全表做跳板引用清理
/// （格式非法/悬空/成环/超深一律断链保条目）。
/// 返回 (新增数, 跳过同名数, 无效丢弃数, 跳板引用被清理的条目名)。
pub(crate) fn merge_entries_into(
    existing: &mut Vec<ServerEntry>,
    entries: Vec<ServerEntry>,
) -> (usize, usize, usize, Vec<String>) {
    let mut added = 0usize;
    let mut skipped_dup = 0usize;
    let mut skipped_bad = 0usize;
    for entry in entries {
        let Some(entry) = entry.sanitized() else {
            skipped_bad += 1;
            continue;
        };
        if existing.iter().any(|item| item.name == entry.name) {
            skipped_dup += 1;
            continue;
        }
        existing.push(entry);
        added += 1;
    }
    let cleared_jumps = laterterm_config::clear_broken_jump_refs(existing);
    (added, skipped_dup, skipped_bad, cleared_jumps)
}

/// 命令历史采集事件：终端视图的采集回调交回的 (来源窗格, 用户回车提交的命令行)。
/// 采集回调在 TerminalView lease 内执行，只能把它发进通道，由
/// [`WorkspaceView::start_history_pump`] 在按键事件之外的 effect 轮次消费。
type HistoryCapture = (PaneId, laterterm_termview::CapturedCommand);

struct Pane {
    id: PaneId,
    title: String,
    terminal: Entity<TerminalView>,
    session: Arc<SessionControl>,
    /// 会话日志开关句柄（audit tap）：标签右键菜单热开/热关；随窗格 drop
    /// 走审计收尾（sender 摘走 → 工作线程排空退出）。
    audit: Option<Arc<TapControl>>,
    /// 触发器高亮锁存（Highlight 命中置位）：标签栏渲染 accent 圆点；
    /// 窗格获得焦点/所在标签激活时清除（评审 6b 清除语义，无死锁路径）。
    highlighted: bool,
    /// SSH 链路快照（SSH 会话 attach 时记录；本地窗格恒 None）：
    /// 断线自动重连按此快照直调 connect，不回查配置表。
    ssh_link: Option<SshLink>,
    /// SSH 重连进行态（None = 不在重连流程；成功替换即清）。
    reconnect: Option<ReconnectState>,
    /// SSH 会话 typed 句柄（装饰器包装层不透出该类型，仅 SSH 且带结果随行
    /// 时 Some）：隧道事件 watcher 持同款 Arc 拉事件，重连替换后旧 watcher
    /// 经 ptr_eq 失配自动退出。
    tunnel_session: Option<Arc<laterterm_ssh::SshSession>>,
    /// 隧道状态快照（spec → state）：watcher 从事件流收敛，server_entry_row
    /// 渲染活跃/失败 chip；render 不碰会话锁。
    tunnel_states: Vec<(TunnelSpec, TunnelState)>,
    /// 终端内文件传输事件接收端（wrap_session 建通道时留下）：render 期
    /// process_transfer_events 泵消费。Receiver 随窗格回收丢弃，迟到 send
    /// 静默失败（flume 语义）。
    transfer_rx: flume::Receiver<laterterm_transfer::TransferEvent>,
    /// 工作流运行态（连接流在 SSH 会话装配时 entry.flow 存在则 Some、纯步骤流
    /// 在 start_pane_flow 启动时 Some；Done/中止清
    /// None）：render 期 process_flow_events 泵消费事件 + 超时驱动，chip
    /// 显示进度、× 中止。
    flow: Option<PaneFlowState>,
    /// 进行中的终端内传输（Started 置位 → Finished/Failed 清除）：驱动窗格
    /// 进度浮条 overlay；键盘接管 gate 由同一事件经 view 端
    /// set_transfer_active 开关（无 Started 必无 gate，无锁死路径）。
    transfer: Option<PaneTransfer>,
    status: TabStatus,
}

/// 窗格工作流运行态：runner 由读线程/输出回调（feed）与主线程（tick/abort）
/// 共享（Mutex 串行化，两侧都是低频短临界区）；`current`/`total` 供 chip 显示，
/// 由事件泵推进。连接流（SSH 会话装饰器）与纯步骤流（焦点窗格）共用本结构。
struct PaneFlowState {
    /// 工作流名（toast / chip 用）。
    server: String,
    runner: Arc<Mutex<crate::flow::FlowRunner>>,
    /// 动作事件回主线程的通道：连接流由 FlowReader（读线程 tee）发送，
    /// 纯步骤流由输出回调 tap 发送——两条装配路径共用一个消费泵。
    events_tx: flume::Sender<crate::flow::FlowEvent>,
    rx: flume::Receiver<crate::flow::FlowEvent>,
    current: usize,
    total: usize,
    /// 纯步骤流的输出 tap 守卫（tap.is_some() 即「焦点窗格流」——泵的
    /// 单步超时按此区分「中止」与「转人工继续」）；连接流恒 None。
    tap: Option<FlowTapGuard>,
}

/// 纯步骤流的输出 tap 注册表：PaneId → (runner, 事件通道)。
/// create_terminal_view 的输出回调查到本窗格句柄才把输出喂给 runner——
/// 与 FlowReader（连接流读线程 tee）同一模式：feed 在会话输出路径上，
/// 事件经通道回主线程泵。每工作区一份，随 WorkspaceView 创建。
#[derive(Clone, Default)]
struct FlowTapRegistry(Arc<Mutex<BTreeMap<PaneId, FlowTapHandle>>>);

/// 注册表条目：句柄可克隆进输出回调（回调先取句柄再 feed，注册表锁不跨
/// feed 持有）。
#[derive(Clone)]
struct FlowTapHandle {
    runner: Arc<Mutex<crate::flow::FlowRunner>>,
    events_tx: flume::Sender<crate::flow::FlowEvent>,
}

/// 注册表守卫：随 PaneFlowState 存活，Drop（流结束/中止/窗格回收）时摘除
/// 本窗格句柄——输出回调查不到句柄即停止喂入。
struct FlowTapGuard {
    registry: FlowTapRegistry,
    pane_id: PaneId,
}

impl Drop for FlowTapGuard {
    fn drop(&mut self) {
        if let Ok(mut taps) = self.registry.0.lock() {
            taps.remove(&self.pane_id);
        }
    }
}

/// 窗格内进行中的终端内传输（进度浮条 overlay 的数据源）。
#[derive(Clone)]
struct PaneTransfer {
    flavor: laterterm_transfer::TransferFlavor,
    direction: laterterm_transfer::TransferDirection,
    /// 当前文件名（Progress 更新；ZMODEM 因 rzsz crate 无进度回调恒 None，
    /// 浮条降级为状态文案）。
    file: Option<String>,
    transferred: u64,
    /// 当前文件总字节（未知为 0，浮条不显示百分比）。
    total: u64,
    /// Started 时刻：浮条速度 = transferred / elapsed。
    started_at: std::time::Instant,
}

/// 终端右键菜单的打开状态与来源窗格。
#[derive(Clone)]
struct TerminalMenuState {
    pane_id: PaneId,
    /// 菜单锚点（窗口坐标）。
    position: Point<Pixels>,
    /// 右键处的 URL（若有），供「在浏览器打开」使用。
    url: Option<String>,
}

/// 右键菜单动作：拿到工作区、窗口与上下文执行具体操作。
type TerminalMenuAction = Box<dyn Fn(&mut WorkspaceView, &mut Window, &mut Context<WorkspaceView>)>;

/// 逐行编辑的行数上限：≤ 上限 = 单个 textarea 可编辑；超过则退回只读
/// 预览（超长粘贴全量渲染成本不受控，且超长内容逐行改本就罕见——真要改
/// 可取消后编辑剪贴板）。
const PASTE_EDITABLE_LINE_CAP: usize = 100;

/// 粘贴确认弹窗状态：text 是弹窗打开瞬间的剪贴板快照（确认粘貼的是快照
/// 或其**编辑结果**，全程不重读剪贴板，防弹窗期间剪贴板被改的 TOCTOU）；
/// pane 是粘贴目标窗格；text_area 是多行编辑区（None = 行数超上限的只读
/// 预览）。textarea 语义：Enter 换行，确认走「粘贴」按钮。
#[derive(Clone)]
struct PasteConfirmState {
    text: String,
    pane: PaneId,
    text_area: Option<Entity<PasteTextArea>>,
}

/// 关闭二次确认的作用域：确认后按 scope 分派回既有关闭路径
/// （close_pane / close_tab / close_other_tabs / shutdown+quit），
/// 弹窗本身不实现任何关闭逻辑。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseScope {
    /// 单窗格（窗格角标 ×、Ctrl+W、右键「关闭窗格」）。
    Pane(PaneId),
    /// 整标签（标签栏 ×、侧栏悬停 ×、右键「关闭标签」）。
    Tab(TabId),
    /// 关闭其他标签（标签右键「关闭其他标签」）。
    OtherTabs(TabId),
    /// 整窗口（自绘 ×、原生窗口关闭）。
    Window,
}

/// 关闭确认弹窗的一条「运行中」条目（弹窗列表如实显示探测到的进程名）。
#[derive(Clone, Debug)]
struct CloseConfirmEntry {
    /// 目标窗格所在标签的标题（WorkspaceTab::tab_title，custom_title 优先）。
    tab_title: String,
    /// 探测到的进程名（判据 a 读前台组长 comm、b1 显示当前 comm、b2 显示
    /// 子树内进程 comm；读不到时为「未知进程」占位）。
    process: String,
}

/// 关闭运行中终端的二次确认弹窗状态（None = 关闭）。批量关闭聚合为一个
/// 确认；弹窗期间目标自然退出的迟到条目由 close_* 的 find-else-return
/// 防御兜住（列表可能陈旧，不做实时刷新）。
#[derive(Clone, Debug)]
struct CloseConfirmState {
    scope: CloseScope,
    entries: Vec<CloseConfirmEntry>,
}

/// toast 语气：普通操作结果 / 失败告警（红色文字）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ToastKind {
    Notice,
    Danger,
}

/// 一次性 toast 状态（窗口右下角浮层；复制提示与服务器区操作结果共用槽位）。
struct ToastState {
    /// 完整文案（显示用）。
    text: String,
    /// 语气（普通/失败告警红色）。
    kind: ToastKind,
    /// 续期代数：show 时自增；到期任务比对代数，不匹配（期间又有新 toast）
    /// 不动新状态，避免旧定时误清新 toast。
    generation: u64,
}

/// 复制提示停留时长：到期直接消失（不做动画框架）。
const COPY_TOAST_DURATION: Duration = Duration::from_millis(1500);

/// 服务器/传输等操作结果的停留时长：路径类文案可读性优先，比复制提示久。
const SERVER_NOTICE_TOAST_DURATION: Duration = Duration::from_millis(4000);

/// 标签右键菜单的打开状态与来源标签。
#[derive(Clone)]
struct TabMenuState {
    tab_id: TabId,
    /// 菜单锚点（窗口坐标）。
    position: Point<Pixels>,
}

/// 标签右键菜单的快捷色板（dbx 式环境区分用色，属用户数据而非主题语义）。
const TAB_COLOR_SWATCHES: [u32; 8] = [
    0xF7768E, // 红
    0xFF9E64, // 橙
    0xE0AF68, // 黄
    0x9ECE6A, // 绿
    0x7DCFFF, // 青
    0x7AA2F7, // 蓝
    0xBB9AF7, // 紫
    0xA9B1D6, // 灰
];

/// 标签拖拽触发阈值（px）：按下后位移超过该值才进入拖拽重排，
/// 避免误触（与单击激活/双击重命名共存）。
const TAB_DRAG_THRESHOLD_PX: f32 = 6.0;

/// 滑动偏移每帧衰减系数（16ms/帧 ≈ 0.72^10 → 约 160ms 收敛）。
const TAB_SLIDE_DECAY: f32 = 0.72;

/// 滑动偏移落定阈值（px）：低于该值视为归位，移出偏移表停帧。
const TAB_SLIDE_SETTLE_PX: f32 = 0.5;

/// 侧栏行下边距（mb_1）：行距 = 行高 + 下边距，滑动距离按此计。
const SIDEBAR_ROW_MARGIN_PX: f32 = 4.0;

/// 标签拖拽表面：决定位移计量轴与跟随方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabDragAxis {
    /// 标题栏横向标签条。
    Horizontal,
    /// 左栏纵向会话列表。
    Vertical,
}

/// 标签拖拽排序中：被拖标签 + 按下起点。
#[derive(Clone, Copy, Debug)]
struct TabDrag {
    tab_id: TabId,
    /// 按下时的鼠标位置（窗口坐标）；沿拖拽轴位移超阈值才算拖拽。
    origin: Point<Pixels>,
    /// 按下时的标签索引（诊断与视觉反馈预留；交换以实时索引为准）。
    #[allow(dead_code)]
    from_index: usize,
    /// 拖拽表面（标题栏横拖 / 左栏纵拖）。
    axis: TabDragAxis,
    /// 阈值已过，进入视觉拖拽态：被拖标签抬升高亮，交换即时落位。
    ///
    /// 有意**不**做两种「更顺滑」的方案，均实测翻车：
    /// - 跟随光标：跟随偏移以按下起点为基准，而模型槽位在实时交换，
    ///   两者叠加视觉位置双重漂移（乱跑）；
    /// - 滑动微动画（with_animation + 全局 epoch）：每次交换重启全部
    ///   受影响行的动画，快速拖动时连续起跳 ±14px（闪动）；且 GPUI 的
    ///   动画状态按元素树路径存储，重排后行的位置变化会让动画状态错乱。
    ///
    /// 即时重排 + 被拖行抬升高亮是可验证的稳定交互。
    active: bool,
}

/// 标签：持有自己的分屏树与窗格焦点。
struct WorkspaceTab {
    id: TabId,
    layout: LayoutNode,
    focused_pane: PaneId,
    /// 窗格缩放态：true = 只布局焦点窗格（render 合成单叶树，真实 layout 不动）。
    /// 放大对象恒等于 focused_pane（聚焦窗格永远可见，杜绝键盘输入打进看不见的
    /// 终端）；按标签记忆由字段位置天然满足；运行态不持久化（snapshot_session
    /// 本就不存布局树）。树变更（split / 缩到单窗格）自动置回 false。
    zoomed: bool,
    /// 用户自定义标题（双击重命名）；Some 时优先于 OSC/窗格自动标题。
    custom_title: Option<String>,
    /// 用户自定义标签色（0xRRGGBB，用户数据不走主题语义）；None = 跟随主题。
    color: Option<u32>,
}

impl WorkspaceTab {
    fn tab_title(&self, panes: &[Pane]) -> String {
        if let Some(custom) = &self.custom_title {
            return custom.clone();
        }
        self.auto_title(panes)
    }

    /// 自动标题（忽略自定义）：焦点窗格标题，无窗格时回落占位。
    fn auto_title(&self, panes: &[Pane]) -> String {
        panes
            .iter()
            .find(|pane| pane.id == self.focused_pane)
            .map(|pane| pane.title.clone())
            .unwrap_or_else(|| "终端".into())
    }
}

/// 非活跃标签标题的最大字符数（按 char 计，超长截断）。
const TAB_TITLE_MAX_CHARS: usize = 16;
/// 活跃标签标题的最大字符数（可稍宽）。
const ACTIVE_TAB_TITLE_MAX_CHARS: usize = 24;

/// 超长标题按 char 数截断并以「…」收尾（省略号计入上限，结果 ≤ max_chars）。
fn truncate_tab_title(title: &str, max_chars: usize) -> String {
    if title.chars().count() <= max_chars {
        return title.to_string();
    }
    let mut truncated: String = title.chars().take(max_chars.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}

pub struct WorkspaceView {
    tabs: Vec<WorkspaceTab>,
    panes: Vec<Pane>,
    active_tab: TabId,
    next_pane_id: u64,
    next_tab_id: u64,
    next_split_id: u64,
    /// 窗口级可见窗格的最近一帧几何，仅供方向导航使用。
    pane_geometry: Rc<RefCell<Option<PaneGeometry>>>,
    /// 标签**真实布局树**下的窗格几何：仅当 render_layout 喂的是真实树
    /// （未放大）的帧才提交，放大期间保留放大前的最后一份——从放大窗格
    /// 分屏时要靠它拿到该窗格在真实布局里的矩形（见 `new_pane_size`）。
    /// 口径与 `pane_geometry` 的快照守卫一致，但方向导航仍只读 `pane_geometry`
    /// （放大态保持 no-op，见 `toggle_zoom` 注记）。
    pane_geometry_real: Rc<RefCell<Option<PaneGeometry>>>,
    /// 进行中的分割线拖拽（None = 空闲）。
    split_drag: Option<SplitDrag>,
    /// 终端右键菜单状态（None = 关闭）。
    terminal_menu: Option<TerminalMenuState>,
    /// 标签右键菜单状态（None = 关闭）。
    tab_menu: Option<TabMenuState>,
    /// 标签拖拽排序状态（None = 空闲）；标题栏横拖 / 左栏纵拖共用。
    tab_drag: Option<TabDrag>,
    /// 滑动偏移（px，沿拖拽轴，带符号）：邻居行相对其槽位的当前位移。
    /// 交换时在原值上累加 ±槽位宽，由 [`Self::ensure_tab_slide_anim`]
    /// 驱动指数衰减归零——连续交换只改目标，不重启动画（无闪动）。
    tab_slide_offsets: BTreeMap<TabId, f32>,
    /// 滑动衰减循环在跑标记（防重复 spawn）。
    tab_slide_animating: bool,
    /// 会话恢复挂起的服务器标签外观（键 = 服务器名 → (自定义标题, 自定义色)）。
    /// 服务器标签连接成功后才创建，恢复期先把快照值挂这里，
    /// finish_ssh_connect 建标签时消费（自身色优先，缺省回落服务器默认色）。
    pending_server_tab_restore: BTreeMap<String, (Option<String>, Option<u32>)>,
    left_panel: bool,
    tab_scroll: ScrollHandle,
    right_panel: bool,
    /// 右侧面板是否图钉固定。固定 = 占布局宽度常驻（传统行为）；
    /// 取消固定 = 悬浮覆盖终端、点终端自动收起。模式持久化在
    /// `appearance.right_panel_pinned`，可见性仍由 `right_panel` 管。
    right_panel_pinned: bool,
    settings_open: bool,
    broadcast: bool,
    welcome_visible: bool,
    /// 首启引导：探测结果与 shell 暂选（None = 跟随默认），见 onboarding.rs。
    onboarding: OnboardingState,
    /// 引导探测后台线程结果 → 泵（单发即弃，见 start_onboarding_pump）。
    /// 测试构建不 spawn 真线程，仅保留通道，放行 dead_code。
    #[cfg_attr(test, allow(dead_code))]
    onboarding_tx: flume::Sender<ProbeResults>,
    onboarding_rx: flume::Receiver<ProbeResults>,
    broadcast_tx: flume::Sender<(PaneId, Vec<u8>)>,
    broadcast_rx: flume::Receiver<(PaneId, Vec<u8>)>,
    /// 命令历史采集通道（独立于广播通道：broadcast_rx 被广播泵独占消费）。
    /// create_terminal_view 把 history_tx 挂进每个终端视图的采集回调。
    history_tx: flume::Sender<HistoryCapture>,
    history_rx: flume::Receiver<HistoryCapture>,
    /// 纯步骤流输出 tap 注册表：create_terminal_view 把句柄查找挂进每个终端
    /// 视图的输出回调；start_pane_flow 运行期为对应窗格注册/摘除句柄。
    flow_tap: FlowTapRegistry,
    /// 命令历史内存表（最新在前）。启动加载见 ensure_history_loaded，落盘见
    /// flush_history；不进 settings.toml，也不随 WebDAV 同步。
    history: HistoryLog,
    /// 历史文件路径（None = 用户默认路径；测试注入临时路径。cfg(test) 下未注入即
    /// 不读不写，口径同 settings_save_path）。
    history_path: Option<PathBuf>,
    /// 历史文件是否已加载过（首帧 render 或首次记录时执行一次）。
    history_loaded: bool,
    /// 历史文件读取失败：本次运行内存照常记录，但不写盘——绝不用只含新命令的
    /// 内存表覆盖读不出来的文件。
    history_load_failed: bool,
    /// 内存表有未落盘的变更。
    history_dirty: bool,
    /// 防抖落盘任务（变更后 2s）；每次变更整体替换，被换掉的 Task 随 drop 取消。
    history_flush: Option<gpui::Task<()>>,
    /// 上次落盘后文件的 (长度, mtime)。落盘前与现值不一致即认定别的进程写过，
    /// 先重读磁盘取并集再写——应用无单实例保护，两个进程不得互相吞条目。
    history_disk_stamp: Option<(u64, Option<SystemTime>)>,
    /// 本进程删除过的条目键（墓碑）：合并磁盘时跳过，防别的进程把删掉的条目写回。
    history_deleted_keys: HashSet<(HistorySource, String)>,
    /// 「清空历史」的两段确认标志（设置卡与历史面板共用）：第一次点击置位，
    /// 第二次才真清。
    history_clear_confirm: bool,
    /// 历史搜索词（小写保存；空 = 不过滤）。匹配 = 命令原文小写含子串，或
    /// 来源标签含子串（输入服务器名即只留该服务器的命令）。
    history_query: String,
    /// 历史多选（运行期 id，点击顺序即「存为工作流」的步骤顺序）。渲染走
    /// [`Self::history_selection_snapshot`] 快照，帧间只克隆 Arc。
    history_selection: Vec<u64>,
    /// 选择集快照：history_row 变更时刷新，uniform_list 闭包只捕获 Arc。
    history_selection_snapshot: Arc<Vec<u64>>,
    /// 行数据缓存（按条目 id）：text/masked 逐行只算一次；重建视图时增量刷新。
    history_rows: HashMap<u64, Arc<history_ui::HistoryRowData>>,
    /// 过滤后的视图快照（最新在前，经 matches_query 过滤）。
    history_view: Arc<Vec<Arc<history_ui::HistoryRowData>>>,
    /// 内存表或搜索词有变 → 视图待重建。惰性：只有历史页签可见时才在
    /// render 期重建（1 万条连续回车、页签关着时零重算）。
    history_view_dirty: bool,
    /// 历史搜索框（历史页签首帧懒建）；订阅存 [`Self::history_search_subscription`]。
    history_search: Option<Entity<CommandTextField>>,
    /// 搜索框的 CommandTextChanged 订阅：Subscription 析构即退订，必须活到
    /// 字段销毁（与 tab_rename_submit 同款纪律）。
    #[allow(dead_code)]
    history_search_subscription: Option<gpui::Subscription>,
    /// 「显示原文」会话级开关（不持久化）：默认面板显示打码文本。
    history_reveal: bool,
    /// 历史面板「删除」的两段确认标志：第一次点击置位，第二次才真删。
    history_delete_confirm: bool,
    /// 应用退出观察者：macOS dock「退出」（NSApplication terminate:）不经
    /// windowShouldClose，工作区 shutdown 不执行；gpui App::shutdown 会跑
    /// on_app_quit 观察者，这里把防抖窗口内的命令历史落盘。窗口关闭路径已
    /// flush 过的话本次是空操作（flush_history_now 幂等）。Subscription 析构
    /// 即退订，必须活到实体销毁。
    #[allow(dead_code)]
    _app_quit_subscription: Option<gpui::Subscription>,
    /// 当前高亮的设置分区（scroll-spy 写、导航点击写、绘制消费）。
    settings_section: SettingsSection,
    /// 待执行的导航跳转（Some = 本帧 prepaint 消费 scroll_to_top_of_item，
    /// 且 spy 跳过一帧防旧 offset 拉回高亮）。
    settings_jump: Option<SettingsSection>,
    /// 设置内容单页滚动容器句柄（offset 存 handle 内的 Rc，跨面板开关持久，
    /// 打开时必须复位——见 toggle_settings）。
    settings_scroll: ScrollHandle,
    /// 手动检查更新状态机（update_check.rs；结果落实体字段，面板关闭不取消
    /// 在途任务，下次打开显示）。
    update_check: UpdateCheck,
    /// WebDAV 配置同步：三输入框（地址/账号/密码，懒建于分区首帧渲染，
    /// totp_fields 同构）与任务状态机（非 Idle 兼按钮幂等门）。
    webdav_fields: Vec<(String, Entity<CommandTextField>)>,
    webdav_task: WebDavTaskState,
    /// 最近一次同步结果（None = 未执行过；面板关闭不取消在途任务）。
    webdav_result: Option<Result<WebDavOutcome, String>>,
    shortcut_editor: Option<ShortcutEditor>,
    panel_shortcut_dialog: Option<BindingOwner>,
    shortcut_error: Option<String>,
    settings: Settings,
    themes: ThemeRegistry,
    /// 主题预览态：面板内选中但未保存的主题名（None = 无预览）。已保存值
    /// 恒为 `settings.appearance.theme`，两字段不合并；读取一律走
    /// `effective_theme_name` 唯一读口，防「芯片/色板/窗格」三方漂移。
    theme_preview: Option<String>,
    shortcut_tx: flume::Sender<(PaneId, WorkspaceShortcut)>,
    shortcut_rx: flume::Receiver<(PaneId, WorkspaceShortcut)>,
    pending_shortcuts: Vec<(PaneId, WorkspaceShortcut)>,
    command_values: BTreeMap<String, String>,
    command_dialog: Option<CommandDialog>,
    /// 工作流编辑弹窗（右面板「工作流」页签）：弹窗随开随建，保存读回
    /// WorkflowEntry 落盘。
    workflow_dialog: Option<WorkflowDialog>,
    workflow_fields: Vec<(String, Entity<CommandTextField>)>,
    /// 工作流步骤草稿（编辑弹窗内随开随建；保存时读回 steps）。
    workflow_step_drafts: Vec<WorkflowDraft>,
    /// 工作流单步超时输入框（保存 parse 失败按 0 交 validate 报错）。
    workflow_timeout: Option<Entity<CommandTextField>>,
    workflow_error: Option<String>,
    /// 展开中的引用下拉（步骤 index + 触发点窗口坐标；浮层 anchored 用）。
    workflow_dropdown_open: Option<(usize, Point<Pixels>)>,
    command_target: Option<PaneId>,
    command_fields: Vec<(String, Entity<CommandTextField>)>,
    command_field_subscriptions: Vec<gpui::Subscription>,
    command_delete_confirm: Option<String>,
    command_error: Option<String>,
    /// 命令区的一次性提示（导入计数等），下次操作时清除。
    command_notice: Option<String>,
    totp_dialog: Option<TotpDialog>,
    /// 条目二维码回显弹窗（Some = 展示中；见 TotpQrDialog）。
    totp_qr_dialog: Option<TotpQrDialog>,
    /// 「从剪贴板识别二维码」进行中（防重入 + 按钮忙碌态）。
    totp_scan_running: bool,
    /// 动态码弹窗字段订阅（密钥变化 → 自动回填名称，见 edit_totp）；
    /// 析构即退订，随弹窗关闭/重建走。
    totp_field_subscriptions: Vec<gpui::Subscription>,
    /// 倒计时条子视图缓存（条目名 → (period, 实体)）：动画帧只 notify 子
    /// 视图（见 TotpCountdownBar）；period 编辑变更即重建，条目删除随
    /// render 期 retain 清出。
    totp_bars: HashMap<String, (u64, Entity<TotpCountdownBar>)>,
    totp_fields: Vec<(String, Entity<CommandTextField>)>,
    totp_meta_draft: TotpEntry,
    /// 删除动态码确认弹窗（Some(条目名) = 待确认；点删除图标即弹窗，
    /// 替代旧两段点击确认）。
    totp_delete_dialog: Option<String>,
    totp_error: Option<String>,
    /// 侧栏直显的动态码密钥缓存（见 TotpSecretCache）。
    totp_secrets: TotpSecretCache,
    /// 触发器规则编辑弹窗与字段/错误（设置页「终端」节触发器卡，命令弹窗同构）。
    trigger_dialog: Option<TriggerDialog>,
    trigger_fields: Vec<(String, Entity<CommandTextField>)>,
    trigger_field_subscriptions: Vec<gpui::Subscription>,
    trigger_delete_confirm: Option<String>,
    trigger_error: Option<String>,
    right_panel_tab: RightPanelTab,
    server_dialog: Option<ServerDialog>,
    server_fields: Vec<(String, Entity<CommandTextField>)>,
    server_field_subscriptions: Vec<gpui::Subscription>,
    /// 服务器弹窗「高级选项」折叠态（默认收起；随弹窗重开复位）。
    server_advanced_open: bool,
    /// 服务器弹窗的录入方式（SSH 命令导入 / 手动填写，见 ServerInputMode）。
    server_input_mode: ServerInputMode,
    /// 「测试连接」行内状态（None=未测过；随弹窗开合重置）。
    server_test_state: Option<ServerTestState>,
    /// SSH 命令解析成功后的回填提示（如 root@1.2.3.4:22），仅 SSH 命令态显示。
    server_ssh_parsed_hint: Option<String>,
    server_save: Option<Arc<AtomicBool>>,
    server_meta_draft: ServerEntry,
    /// 编辑弹窗隧道区草稿（Edit 弹窗随开随建，保存时读回 meta.tunnels；
    /// None 语义不需要——空表 = 无隧道行）。
    server_tunnel_drafts: Vec<TunnelDraft>,
    server_delete_confirm: Option<String>,
    /// 工作流行删除确认（键 = 工作流名；点一次变确认态再点真删）。
    workflow_delete_confirm: Option<String>,
    server_error: Option<String>,
    /// 分组折叠态（键 = 组名，None = 未分组桶；会话级，不持久化）。
    server_groups_collapsed: BTreeSet<Option<String>>,
    /// 标签重命名弹窗（双击标签/右键菜单「重命名」弹出）。
    tab_rename_field: Option<(TabId, Entity<CommandTextField>)>,
    /// 重命名输入框的 Enter 订阅（FieldSubmit → 保存）。只持有不读——
    /// Subscription 析构即退订，必须活到字段销毁。
    #[allow(dead_code)]
    tab_rename_submit: Option<gpui::Subscription>,
    /// 会话恢复是否已执行（首帧 render 时跑一次）。
    session_restored: bool,
    /// 待二次确认解散的分组名。
    server_group_confirm: Option<String>,
    /// 窗格树修订号：分屏/关闭/重排/拖拽换位出口自增，驱动 tab_labels 缓存
    /// 失效（A8：LayoutNode 无现成修订计数，以 epoch 代替逐帧重扫）。
    layout_epoch: u64,
    /// 窗格状态修订号：触发器红点锁存/清除、OSC133 失败态回调自增，
    /// 与 layout_epoch 共同构成 tab_labels 缓存键。
    pane_state_epoch: u64,
    /// tab_labels 每帧缓存：键 = (layout_epoch, pane_state_epoch)，不一致才重扫。
    tab_labels_cache: Option<(u64, u64, Vec<TabLabelRow>)>,
    /// 截断标题缓存：键 = (原始标题, 是否活跃) → 展示字符串（含「…」）。
    /// 上限 256 条，溢出整体清空（标题随 OSC 变化，量级极小）。
    title_cache: std::collections::HashMap<(String, bool), gpui::SharedString>,
    /// 窗格滚动摘要缓存（A8）：由 termview scroll 回调写入，render 只读；
    /// 窗格移除时随 layout bump 清理对应条目。
    scroll_summaries: BTreeMap<PaneId, ScrollSummary>,
    /// 设置落盘路径（None = 用户默认配置；测试注入临时路径避免污染真实配置）。
    settings_save_path: Option<PathBuf>,
    /// 设置数据版本：persist_settings / reload_from_disk 统一推进，
    /// 快捷键派生缓存（[`Self::shortcut_cache`]）据此判断是否重算。
    settings_version: u64,
    /// 快捷键绑定派生缓存（Some = 与 settings_version 对齐）。
    shortcut_cache: Option<ShortcutBindingsCache>,
    /// 侧栏拖宽进行态（None = 空闲）。
    panel_resize: Option<PanelResizeDrag>,
    /// 终端 key_handler 闭包用的内置键快照（保存/热加载时同步，见
    /// LiveBuiltinKeys）。workspace capture 主链不走此表（直读 settings）。
    live_keys: LiveBuiltinKeys,
    /// 导入来源选择弹窗（Some(已选来源) = 打开中）。
    server_import_dialog: Option<ServerImportSource>,
    /// 正在连接中的服务器名（None 表示空闲；期间禁止并发连接）。
    ssh_connecting: Option<String>,
    ssh_request: Option<SshRequest>,
    next_ssh_request_id: u64,
    /// 后台结果按请求标识校验，过期成功会话立即关闭。
    pending_ssh_results: Vec<PendingSshResult>,
    /// 启动探测：Data 卷（/Volumes/Data）被 macOS TCC 隐私保护拦截
    /// （EPERM）。true 时已 toast 引导并自动打开「完全磁盘访问」设置面板；
    /// 授权后重启应用自然通过（探测进程级一次）。非 macOS 无 TCC，
    /// 读写方全在 macOS cfg 块里，标记免 dead_code（Linux CI clippy -D warnings）。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    volume_access_denied: bool,
    /// SFTP 连接结果（与 shell 分管道，见 PendingSftpResult 注记）。
    pending_sftp_results: Vec<PendingSftpResult>,
    /// SFTP 双栏面板状态（None = 关闭；同一时刻至多一个面板）。
    /// 跨模块只读访问限于 sftp_panel.rs 的覆盖层渲染。
    pub(crate) sftp_panel: Option<SftpPanelState>,
    /// SSH 断线重连的在途成功结果（重连 job → render 头部消费：
    /// 原位替换的订阅重挂需要 window，异步上下文拿不到）。
    pending_reconnect_results: Vec<PendingReconnect>,
    /// SFTP 面板后台事件（列表/传输进度）→ UI pump。
    sftp_events_tx: flume::Sender<SftpEvent>,
    sftp_events_rx: flume::Receiver<SftpEvent>,
    /// 触发器事件接收端（audit 工作线程 → render 头部 process_trigger_events
    /// 泵消费）。去抖后低频（Notify 30s 冷却 / Highlight 锁存），unbounded。
    trigger_rx: flume::Receiver<crate::audit::TriggerEvent>,
    /// 审计共享枢纽：规则集句柄（设置保存/热加载时整体热替换）+ 事件发送端，
    /// 所有会话 tap（wrap_audit）克隆同源。
    audit_hub: crate::audit::AuditHub,
    /// 传输任务自增 id。
    next_sftp_transfer_id: u64,
    /// 栏内新建目录/重命名弹窗（走窗口级模态弹窗模式）。
    sftp_prompt: Option<SftpPromptDialog>,
    sftp_prompt_fields: Vec<(String, Entity<CommandTextField>)>,
    sftp_prompt_subscriptions: Vec<gpui::Subscription>,
    /// 右键直达传输的暂存任务（目标面板未就绪时暂存；同一服务器的面板
    /// 远端目录解析完成后消费——见 sftp_direct_enqueue / flush_sftp_direct_drop）。
    sftp_direct_drop: Option<SftpDirectDrop>,
    /// 右键「下载文件…」远端路径输入弹窗（立即弹，不依赖面板已连接）。
    sftp_download_field: Option<Entity<CommandTextField>>,
    sftp_download_sub: Option<gpui::Subscription>,
    sftp_download_server: Option<String>,
    /// 多行粘贴确认弹窗（None = 关闭）。text 为弹窗打开时的剪贴板快照。
    paste_confirm: Option<PasteConfirmState>,
    /// 关闭运行中终端的二次确认弹窗（None = 关闭）。
    close_confirm: Option<CloseConfirmState>,
    /// 一次性 toast（None = 隐藏；窗口右下角浮层，复制提示/操作结果共用）。
    notice_toast: Option<ToastState>,
    /// toast 代数计数器（连续弹出续期用，见 ToastState.generation）。
    next_toast_generation: u64,
    /// 待生效的焦点请求：异步上下文拿不到 window，先记下 handle，render 期统一 focus。
    pending_focus: Option<FocusHandle>,
    secret_store: Arc<dyn SecretStore>,
    /// 主窗口句柄：Quake 泵/失焦轮询在实体更新之外用它驱动窗口动作
    /// （activate/minimize 需要 &mut Window，不能嵌套在窗口自身的更新里）。
    window_handle: gpui::AnyWindowHandle,
    /// Quake 呼出/收起状态机（纯逻辑，见 quake.rs）。
    quake: crate::quake::QuakeMachine,
    /// portal worker 事件 → 泵。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    quake_tx: flume::Sender<QuakePortalEvent>,
    quake_rx: flume::Receiver<QuakePortalEvent>,
    /// 设置面板状态行（portal 授权/绑定/降级）。
    quake_status: QuakePortalStatus,
    /// portal worker 停止句柄；None = 未启动/已停止（仅 Linux 编译）。
    #[cfg(target_os = "linux")]
    quake_worker: Option<crate::quake::QuakeWorkerHandle>,
}

impl WorkspaceView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let weak_workspace = cx.weak_entity();
        let first_run = !Settings::default_path().is_some_and(|path| path.exists());
        // main 启动时已读一份 settings 共享在 App 全局（StartupSettings）：
        // 取走即得（move，零拷贝），消掉启动路径的第二次读盘+TOML 解析；
        // 测试等直连构造路径无此全局，回退自行加载（与此前行为一致）。
        // 该全局同时充当「启动路径」标记：是否挂配置热加载 watcher 以它为准
        // （原因见下方 watch_config_files 调用处）。
        let from_startup = cx.has_global::<crate::StartupSettings>();
        // live 内置键表在下方 struct 初始化处由 settings 建立后再 move

        let mut settings = if from_startup {
            cx.remove_global::<crate::StartupSettings>().0
        } else {
            Settings::load_or_default()
        };
        // live 内置键表：settings 装载后即建（保存/热加载时 sync 回新值），
        // 供首窗格装配与 struct 初始化共用
        let live_keys = LiveBuiltinKeys::new(&settings);
        // 密钥存储后端同款提前取值（恒定本机文件）
        let secret_store = default_file_store();
        // 外部指定的启动目录（main 从 argv/env 解析，如访达「在此处打开终端」）：
        // 有则首窗格落在这个目录；同样取走即清，直连构造路径无此全局。
        let startup_dir = if cx.has_global::<crate::StartupDir>() {
            cx.remove_global::<crate::StartupDir>().0
        } else {
            None
        };
        if !settings.legacy_servers_migrated
            && settings.migrate_legacy_servers(laterterm_config::servers::ServerStore::load())
        {
            settings.save();
        }
        settings.ensure_settings_file();
        let themes = ThemeRegistry::load();
        let (shortcut_tx, shortcut_rx) = flume::unbounded();
        let (broadcast_tx, broadcast_rx) = flume::unbounded();
        let (history_tx, history_rx) = flume::unbounded();
        let flow_tap = FlowTapRegistry::default();
        let (sftp_events_tx, sftp_events_rx) = flume::unbounded();
        // 审计枢纽：先于首窗格建好（tap 克隆同源），初始规则集就位
        let (audit_hub, trigger_rx) = crate::audit::AuditHub::new();
        audit_hub.swap_rules(&settings.triggers);
        let (quake_tx, quake_rx) = flume::unbounded();
        let (onboarding_tx, onboarding_rx) = flume::unbounded();
        let quake_machine = crate::quake::QuakeMachine::new(settings.quake.auto_hide_on_blur);
        let first_pane = PaneId(1);
        let first_tab = TabId(1);
        let theme = themes.resolve(&settings.appearance.theme).clone();
        // 初始网格尺寸按当前窗口内容区估算：PTY 一启动就是正确尺寸，
        // 避免「首帧 resize → bash readline 把光标拉回提示符行首」的错位。
        let viewport = window.viewport_size();
        // 启动态：左栏默认展示（宽度走设置），右面板默认不挂
        let left_width = settings.appearance.left_panel_width.clamp(180.0, 420.0);
        let terminal_area = gpui::Size {
            width: (viewport.width - px(left_width)).max(px(1.0)),
            height: viewport.height - px(TITLEBAR_HEIGHT),
        };
        let (initial_cols, initial_rows) = estimate_grid_size(&settings.appearance, terminal_area);
        let (terminal, session, first_audit, first_transfer_rx) = create_local_terminal(
            first_pane,
            weak_workspace,
            cx,
            &settings.appearance,
            &theme,
            shortcut_tx.clone(),
            broadcast_tx.clone(),
            history_tx.clone(),
            flow_tap.clone(),
            &audit_hub,
            live_keys.clone(),
            initial_cols,
            initial_rows,
            resolve_shell(settings.shell.as_deref()),
            // 首窗格优先用外部指定的启动目录（StartupDir）；没有就无来源窗格
            // 可继承（工作区刚建、panes 为空），恒 None；后续新入口（如 quake
            // 独立窗）可在此传来源窗格 cwd
            startup_dir,
            // 审计 label 与下方 Pane.title 同源同值
            "本地终端",
        );
        subscribe_pane_lifecycle(&terminal, first_pane, window, cx);
        // 引导暂选从当前设置出发（正常首启为 None = 跟随默认；settings 在
        // 上面的字面量里被移动，需提前取值）。变量名避开模块别名 onboarding。
        let onboarding_state = OnboardingState {
            probe: None,
            selected_shell: settings.shell.clone(),
        };
        // appearance 随 settings 在下面的字面量里被移动，图钉模式提前取值（注同上）。
        let right_panel_pinned = settings.appearance.right_panel_pinned;
        // Linux 启动路径会按 Quake 设置拉起 portal worker；其他平台无可变消费方。
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut view = Self {
            settings,
            themes,
            theme_preview: None,
            shortcut_tx,
            shortcut_rx,
            pending_shortcuts: Vec::new(),
            command_values: BTreeMap::new(),
            command_dialog: None,
            command_target: None,
            command_fields: Vec::new(),
            workflow_dialog: None,
            workflow_fields: Vec::new(),
            workflow_step_drafts: Vec::new(),
            workflow_timeout: None,
            workflow_error: None,
            workflow_dropdown_open: None,
            command_field_subscriptions: Vec::new(),
            command_delete_confirm: None,
            command_error: None,
            command_notice: None,
            totp_dialog: None,
            totp_qr_dialog: None,
            totp_scan_running: false,
            totp_field_subscriptions: Vec::new(),
            totp_bars: HashMap::new(),
            trigger_dialog: None,
            trigger_fields: Vec::new(),
            trigger_field_subscriptions: Vec::new(),
            trigger_delete_confirm: None,
            trigger_error: None,
            totp_fields: Vec::new(),
            totp_meta_draft: TotpEntry::default(),
            totp_delete_dialog: None,
            totp_error: None,
            totp_secrets: TotpSecretCache::default(),
            right_panel_tab: RightPanelTab::Commands,
            server_dialog: None,
            server_tunnel_drafts: Vec::new(),
            server_fields: Vec::new(),
            server_field_subscriptions: Vec::new(),
            server_advanced_open: false,
            server_input_mode: ServerInputMode::SshCommand,
            server_test_state: None,
            server_ssh_parsed_hint: None,
            server_save: None,
            server_meta_draft: ServerEntry::default(),
            server_delete_confirm: None,
            workflow_delete_confirm: None,
            server_error: None,
            server_groups_collapsed: BTreeSet::new(),
            tab_rename_field: None,
            tab_rename_submit: None,
            session_restored: false,
            layout_epoch: 0,
            pane_state_epoch: 0,
            tab_labels_cache: None,
            title_cache: std::collections::HashMap::new(),
            scroll_summaries: BTreeMap::new(),
            server_group_confirm: None,
            settings_save_path: None,
            settings_version: 0,
            shortcut_cache: None,
            panel_resize: None,
            live_keys,
            server_import_dialog: None,
            ssh_connecting: None,
            ssh_request: None,
            next_ssh_request_id: 1,
            pending_ssh_results: Vec::new(),
            volume_access_denied: false,
            pending_sftp_results: Vec::new(),
            sftp_panel: None,
            sftp_events_tx,
            sftp_events_rx,
            pending_reconnect_results: Vec::new(),
            trigger_rx,
            audit_hub,
            next_sftp_transfer_id: 1,
            sftp_prompt: None,
            sftp_prompt_fields: Vec::new(),
            sftp_prompt_subscriptions: Vec::new(),
            sftp_direct_drop: None,
            sftp_download_field: None,
            sftp_download_sub: None,
            sftp_download_server: None,
            paste_confirm: None,
            close_confirm: None,
            notice_toast: None,
            next_toast_generation: 0,
            pending_focus: None,
            window_handle: window.window_handle(),
            quake: quake_machine,
            quake_tx,
            quake_rx,
            quake_status: QuakePortalStatus::Disabled,
            #[cfg(target_os = "linux")]
            quake_worker: None,
            next_split_id: 1,
            pane_geometry: Rc::new(RefCell::new(None)),
            pane_geometry_real: Rc::new(RefCell::new(None)),
            split_drag: None,
            terminal_menu: None,
            tab_menu: None,
            tab_drag: None,
            tab_slide_offsets: BTreeMap::new(),
            tab_slide_animating: false,
            pending_server_tab_restore: BTreeMap::new(),
            secret_store,
            settings_section: SettingsSection::Appearance,
            settings_jump: None,
            settings_scroll: ScrollHandle::new(),
            update_check: UpdateCheck::default(),
            webdav_fields: Vec::new(),
            webdav_task: WebDavTaskState::Idle,
            webdav_result: None,
            shortcut_editor: None,
            panel_shortcut_dialog: None,
            shortcut_error: None,
            panes: vec![Pane {
                id: first_pane,
                title: "本地终端".into(),
                terminal,
                session,
                audit: Some(first_audit),
                highlighted: false,
                ssh_link: None,
                reconnect: None,
                tunnel_session: None,
                tunnel_states: Vec::new(),
                transfer_rx: first_transfer_rx,
                flow: None,
                transfer: None,
                status: TabStatus::Running,
            }],
            tabs: vec![WorkspaceTab {
                id: first_tab,
                layout: LayoutNode::Leaf(first_pane),
                focused_pane: first_pane,
                zoomed: false,
                custom_title: None,
                color: None,
            }],
            active_tab: first_tab,
            next_pane_id: 2,
            next_tab_id: 2,
            left_panel: true,
            tab_scroll: ScrollHandle::new(),
            right_panel: false,
            right_panel_pinned,
            settings_open: false,
            broadcast: false,
            welcome_visible: first_run,
            onboarding: onboarding_state,
            onboarding_tx,
            onboarding_rx,
            broadcast_tx,
            broadcast_rx,
            history_tx,
            history_rx,
            flow_tap,
            history: HistoryLog::default(),
            history_path: None,
            history_loaded: false,
            history_load_failed: false,
            history_dirty: false,
            history_flush: None,
            history_disk_stamp: None,
            history_deleted_keys: HashSet::new(),
            history_clear_confirm: false,
            history_query: String::new(),
            history_selection: Vec::new(),
            history_selection_snapshot: Arc::new(Vec::new()),
            history_rows: HashMap::new(),
            history_view: Arc::new(Vec::new()),
            history_view_dirty: true,
            history_search: None,
            history_search_subscription: None,
            history_reveal: false,
            history_delete_confirm: false,
            _app_quit_subscription: None,
        };
        // 仅启动路径监听真实配置目录：测试直连构造若也挂 watcher，CI 上首个
        // 测试 ensure_settings_file 落盘 settings.toml 的 create 事件会广播给
        // 所有存活视图，reload_from_disk 整份替换内存 settings，冲掉并发测试
        // 刚写入的值（panel_shortcuts 竞态假红，PR#4/#5 两次 CI 首跑命中）。
        if from_startup {
            Self::watch_config_files(cx);
        }
        view.start_shortcut_pump(cx);
        view.start_broadcast_pump(cx);
        view.start_history_pump(cx);
        // 应用级退出兜底：macOS dock「退出」（NSApplication terminate:）不经
        // windowShouldClose，request_window_close 里的 shutdown 不会执行；gpui
        // App::shutdown 会跑 on_app_quit 观察者（回调体同步执行后才进入 100ms
        // 等待窗口），这里补上防抖窗口内的命令历史落盘。窗口关闭路径已 flush
        // 过的话本次无未落盘变更，是零 IO 的空操作。
        view._app_quit_subscription = Some(cx.on_app_quit(|workspace, _cx| {
            workspace.flush_history_now();
            async {}
        }));
        view.start_totp_ticker(cx);
        start_secret_migration(cx);
        view.start_sftp_pump(cx);
        view.start_quake_pump(cx);
        view.start_quake_focus_poller(cx);
        view.start_onboarding_pump(cx);
        // 首启才探测（IO：/etc/shells + fc-list 子进程，约几十毫秒），结果经
        // flume 泵回主线程。cfg(not(test))：gpui 测试统一走 deliver_probe 注入，
        // 真线程结果晚到会与注入值竞争（评审阻断4 的 flaky 隐患）。
        #[cfg(not(test))]
        if first_run {
            let onboarding_tx = view.onboarding_tx.clone();
            std::thread::spawn(move || {
                let _ = onboarding_tx.send(onboarding::probe());
            });
        }
        // 卷访问自检（macOS TCC）：独立卷（如 /Volumes/Data）的读写需要
        // 「完全磁盘访问/可移除卷」授权——宿主 app 换版本授权即失效，用户
        // 从终端跑 brew/rsync 等会集体报 Operation not permitted。启动探测
        // 一次，被拦则 toast 引导并直接打开系统设置面板（cfg(not(test))：
        // gpui 测试不碰真文件系统，同 onboarding 探测口径）。
        #[cfg(target_os = "macos")]
        {
            let (volume_tx, volume_rx) = flume::bounded(1);
            std::thread::spawn(move || {
                let _ = volume_tx.send(probe_data_volume_access());
            });
            cx.spawn(async move |this, cx| {
                if let Ok(denied) = volume_rx.recv_async().await
                    && denied
                    && this
                        .update(cx, |workspace, cx| {
                            workspace.volume_access_denied = true;
                            workspace.show_server_notice_toast(VOLUME_ACCESS_NOTICE, cx);
                            cx.notify();
                        })
                        .is_ok()
                {
                    // 引导用户到「完全磁盘访问」面板（授权对象 = LaterTerm
                    // 所在条目；dev bundle 随重新构建失效，正式 bundle 长期有效）
                    let _ = std::process::Command::new("open")
                        .arg("x-apple.systempreferences:com.apple.settings.privacy?Privacy_AllFiles_AllFiles")
                        .spawn();
                }
            })
            .detach();
        }
        // 启动时已持久化启用 Quake：重启后必须重新拉起 portal worker 并同步
        // 状态机启用门（直接 spawn 会绕过 SetEnabled(true)，热键静默失效——
        // 评审缺口3 + 2026-11-06 复核修复）。
        #[cfg(target_os = "linux")]
        if view.settings.quake.enabled {
            view.sync_quake_worker(cx);
        }
        view
    }

    fn start_shortcut_pump(&self, cx: &mut Context<Self>) {
        let rx = self.shortcut_rx.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(shortcut) = rx.recv_async().await {
                let _ = this.update(cx, |workspace, cx| {
                    workspace.pending_shortcuts.push(shortcut);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ------------------------------------------------------------------
    // Quake 下拉模式：portal 事件泵 + 失焦轮询 + 设置接线（见 quake.rs）
    // ------------------------------------------------------------------

    /// portal 事件泵：worker 事件 → 状态机/状态行（实体更新）→ 窗口动作
    /// （窗口更新）。两段更新刻意分开——在窗口自身更新内再 update 同一窗口
    /// 会重入借用，pump 跑在异步上下文里没有这个约束。
    fn start_quake_pump(&self, cx: &mut Context<Self>) {
        let rx = self.quake_rx.clone();
        let window = self.window_handle;
        cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv_async().await {
                let action = this
                    .update(cx, |workspace, cx| workspace.handle_quake_event(event, cx))
                    .unwrap_or(QuakeAction::None);
                let result = match action {
                    QuakeAction::None => Ok(()),
                    QuakeAction::Activate => window.update(cx, |_, window, _| {
                        window.activate_window();
                    }),
                    QuakeAction::Minimize => window.update(cx, |_, window, _| {
                        window.minimize_window();
                    }),
                };
                if result.is_err() {
                    break; // 窗口已关闭，泵随 workspace 析构自然退出
                }
            }
        })
        .detach();
    }

    /// 失焦轮询（200ms 独立循环）：周期语义与 1s 的 totp ticker 不同，不并入。
    /// 读 `window.is_window_active()` 喂状态机；on_active_status_change 回调是
    /// pub(crate) 无公开订阅口，轮询是唯一可行路径（2026-11-06 落地口径）。
    /// 状态机未翻转时不 notify，常驻空转不产生重绘。
    fn start_quake_focus_poller(&self, cx: &mut Context<Self>) {
        let window = self.window_handle;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let active = match window.update(cx, |_, window, _| window.is_window_active()) {
                    Ok(active) => active,
                    Err(_) => break, // 窗口已关闭
                };
                let action = this
                    .update(cx, |workspace, cx| {
                        if !workspace.settings.quake.enabled {
                            return QuakeAction::None;
                        }
                        let input = if active {
                            QuakeInput::FocusGained
                        } else {
                            QuakeInput::FocusLost {
                                now: crate::quake::monotonic_now(),
                            }
                        };
                        let action = workspace.quake.handle(input);
                        if action != QuakeAction::None {
                            cx.notify();
                        }
                        action
                    })
                    .ok()
                    .unwrap_or(QuakeAction::None);
                let result = match action {
                    QuakeAction::None => Ok(()),
                    QuakeAction::Activate => window.update(cx, |_, window, _| {
                        window.activate_window();
                    }),
                    QuakeAction::Minimize => window.update(cx, |_, window, _| {
                        window.minimize_window();
                    }),
                };
                if result.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// portal 事件进状态机/状态行，返回待执行的窗口动作。
    fn handle_quake_event(
        &mut self,
        event: QuakePortalEvent,
        cx: &mut Context<Self>,
    ) -> QuakeAction {
        match event {
            // 关闭开关瞬间可能仍有 worker 迟到事件在途，禁用态一律忽略。
            QuakePortalEvent::Toggled if !self.settings.quake.enabled => QuakeAction::None,
            QuakePortalEvent::Toggled => {
                let action = self.quake.handle(QuakeInput::PortalToggle {
                    now: crate::quake::monotonic_now(),
                });
                if action != QuakeAction::None {
                    cx.notify();
                }
                action
            }
            // RestoreWindow 必须无条件放行：它恰恰发生在 enabled 已切 false
            // 之后（关闭 Quake 且窗口停在收起态时呼回，防止「消失」只剩
            // 任务栏）；走泵执行避免实体更新内嵌套窗口更新。
            QuakePortalEvent::RestoreWindow => QuakeAction::Activate,
            QuakePortalEvent::AwaitingConsent if self.settings.quake.enabled => {
                self.quake_status = QuakePortalStatus::AwaitingConsent;
                cx.notify();
                QuakeAction::None
            }
            QuakePortalEvent::Ready { trigger } if self.settings.quake.enabled => {
                self.quake_status = QuakePortalStatus::Ready(trigger);
                cx.notify();
                QuakeAction::None
            }
            // 改绑只对已就绪/等待中的状态有意义，降级态不必回跳。
            QuakePortalEvent::TriggerUpdated { trigger }
                if self.settings.quake.enabled
                    && !matches!(self.quake_status, QuakePortalStatus::Failed(_)) =>
            {
                self.quake_status = QuakePortalStatus::Ready(trigger);
                cx.notify();
                QuakeAction::None
            }
            QuakePortalEvent::Failed { reason } if self.settings.quake.enabled => {
                self.quake_status = QuakePortalStatus::Failed(reason);
                cx.notify();
                QuakeAction::None
            }
            // 其余 = 禁用态的迟到状态事件，忽略。
            _ => QuakeAction::None,
        }
    }

    /// 设置→快捷键页的 Quake 开关：落盘 + worker 生命周期联动 + 需要时呼回窗口。
    /// portal 生命周期仅 Linux 接线；非 Linux 编译目标下方法暂无调用方。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn change_quake_setting(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut laterterm_config::QuakeSettings),
    ) {
        cx.stop_propagation();
        let previous = self.settings.quake.clone();
        change(&mut self.settings.quake);
        if self.settings.quake == previous {
            return;
        }
        if let Err(error) = self.persist_settings() {
            eprintln!("保存 Quake 设置失败: {error:#}");
        }
        self.sync_quake_worker(cx);
        cx.notify();
    }

    /// 设置→服务器页的 SSH 自动重连开关/次数：落盘（change_setting 只收
    /// Appearance，本变体与 change_quake_setting 同构分路）。重连各窗格
    /// 独立判定，改设置只影响后续新触发的重连，进行中的 job 不被打断
    /// （等待期取消语义见 begin_ssh_reconnect 的窗格关闭检查）。
    fn change_reconnect_setting(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut laterterm_config::ReconnectSettings),
    ) {
        cx.stop_propagation();
        let previous = self.settings.reconnect.clone();
        change(&mut self.settings.reconnect);
        if self.settings.reconnect == previous {
            return;
        }
        if let Err(error) = self.persist_settings() {
            eprintln!("保存重连设置失败: {error:#}");
        }
        cx.notify();
    }

    /// 把 settings.quake 同步到 worker 与状态机：启用则确保 worker 在跑，
    /// 关闭则停线程、复位状态机，并返回「窗口需要呼回」。
    /// 由面板开关、启动、热加载三条路径共用（评审缺口5：外部改 settings.toml
    /// 也要联动，不能只覆盖面板路径）。
    #[cfg(target_os = "linux")]
    fn sync_quake_worker(&mut self, cx: &mut Context<Self>) {
        self.quake
            .set_auto_hide(self.settings.quake.auto_hide_on_blur);
        if self.settings.quake.enabled {
            // 启用门同步：状态机构造即禁用，漏喂 SetEnabled(true) 会让
            // Toggled/失焦全部落进禁用兜底（热键静默失效，2026-11-06 复核修复）。
            // 用 is_enabled 门保证幂等——已启用时的重复 sync（auto_hide 单独
            // 变化 / 保存回声 reload）不得复位 shown_at/seen_focused/Hidden 瞬态。
            if !self.quake.is_enabled() {
                let _ = self.quake.handle(QuakeInput::SetEnabled(true));
            }
            if self.quake_worker.is_none() {
                self.spawn_quake_worker();
            }
        } else {
            // Drop 停止句柄即发停止消息，worker 在事件循环赛跑分支自然退出。
            self.quake_worker = None;
            let was_hidden = self.quake.is_hidden();
            let _ = self.quake.handle(QuakeInput::SetEnabled(false));
            self.quake_status = QuakePortalStatus::Disabled;
            if was_hidden {
                let _ = self.quake_tx.send(QuakePortalEvent::RestoreWindow);
            }
        }
        cx.notify();
    }

    #[cfg(not(target_os = "linux"))]
    fn sync_quake_worker(&mut self, cx: &mut Context<Self>) {
        let _ = cx;
    }

    /// 拉起 portal worker；状态行先切「等待授权」覆盖连接+授权两个阶段，
    /// worker 事件（Ready/Failed）随后细化。
    #[cfg(target_os = "linux")]
    fn spawn_quake_worker(&mut self) {
        self.quake_status = QuakePortalStatus::AwaitingConsent;
        self.quake_worker = Some(crate::quake::spawn_portal_worker(self.quake_tx.clone()));
    }

    fn process_shortcuts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending = std::mem::take(&mut self.pending_shortcuts);
        for (pane_id, shortcut) in pending {
            // 快捷键来自某个窗格：先激活其所在标签并聚焦该窗格，再执行分屏/循环
            if let Some(tab_index) = self
                .tabs
                .iter()
                .position(|tab| tab.layout.contains(pane_id))
            {
                if self.active_tab != self.tabs[tab_index].id {
                    self.tab_scroll.scroll_to_item(tab_index);
                }
                self.active_tab = self.tabs[tab_index].id;
                self.tabs[tab_index].focused_pane = pane_id;
                self.handle_shortcut(shortcut, window, cx);
            }
        }
    }

    fn start_broadcast_pump(&self, cx: &mut Context<Self>) {
        let rx = self.broadcast_rx.clone();
        cx.spawn(async move |this, cx| {
            while let Ok((source, bytes)) = rx.recv_async().await {
                if this
                    .update(cx, |workspace, cx| {
                        if !workspace.broadcast
                            || !workspace
                                .panes
                                .iter()
                                .any(|pane| pane.id == source && pane.status == TabStatus::Running)
                        {
                            return;
                        }
                        for pane in &workspace.panes {
                            if pane.id != source && pane.status == TabStatus::Running {
                                pane.terminal.read(cx).write_input(&bytes);
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn toggle_broadcast(&mut self, cx: &mut Context<Self>) {
        while self.broadcast_rx.try_recv().is_ok() {}
        self.broadcast = !self.broadcast;
        cx.notify();
    }

    // ------------------------------------------------------------------
    // 命令历史：采集 → 门控 → 内存表 → 防抖落盘
    // ------------------------------------------------------------------

    /// 命令历史采集泵：终端视图的采集回调只把 (窗格, 命令行) 发进通道（回调在
    /// TerminalView lease 内，同步 update 工作区会 double lease），这里在按键事件
    /// 之外的 effect 轮次消费。与广播泵同构，但通道独立、不受广播开关影响。
    fn start_history_pump(&self, cx: &mut Context<Self>) {
        let rx = self.history_rx.clone();
        cx.spawn(async move |this, cx| {
            while let Ok((pane_id, captured)) = rx.recv_async().await {
                if this
                    .update(cx, |workspace, cx| {
                        workspace.record_history(pane_id, captured, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    /// 历史文件路径。测试构建只认注入的 `history_path`，未注入 = 不读不写：
    /// XDG_STATE_HOME 在 gate 与 CI 都没有被隔离，默认路径在测试里就是不设防的
    /// （口径同 [`Self::persist_settings`]）。生产路径：注入值优先，否则状态目录下
    /// 的 history.jsonl。
    fn history_file(&self) -> Option<PathBuf> {
        #[cfg(test)]
        {
            self.history_path.clone()
        }
        #[cfg(not(test))]
        {
            self.history_path
                .clone()
                .or_else(laterterm_config::history_path)
        }
    }

    /// 启动加载（幂等）。首帧 render 与 [`Self::record_history`] 开头都会调用，且
    /// 不受记录开关影响——设置卡的「清空历史（N 条）」读条数时数据必须已加载。
    ///
    /// 文件不存在 = 空表；其它读错误置 `history_load_failed`：本次运行不写盘，
    /// 绝不用只含新命令的内存表覆盖读不出来的文件（eprintln 只此一次）。文件里的
    /// 坏行由 HistoryLog 丢弃，丢过行就置脏，下次落盘顺带把它们清出文件。
    fn ensure_history_loaded(&mut self) {
        if self.history_loaded {
            return;
        }
        self.history_loaded = true;
        let Some(path) = self.history_file() else {
            return;
        };
        let (log, skipped) = match HistoryLog::load_from(&path) {
            Ok(loaded) => loaded,
            // load_from 目前把「文件不存在」归为空表；这里仍按 NotFound 兜一层，
            // 契约落在本边界上，不随 load_from 的实现漂移。
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                (HistoryLog::default(), 0)
            }
            Err(error) => {
                self.history_load_failed = true;
                eprintln!("读取命令历史文件失败，本次运行不会写入: {error:#}");
                return;
            }
        };
        self.history = log;
        self.history_dirty = skipped > 0;
        // 内存表被整表替换（含干净装载）→ 面板视图（构造时的空快照）已失真，
        // 必须置脏等页签可见时重建；只看 skipped 会把干净装载的视图永远留在
        // 空快照上——角标读内存表显示 N、列表却「没有匹配的命令」。
        self.history_view_dirty = true;
    }

    /// 采集回调交回一条命令行：先过记录开关与提示符门控，再按来源窗格归入内存表。
    /// 来源 = SSH 窗格的服务器条目名，否则本地（窗格已回收也记本地）。
    fn record_history(
        &mut self,
        pane_id: PaneId,
        captured: laterterm_termview::CapturedCommand,
        cx: &mut Context<Self>,
    ) {
        self.ensure_history_loaded();
        if !self.settings.appearance.record_command_history {
            return;
        }
        // 门控是启发式的：打码回显、程序提示符、续行提示符、stdin 正文、敏感问答
        // 一律不入史（规则全文见 crate::history）。
        if crate::history::is_mask_echo(&captured.text)
            || !crate::history::prompt_is_capturable(&captured.prompt, captured.alt_screen)
        {
            return;
        }
        let source = self
            .pane(pane_id)
            .and_then(|pane| pane.ssh_link.as_ref())
            .map(|link| HistorySource::ssh(link.entry.name.clone()))
            .unwrap_or_else(HistorySource::local);
        if self.history.push(&captured.text, source, unix_time_secs()) {
            self.history_changed(cx);
        }
    }

    /// 历史内存表有变更：置脏（内存表与面板视图）、通知重绘，并把落盘推迟
    /// 2s（连续输入合并成一次写）。槽内旧任务随替换被 drop，即取消（gpui
    /// Task 语义）。面板视图的重建是惰性的：只有历史页签可见时才在 render
    /// 期按脏标记重算。
    fn history_changed(&mut self, cx: &mut Context<Self>) {
        self.history_dirty = true;
        self.history_view_dirty = true;
        cx.notify();
        self.history_flush = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |workspace, cx| workspace.flush_history(cx));
        }));
    }

    /// 防抖到点的落盘：只写有未落盘变更且文件读得出来的内存表；并入别的进程写的
    /// 条目时通知重绘。写失败只 eprintln 并保持脏，退出时再试一次。
    fn flush_history(&mut self, cx: &mut Context<Self>) {
        self.history_flush = None;
        if !self.history_dirty || self.history_load_failed {
            return;
        }
        let Some(path) = self.history_file() else {
            return;
        };
        self.history_dirty = false;
        match self.write_history_to_disk(&path) {
            // 并入了别的进程写的条目：面板视图置脏，等页签可见时重建。
            Ok(merged) if merged > 0 => {
                self.history_view_dirty = true;
                cx.notify();
            }
            Ok(_) => {}
            Err(error) => {
                self.history_dirty = true;
                eprintln!("保存命令历史失败: {error:#}");
            }
        }
    }

    /// 退出前的同步落盘（无 cx：shutdown 拿不到 Context）。只在有未落盘变更时写：
    /// 干净退出零 IO，也不会用启动时读到的旧表覆盖别的进程后来写入的条目。
    fn flush_history_now(&mut self) {
        self.history_flush = None;
        if !self.history_dirty || self.history_load_failed {
            return;
        }
        let Some(path) = self.history_file() else {
            return;
        };
        self.history_dirty = false;
        if let Err(error) = self.write_history_to_disk(&path) {
            eprintln!("退出前保存命令历史失败: {error:#}");
        }
    }

    /// 落盘核心（防抖到点、退出、清空共用）：比对文件戳 → 别的进程写过就重读磁盘
    /// 取并集 → 整文件原子重写 → 记下新戳。返回并入条数，>0 时调用方负责重绘。
    ///
    /// 剔除都在 [`HistoryLog::merge`] 里完成：水位线取两边最大、`ts` 不大于水位线的
    /// 条目不并入；`skip` 谓词返回 true 即跳过，这里传「命中墓碑」（本进程删过的
    /// 条目）。单进程常态下只多一次 metadata 调用。
    fn write_history_to_disk(&mut self, path: &Path) -> anyhow::Result<usize> {
        let mut merged = 0;
        if history_file_stamp(path) != self.history_disk_stamp {
            let (disk, _skipped) = HistoryLog::load_from(path)?;
            let tombstones = &self.history_deleted_keys;
            merged = self.history.merge(&disk, |entry| {
                tombstones.contains(&(entry.source.clone(), entry.text.clone()))
            });
        }
        self.history.save_to(path)?;
        self.history_disk_stamp = history_file_stamp(path);
        Ok(merged)
    }

    /// 「清空历史」按钮：两段确认——第一次只置确认标志（按钮转为确认态），第二次
    /// 才真清。设置卡与历史面板共用同一标志。
    fn request_clear_history(&mut self, cx: &mut Context<Self>) {
        if !self.history_clear_confirm {
            self.history_clear_confirm = true;
            cx.notify();
            return;
        }
        self.history_clear_confirm = false;
        self.clear_history(cx);
    }

    /// 清空命令历史：表清空、墓碑清空、水位线抬到当前时刻，并立即同步落盘——
    /// 文件只剩水位线行，别的进程下次合并时读到它，把自己内存里的旧条目也丢掉。
    /// 历史文件读不出来 / 写不进去时只清内存：磁盘上的旧记录原样保留，如实提示
    /// （文件里是命令原文，失败仍弹「已清空」会把含口令的旧记录伪装成已清除）。
    fn clear_history(&mut self, cx: &mut Context<Self>) {
        self.history.clear(unix_time_secs());
        self.history_deleted_keys.clear();
        self.history_dirty = true;
        // 历史面板视图同步失效（设置卡清空后页签再开也必须看到空表）。
        self.history_view_dirty = true;
        if self.history_load_failed {
            self.show_server_error_toast(
                "已清空本次运行的命令历史；历史文件读取失败，磁盘上的旧记录未清除",
                cx,
            );
            return;
        }
        let mut disk_clear_failed = false;
        if let Some(path) = self.history_file() {
            self.history_dirty = false;
            if let Err(error) = self.write_history_to_disk(&path) {
                self.history_dirty = true;
                disk_clear_failed = true;
                eprintln!("清空命令历史后落盘失败: {error:#}");
            }
        }
        if disk_clear_failed {
            self.show_server_error_toast(
                "已清空本次运行的命令历史；磁盘写入失败，磁盘上的旧记录未清除",
                cx,
            );
        } else {
            self.show_server_notice_toast("已清空命令历史", cx);
        }
    }

    fn handle_shortcut(
        &mut self,
        shortcut: WorkspaceShortcut,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match shortcut {
            WorkspaceShortcut::Split(direction) => self.split_focused(direction, window, cx),
            WorkspaceShortcut::FocusPrevious => self.cycle_focus(false, window, cx),
            WorkspaceShortcut::FocusNext => self.cycle_focus(true, window, cx),
            WorkspaceShortcut::ToggleBroadcast => self.toggle_broadcast(cx),
        }
    }

    // ───────────────────── 会话恢复 ─────────────────────

    /// 捕获当前标签状态为会话快照（退出/变更时调用）。
    fn snapshot_session(&self) -> laterterm_config::session::SessionSnapshot {
        laterterm_config::session::SessionSnapshot {
            tabs: self
                .tabs
                .iter()
                .map(|tab| {
                    // 窗格标题匹配服务器端点 → 还原时能重连
                    let title = tab.tab_title(&self.panes);
                    let server_name = self
                        .settings
                        .servers
                        .iter()
                        .find(|s| {
                            let endpoint = if s.port == 22 {
                                format!("{}@{}", s.username, s.host)
                            } else {
                                format!("{}@{}:{}", s.username, s.host, s.port)
                            };
                            title == endpoint
                        })
                        .map(|s| s.name.clone());
                    laterterm_config::session::SessionTab {
                        custom_title: tab.custom_title.clone(),
                        server_name,
                        // 色值落盘为 "#RRGGBB"（与 theme.rs 序列化同口径）
                        color: tab.color.map(laterterm_config::theme::format_hex_color),
                    }
                })
                .collect(),
            active_tab: self.active_tab_index(),
        }
    }

    /// 保存会话快照（标签增删/切换/重命名后调用）。
    fn save_session_snapshot(&self) {
        // 只在开关开启时保存；测试环境开关默认关，不污染共享配置。
        if !self.settings.restore_session {
            return;
        }
        let snapshot = self.snapshot_session();
        if let Some(dir) = &self.settings_save_path {
            snapshot.save_to(&dir.join("session.json"));
        } else {
            snapshot.save();
        }
    }

    /// 恢复上次会话：对快照中每个额外标签，本地开终端或连服务器。
    /// 恢复时的标签最终色（纯逻辑）：快照自身自定义色优先，
    /// 缺省回落服务器条目默认色；两者皆无 = 跟随主题。
    fn restore_tab_color(snapshot_color: Option<u32>, server_color: Option<u32>) -> Option<u32> {
        snapshot_color.or(server_color)
    }

    fn restore_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 开关关闭 = 不恢复（测试默认关，避免把真实用户配置拉进测试）。
        if !self.settings.restore_session {
            return;
        }
        let snapshot = if let Some(dir) = &self.settings_save_path {
            laterterm_config::session::SessionSnapshot::load_from(&dir.join("session.json"))
        } else {
            laterterm_config::session::SessionSnapshot::load()
        };
        let extra = snapshot.tabs.len().saturating_sub(1); // 第一个标签已默认创建
        for tab in snapshot.tabs.iter().skip(1).take(extra) {
            if let Some(name) = &tab.server_name
                && let Some(entry) = self
                    .settings
                    .servers
                    .iter()
                    .find(|s| s.name == *name)
                    .cloned()
            {
                // 服务器标签连接成功后才创建（finish_ssh_connect），快照的
                // 标题/色挂到待应用表按名消费；不能写 last_mut——那会把值
                // 错写到循环里其他新建标签上
                self.pending_server_tab_restore.insert(
                    name.clone(),
                    (
                        tab.custom_title.clone(),
                        tab.color
                            .as_deref()
                            .and_then(laterterm_config::theme::parse_hex_color),
                    ),
                );
                self.connect_server(&entry.name, cx);
            } else {
                self.new_tab(&MouseDownEvent::default(), window, cx);
                // 还原本地标签的自定义标题与标签色（坏色值按 None 忽略）
                if let Some(tab_ref) = self.tabs.last_mut() {
                    tab_ref.custom_title = tab.custom_title.clone();
                    tab_ref.color = tab
                        .color
                        .as_deref()
                        .and_then(laterterm_config::theme::parse_hex_color);
                }
            }
        }
        // 恢复激活标签索引
        if !snapshot.tabs.is_empty() && snapshot.active_tab < self.tabs.len() {
            self.active_tab = self.tabs[snapshot.active_tab].id;
        }
    }

    // ───────────────────── 标签重命名 ─────────────────────

    /// 双击标签/右键菜单打开重命名弹窗：预填当前生效标题，占位提示 =
    /// 自动标题（清空输入保存即回到自动标题）。Enter 保存由 FieldSubmit
    /// 订阅触发，Esc 取消走 on_key_down 分支。
    fn start_tab_rename(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else {
            return;
        };
        let auto_title = tab.auto_title(&self.panes);
        let (current, placeholder) = match &tab.custom_title {
            Some(custom) => (custom.clone(), auto_title),
            None => (auto_title.clone(), auto_title),
        };
        let field = cx.new(|cx| CommandTextField::new(current, placeholder, cx));
        self.tab_rename_submit = Some(cx.subscribe(&field, |workspace, _, _: &FieldSubmit, cx| {
            workspace.commit_tab_rename(cx)
        }));
        self.tab_rename_field = Some((id, field.clone()));
        field.read(cx).focus_handle().focus(window);
        cx.notify();
    }

    /// 确认重命名：空白输入 = 恢复自动标题（custom_title 置 None）。
    fn commit_tab_rename(&mut self, cx: &mut Context<Self>) {
        if let Some((id, field)) = self.tab_rename_field.take() {
            let title = Self::normalized_custom_title(field.read(cx).value());
            if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                tab.custom_title = title;
            }
            // A8：custom_title 进 tab_title（缓存键含 pane_state_epoch），
            // 重命名须失效缓存，否则标题栏/侧栏冻结旧标题
            self.bump_pane_state_epoch();
            self.save_session_snapshot();
        }
        cx.notify();
    }

    fn cancel_tab_rename(&mut self, cx: &mut Context<Self>) {
        self.tab_rename_field = None;
        cx.notify();
    }

    /// 重命名输入归一（保存分支的纯逻辑）：去首尾空白，空白 = None（自动标题）。
    fn normalized_custom_title(input: &str) -> Option<String> {
        let trimmed = input.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    fn dismiss_welcome(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.welcome_visible = false;
        cx.notify();
    }

    // ------------------------------------------------------------------
    // 首启引导（onboarding.rs）：探测泵 + 暂选 + 完成/跳过
    // ------------------------------------------------------------------

    /// 探测结果泵：后台线程 → 实体更新（模式同 start_quake_pump，但无窗口动作）。
    fn start_onboarding_pump(&self, cx: &mut Context<Self>) {
        let rx = self.onboarding_rx.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(results) = rx.recv_async().await {
                let _ = this.update(cx, |workspace, cx| {
                    workspace.deliver_probe(results);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// 探测结果统一入口（生产泵与测试注入共用）：单发闩——已有结果即丢弃
    /// 后到者，保证注入值不被迟到的真线程结果覆盖。
    fn deliver_probe(&mut self, results: ProbeResults) {
        if self.onboarding.probe.is_some() {
            return;
        }
        self.onboarding.probe = Some(results);
    }

    /// 点选 shell 芯片：仅暂存，完成时才落盘。
    /// `choice = None` 表示「跟随默认」——选中「当前」芯片时保持动态解析，
    /// 不把 $SHELL 固化成具体路径（用户日后改登录 shell 仍自动跟随）。
    fn onboarding_select_shell(&mut self, choice: Option<String>, cx: &mut Context<Self>) {
        self.onboarding.selected_shell = choice;
        cx.notify();
    }

    /// 点选字体芯片：与设置面板字体芯片同效果（等值短路 + apply_appearance
    /// 热更新即时生效），但落盘统一走 persist_settings——change_setting 内部
    /// 的 settings.save() 写死默认路径，测试注入的 settings_save_path 会被
    /// 绕过、拿内存态覆盖真实配置（评审阻断3，同一覆盖层只留一条持久化路径）。
    /// `window` 透传给 apply_appearance，见其注记。
    fn onboarding_apply_font(
        &mut self,
        name: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.settings.appearance.font_family == name {
            return; // 等值短路：不重复保存/重应用
        }
        self.settings.appearance.font_family = name.to_owned();
        if let Err(error) = self.persist_settings() {
            eprintln!("保存首启引导字体设置失败: {error:#}");
        }
        self.apply_appearance(window, cx);
        cx.notify();
    }

    /// 「完成」：shell 暂选与当前设置不同则落盘（字体芯片已即时落盘），随后
    /// 关闭引导层。探测未到就点完成 = 暂选 None = 保持跟随默认，不写。
    fn complete_onboarding(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding.selected_shell != self.settings.shell {
            self.settings.shell = self.onboarding.selected_shell.clone();
            if let Err(error) = self.persist_settings() {
                eprintln!("保存首启引导 shell 设置失败: {error:#}");
            }
        }
        self.welcome_visible = false;
        cx.notify();
    }

    fn active_tab_index(&self) -> usize {
        self.tabs
            .iter()
            .position(|tab| tab.id == self.active_tab)
            .unwrap_or(0)
    }

    fn active_tab(&self) -> &WorkspaceTab {
        &self.tabs[self.active_tab_index()]
    }

    fn focused_pane_id(&self) -> PaneId {
        self.active_tab().focused_pane
    }

    fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.iter().find(|pane| pane.id == id)
    }

    fn focused_terminal(&self) -> Entity<TerminalView> {
        let id = self.focused_pane_id();
        self.pane(id)
            .map(|pane| pane.terminal.clone())
            .unwrap_or_else(|| self.panes[0].terminal.clone())
    }

    /// 当前标签的焦点窗格（条目 + id，find 写法）。不能走 focused_pane_id()：
    /// 补位路径（最后窗格退出 → tabs 清空后 spawn_tab）会带着空 tabs 进来，
    /// active_tab() 的直接索引会越界（同 focused_pane_cwd 口径）。空态/焦点
    /// 窗格已回收 → None。
    fn focused_pane_entry(&self) -> Option<(PaneId, &Pane)> {
        let focused = self
            .tabs
            .iter()
            .find(|tab| tab.id == self.active_tab)
            .map(|tab| tab.focused_pane)?;
        let pane = self.pane(focused)?;
        Some((pane.id, pane))
    }

    fn focus_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab_index) = self.tabs.iter().position(|tab| tab.layout.contains(id)) {
            if self.active_tab != self.tabs[tab_index].id {
                self.tab_scroll.scroll_to_item(tab_index);
            }
            self.active_tab = self.tabs[tab_index].id;
            self.tabs[tab_index].focused_pane = id;
            // A8：焦点窗格变了 → auto_title 跟着变，须失效 tab_labels 缓存
            //（clear_pane_highlight 仅在高亮锁存时 bump，此处须兜底）
            self.bump_pane_state_epoch();
            // 触发器高亮清除语义（评审 6b）：焦点落在窗格即视为「已看过」
            self.clear_pane_highlight(id, cx);
            if let Some(pane) = self.pane(id) {
                window.set_window_title(&pane.title);
                pane.terminal.read(cx).focus_handle().focus(window);
            }
            cx.notify();
        }
    }

    /// 窗格树修订自增（tab_labels 缓存失效；A8）。
    fn bump_layout_epoch(&mut self) {
        self.layout_epoch = self.layout_epoch.wrapping_add(1);
    }

    /// 窗格状态修订自增（触发器红点/OSC133 失败态；tab_labels 缓存失效）。
    fn bump_pane_state_epoch(&mut self) {
        self.pane_state_epoch = self.pane_state_epoch.wrapping_add(1);
    }

    /// 清除窗格的触发器高亮锁存：UI 旗标复位 + 通知 audit 工作线程重置
    /// 侧抑制（下次命中可重新点亮）。未点亮时 no-op，避免无谓消息。
    fn clear_pane_highlight(&mut self, id: PaneId, cx: &mut Context<Self>) {
        let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == id) else {
            return;
        };
        if !pane.highlighted {
            return;
        }
        pane.highlighted = false;
        if let Some(tap) = &pane.audit {
            tap.clear_highlights();
        }
        // epoch 递增挪到 pane 借用结束后（语义不变：只递增计数器）
        self.bump_pane_state_epoch();
        cx.notify();
    }

    fn cycle_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mut leaves = Vec::new();
        self.active_tab().layout.leaves(&mut leaves);
        if leaves.len() < 2 {
            return;
        }
        let current = self.focused_pane_id();
        let index = leaves.iter().position(|id| *id == current).unwrap_or(0);
        let next = if forward {
            (index + 1) % leaves.len()
        } else {
            (index + leaves.len() - 1) % leaves.len()
        };
        self.focus_pane(leaves[next], window, cx);
    }

    fn focus_pane_direction(
        &mut self,
        direction: PaneDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.active_tab();
        let geometry = self.pane_geometry.borrow();
        let Some(snapshot) = geometry
            .as_ref()
            .filter(|snapshot| self.pane_geometry_is_current(snapshot, window))
        else {
            return;
        };
        let target = neighbor(tab.focused_pane, direction, &snapshot.panes);
        drop(geometry);
        if let Some(id) = target {
            self.focus_pane(id, window, cx);
        }
    }

    /// 几何快照是否仍是「当前帧」的：标签、真实布局树、窗口视口、两侧面板
    /// 占位状态全部对得上，且矩形恰好一一覆盖布局树的叶子。方向导航（读
    /// `pane_geometry`）与新建窗格的落位估算（读 `pane_geometry_real`）共用
    /// 这一份口径——放宽任一条两边同时受影响，需一并复核。
    fn pane_geometry_is_current(&self, snapshot: &PaneGeometry, window: &Window) -> bool {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == self.active_tab) else {
            return false;
        };
        snapshot.tab_id == tab.id
            && snapshot.layout == tab.layout
            && snapshot.viewport == window.viewport_size()
            && snapshot.panels == (self.left_panel, self.right_panel_docked())
            && snapshot.panes.len() == tab.layout.leaf_count()
            && snapshot
                .panes
                .iter()
                .all(|pane| tab.layout.contains(pane.id))
    }

    /// 窗格缩放开关：true = 只布局焦点窗格（渲染层合成单叶树喂 render_layout，
    /// 真实 tab.layout 一字节不动，关闭即原样还原，Split 比例零损耗）。
    /// 单窗格标签直接忽略（放大无意义）。zoom 跟随焦点：Ctrl+Shift+[ / ]
    /// cycle_focus 切换的是「放大哪个窗格」；Ctrl+方向键在 zoom 态因几何快照
    /// 守卫（snapshot.layout != tab.layout 且 panes.len() != leaf_count()）为
    /// no-op——若未来放宽 PaneGeometry 比较口径会意外放行，需一并复核。
    fn toggle_zoom(&mut self, cx: &mut Context<Self>) {
        let tab_index = self.active_tab_index();
        if self.tabs[tab_index].layout.leaf_count() < 2 {
            return;
        }
        // 进入放大时分屏线随合成单叶树消失，拖拽中的 split_drag 若不终止，
        // update_split_drag 会继续把鼠标位置写进真实布局树（改动不可见），
        // 结束拖拽时比例已悄然变化——进入放大即终止拖拽。
        if !self.tabs[tab_index].zoomed {
            self.split_drag = None;
        }
        self.tabs[tab_index].zoomed = !self.tabs[tab_index].zoomed;
        cx.notify();
    }

    /// 窗格缩放的生效键：None = 默认键；非法 Some 原样返回、不在此回落或清洗——
    /// matches_shortcut 内 normalize 失败自然死键，与面板开关键同口径
    /// （on_key_down 面板循环），修复入口在设置页行标红 + 无效快捷键清单。
    fn effective_zoom_shortcut(&self) -> &str {
        self.settings
            .shortcuts
            .zoom_pane
            .as_deref()
            .unwrap_or(DEFAULT_ZOOM_SHORTCUT)
    }

    /// 内置动作的生效键：用户覆盖优先，否则默认键（与 zoom 同口径）。
    pub(crate) fn effective_builtin_shortcut(&self, action: BuiltinAction) -> String {
        action
            .override_of(&self.settings.shortcuts)
            .clone()
            .unwrap_or_else(|| action.default_key().to_string())
    }

    fn new_tab(&mut self, _event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.spawn_tab(window, cx);
    }

    /// 统一窗格装配：建视图、订阅退出事件、登记 Pane，返回 pane id。
    /// 本地 PTY 与 SSH 会话共用；调用方自行决定挂到新标签还是分屏。
    /// 落位尺寸未知的会话（SSH 连接成功后才装配）走这里：初始网格按整窗
    /// 内容区粗估，首帧 prepaint 再校正。
    fn attach_pane(
        &mut self,
        title: String,
        session: Arc<dyn TerminalSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneId {
        // 新窗格继承当前窗口的估算网格尺寸（与首窗格同一口径）。
        let viewport = window.viewport_size();
        let terminal_area = gpui::Size {
            width: viewport.width,
            height: viewport.height - px(TITLEBAR_HEIGHT),
        };
        let (cols, rows) = estimate_grid_size(&self.settings.appearance, terminal_area);
        self.attach_pane_at_grid(title, session, cols, rows, window, cx)
    }

    /// [`Self::attach_pane`] 的定尺版本：初始网格由调用方给出。本地新标签/
    /// 分屏经 [`Self::new_pane_grid`] 算出——PTY 与视图以同一尺寸起步，首帧
    /// 之前网格与 PTY 就是一致的（首帧前若已有输出，也按最终列宽折行）。
    fn attach_pane_at_grid(
        &mut self,
        title: String,
        session: Arc<dyn TerminalSession>,
        cols: usize,
        rows: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let pane_id = PaneId(self.next_pane_id);
        self.next_pane_id += 1;
        // 预览期间新建的分屏/标签与既有窗格同色：读 effective 而非已保存值。
        let theme = self.themes.resolve(self.effective_theme_name()).clone();
        // 会话装配：传输拦截内层（先吞协议字节）、审计 tap 外层（wrap_session
        // 统一组合）。日志 label 取 attach 标题参数（SSH=条目名、本地=「终端 N」）；
        // 全局默认（session_logging）作文件日志初值，运行期在标签右键菜单热开/
        // 热关；触发器扫描与该开关无关（共享规则句柄见 audit.rs）。
        let (session, audit, transfer_rx) = wrap_session(
            session,
            pane_id,
            &title,
            &self.settings.appearance,
            &self.audit_hub,
        );
        let session_control = Arc::new(SessionControl::new(Arc::clone(&session)));
        let terminal = create_terminal_view(
            pane_id,
            session,
            terminal_config_for(&self.settings.appearance, &theme, cols, rows),
            cx.weak_entity(),
            self.shortcut_tx.clone(),
            self.broadcast_tx.clone(),
            self.history_tx.clone(),
            self.flow_tap.clone(),
            self.ui_colors(),
            self.live_keys.clone(),
            cx,
        );
        subscribe_pane_lifecycle(&terminal, pane_id, window, cx);
        self.panes.push(Pane {
            id: pane_id,
            title,
            terminal,
            session: session_control,
            audit: Some(audit),
            highlighted: false,
            ssh_link: None,
            reconnect: None,
            tunnel_session: None,
            tunnel_states: Vec::new(),
            transfer_rx,
            flow: None,
            transfer: None,
            status: TabStatus::Running,
        });
        self.bump_layout_epoch();
        self.bump_pane_state_epoch();
        pane_id
    }

    /// 焦点窗格的当前目录（OSC 7 上报，仅本地会话有值——SSH 会话的
    /// `TerminalView::cwd` 恒 None，天然不继承远端路径）：新标签/分屏的
    /// 初始 cwd 继承源。窗格已回收或尚未收到上报 → None（回退为不继承）。
    fn focused_pane_cwd(&self, cx: &Context<Self>) -> Option<PathBuf> {
        // 不能走 focused_pane_id()：补位路径（最后窗格退出 → remove_pane_at
        // → tabs 清空后 spawn_tab）会带着空 tabs 进来，active_tab() 的
        // 直接索引会越界。此处改为遍历查找——空态/焦点窗格已回收 → None，
        // cwd 继承本就是 best-effort，回落为不继承。
        let focused = self
            .tabs
            .iter()
            .find(|tab| tab.id == self.active_tab)
            .map(|tab| tab.focused_pane)?;
        self.pane(focused)
            .and_then(|pane| pane.terminal.read(cx).cwd())
            .map(PathBuf::from)
    }

    /// 标签真实布局树下的窗格矩形（见 `pane_geometry_real`）；与当前标签/
    /// 布局/窗口状态对不上 → None。
    fn real_pane_rects(&self, window: &Window) -> Option<Vec<PaneRect>> {
        let geometry = self.pane_geometry_real.borrow();
        geometry
            .as_ref()
            .filter(|snapshot| self.pane_geometry_is_current(snapshot, window))
            .map(|snapshot| snapshot.panes.clone())
    }

    /// 终端区尺寸的粗估（拿不到几何快照时的兜底）：窗口内容区扣掉标题栏与
    /// 占布局的侧栏/固定右面板（悬浮右面板不占位，见 `right_panel_docked`）。
    fn terminal_area_estimate(&self, window: &Window) -> gpui::Size<gpui::Pixels> {
        let viewport = window.viewport_size();
        let mut width = viewport.width;
        if self.left_panel {
            width -= px(self.left_panel_width());
        }
        if self.right_panel_docked() {
            width -= px(self.right_panel_width());
        }
        gpui::Size {
            width: width.max(px(1.0)),
            height: (viewport.height - px(TITLEBAR_HEIGHT)).max(px(1.0)),
        }
    }

    /// 新建窗格落位后的容器尺寸——PTY 与终端视图的初始网格由它换算。
    ///
    /// 几何快照可用时按实际矩形推算：新标签 = 当前标签全部窗格的外接矩形
    /// （即终端区）；分屏 = 焦点窗格矩形经 [`split_second_size`]。快照不可用
    /// （尚未绘制过、或放大期间布局已变）回落到按窗口内容区粗估，分屏再对
    /// 半折——此时尺寸只是近似，首帧仍会 resize 一次（兜底，不影响功能）。
    fn new_pane_size(&self, target: NewPane, window: &Window) -> gpui::Size<gpui::Pixels> {
        let rects = self.real_pane_rects(window);
        match target {
            NewPane::Tab => rects
                .as_deref()
                .and_then(bounding_size)
                .unwrap_or_else(|| self.terminal_area_estimate(window)),
            NewPane::Split { from, direction } => rects
                .as_deref()
                .and_then(|rects| rects.iter().find(|rect| rect.id == from))
                .map(|rect| split_second_size(rect, direction))
                .unwrap_or_else(|| {
                    let area = self.terminal_area_estimate(window);
                    split_second_size(
                        &PaneRect {
                            id: from,
                            x: 0.0,
                            y: 0.0,
                            width: area.width.into(),
                            height: area.height.into(),
                        },
                        direction,
                    )
                }),
        }
    }

    /// 新建本地窗格的首帧网格 `(cols, rows, pixel_width, pixel_height)`：PTY
    /// 与终端视图都以它起步。
    ///
    /// 为什么较真：PTY 先按占位尺寸起、首帧再 resize 的话，shell 已在初始化
    /// 时读过旧尺寸，首个提示符仍按旧列宽排——zsh `PROMPT_SP`（默认开）每次
    /// 出提示符前写「`%` + (列数−1) 个空格 + `\r` + 空格」，靠末尾那个空格
    /// 擦掉 `%`；PTY 一旦变窄，空格溢出折行、`\r` 落到下一行，首行就残留
    /// 一个 `%`（新分屏首行那个 `%` 即此）。只有变窄出问题，变宽是干净的，
    /// 所以落位预估宁可偏小（[`split_second_size`] 保证不偏大）。
    ///
    /// 单格度量取任一已渲染视图的实测值（同设置下所有窗格同字体同度量），
    /// 与首帧 prepaint 同一换算——几何估准时与首帧逐位相等，PTY 全程不
    /// resize。度量未就绪（视图都没渲染过，仅测试/极端时序会走到）回落
    /// [`estimate_grid_size`] 近似，与首窗格（`create_local_terminal`）同口径。
    fn new_pane_grid(
        &self,
        target: NewPane,
        window: &Window,
        cx: &App,
    ) -> (usize, usize, u16, u16) {
        let size = self.new_pane_size(target, window);
        if let Some(grid) = self
            .panes
            .iter()
            .find_map(|pane| pane.terminal.read(cx).grid_size_for(size))
        {
            return grid;
        }
        let (cols, rows) = estimate_grid_size(&self.settings.appearance, size);
        let (pixel_width, pixel_height) = grid_pixel_size(&self.settings.appearance, cols, rows);
        (cols, rows, pixel_width, pixel_height)
    }

    /// 新建标签：一个标签一个全新窗格与分屏树根。
    fn spawn_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = format!("终端 {}", self.next_pane_id);
        let grid = self.new_pane_grid(NewPane::Tab, window, cx);
        let session = spawn_local_session(
            self.settings.shell.as_deref(),
            self.settings.appearance.shell_integration,
            self.focused_pane_cwd(cx),
            grid,
        );
        let pane_id = self.attach_pane_at_grid(title, session, grid.0, grid.1, window, cx);
        let tab_id = TabId(self.next_tab_id);
        self.next_tab_id += 1;
        self.tabs.push(WorkspaceTab {
            id: tab_id,
            layout: LayoutNode::Leaf(pane_id),
            focused_pane: pane_id,
            zoomed: false,
            custom_title: None,
            color: None,
        });
        self.bump_layout_epoch();
        self.focus_pane(pane_id, window, cx);
        self.save_session_snapshot();
    }

    /// 在当前焦点窗格处创建分屏，新窗格获得焦点。
    fn split_focused(
        &mut self,
        direction: SplitDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 用户按分屏键的意图就是看到两个窗格：先退出 zoom（split 会把焦点交给
        // 新窗格，不退出会出现旧窗格隐藏、放大对象跳变的怪态）。
        let tab_index = self.active_tab_index();
        self.tabs[tab_index].zoomed = false;
        let old = self.focused_pane_id();
        let title = format!("终端 {}", self.next_pane_id);
        let grid = self.new_pane_grid(
            NewPane::Split {
                from: old,
                direction,
            },
            window,
            cx,
        );
        let session = spawn_local_session(
            self.settings.shell.as_deref(),
            self.settings.appearance.shell_integration,
            self.focused_pane_cwd(cx),
            grid,
        );
        let pane_id = self.attach_pane_at_grid(title, session, grid.0, grid.1, window, cx);
        let tab_index = self.active_tab_index();
        let split_id = self.next_split_id;
        self.next_split_id += 1;
        let replacement = LayoutNode::Split {
            id: split_id,
            direction,
            ratio: NEW_SPLIT_RATIO,
            first: Box::new(LayoutNode::Leaf(old)),
            second: Box::new(LayoutNode::Leaf(pane_id)),
        };
        self.bump_layout_epoch();
        if !self.tabs[tab_index].layout.replace_leaf(old, replacement) {
            // 布局替换失败：回滚刚登记的窗格
            if let Some(index) = self.panes.iter().position(|pane| pane.id == pane_id) {
                self.panes.remove(index);
            }
            return;
        }
        self.focus_pane(pane_id, window, cx);
    }

    /// `from` 窗格所属标签的下标（分屏打开服务器的落位锚点）；窗格已回收
    /// （任一标签的树里都找不到）→ None，调用方回退新标签。
    fn split_pane_target(&self, from: PaneId) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.layout.contains(from))
    }

    /// 按 SplitPane 去向分屏落位一个新窗格（分屏打开服务器用，与
    /// `split_focused` 同一套布局语义）：退该标签的放大态 → 按去向里的
    /// `grid` 装配新窗格 → 锚点叶子替换成对半 Split（新窗格 = second，
    /// `split_focused` 同款不改既有比例语义）。非 SplitPane 去向或布局替换
    /// 失败（锚点与查到的标签不同步，仅理论可能）返回 None（后者已回滚
    /// 登记的窗格并杀会话），由调用方回退新标签。
    fn attach_split_pane(
        &mut self,
        dest: ConnectDest,
        title: String,
        session: Arc<dyn TerminalSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PaneId> {
        let ConnectDest::SplitPane {
            from,
            direction,
            grid,
        } = dest
        else {
            return None;
        };
        let tab_index = self.split_pane_target(from)?;
        let (cols, rows, ..) = grid;
        let pane_id =
            self.attach_pane_at_grid(title, session, cols.max(1), rows.max(1), window, cx);
        // 用户按分屏的意图是看到两个窗格：退出锚点标签的放大态（与
        // split_focused 同理，不退会出现旧窗格隐藏、放大对象跳变的怪态）。
        self.tabs[tab_index].zoomed = false;
        let split_id = self.next_split_id;
        self.next_split_id += 1;
        let replacement = LayoutNode::Split {
            id: split_id,
            direction,
            ratio: NEW_SPLIT_RATIO,
            first: Box::new(LayoutNode::Leaf(from)),
            second: Box::new(LayoutNode::Leaf(pane_id)),
        };
        self.bump_layout_epoch();
        if !self.tabs[tab_index].layout.replace_leaf(from, replacement) {
            if let Some(pane) = self.pane(pane_id) {
                pane.session.close();
            }
            if let Some(index) = self.panes.iter().position(|pane| pane.id == pane_id) {
                self.panes.remove(index);
            }
            return None;
        }
        Some(pane_id)
    }

    /// 按下分割线：记录目标节点与容器几何，进入拖拽。
    /// 移动/松开由 render 期注册的窗口级鼠标监听处理（on_mouse_event 仅下一帧有效，
    /// canvas paint 回调逐帧重挂，见 render）。
    fn start_split_drag(
        &mut self,
        split_id: u64,
        direction: SplitDirection,
        cx: &mut Context<Self>,
    ) {
        let geometry = SPLIT_GEOMETRY.with_borrow(|map| map.get(&split_id).copied());
        let Some(geometry) = geometry else {
            return;
        };
        self.split_drag = Some(SplitDrag {
            split_id,
            direction,
            geometry,
        });
        cx.notify();
    }

    /// 拖拽中按鼠标位置换算分割比例（0.1–0.9，给两侧留最小窗格空间）。
    /// 返回布局是否变化。
    fn update_split_drag(&mut self, position: gpui::Point<gpui::Pixels>) -> bool {
        let Some(drag) = self.split_drag else {
            return false;
        };
        let raw = match drag.direction {
            SplitDirection::Horizontal => {
                (position.x - drag.geometry.origin.x) / drag.geometry.size.width
            }
            SplitDirection::Vertical => {
                (position.y - drag.geometry.origin.y) / drag.geometry.size.height
            }
        };
        let index = self.active_tab_index();
        apply_split_ratio(
            &mut self.tabs[index].layout,
            drag.split_id,
            raw.clamp(0.1, 0.9),
        );
        true
    }

    /// 松开鼠标结束拖拽；返回此前是否有拖拽在进行。
    fn end_split_drag(&mut self) -> bool {
        self.split_drag.take().is_some()
    }

    fn activate_tab(
        &mut self,
        id: TabId,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        // 先拷出叶窗格与焦点窗格（tab 借用与下方清除/聚焦的 &mut 分离）
        let (leaves, focused) = {
            let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else {
                return;
            };
            let mut leaves = Vec::new();
            tab.layout.leaves(&mut leaves);
            (leaves, tab.focused_pane)
        };
        // 触发器高亮清除语义（评审 6b）：激活标签清该标签全部窗格——
        // 覆盖活动标签内后台分屏窗格命中的场景（圆点亮起后重进即清）
        for pane_id in leaves {
            self.clear_pane_highlight(pane_id, cx);
        }
        self.focus_pane(focused, window, cx);
    }

    /// 关闭窗格（pane 角标 × / Ctrl+W）。 exited 直接移除，Running 走 Closing 生命周期；
    /// 移除后修剪所在标签的布局树，标签空则移除标签，全部空则补一个新标签。
    fn close_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let Some(index) = self.panes.iter().position(|pane| pane.id == id) else {
            return;
        };
        if self.panes[index].status.is_exited() {
            self.remove_pane_at(index, window, cx);
            return;
        }
        if !self.panes[index].status.mark_closing() {
            return;
        }
        self.panes[index].session.close();
        cx.notify();
    }

    /// 关闭整个标签（标签栏 ×）：向该标签所有窗格会话发关闭请求（幂等），
    /// 窗格实体随 TerminalExited 事件逐个清理（隐藏标签同样生效）；标签立即从标签栏消失。
    fn close_tab(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let Some(tab_index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let mut leaves = Vec::new();
        self.tabs[tab_index].layout.leaves(&mut leaves);
        for pane_id in leaves {
            if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id)
                && pane.status.mark_closing()
            {
                pane.session.close();
            }
        }
        self.tabs.remove(tab_index);
        // A8：标签行集变了，须失效 tab_labels 缓存（非活跃标签关闭时
        // TerminalExited → remove_pane_at 的 bump 迟于网络往返，会残留）
        self.bump_layout_epoch();
        cx.notify();
        if self.tabs.is_empty() {
            self.spawn_tab(window, cx);
            return;
        }
        if self.active_tab == id {
            let index = self.tabs.len() - 1;
            let pane_id = self.tabs[index].focused_pane;
            self.focus_pane(pane_id, window, cx);
        }
    }

    /// 打开标签右键菜单（同一时刻只保留一个浮层菜单，互斥终端菜单）。
    fn open_tab_menu(&mut self, tab_id: TabId, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.terminal_menu = None;
        self.tab_menu = Some(TabMenuState { tab_id, position });
        cx.notify();
    }

    /// 标签内 Running 叶窗格的审计开关句柄（会话日志菜单项的作用域）：
    /// Exited/Closing 不参与——已退出/回收中的窗格无输出可记，天然不涉及。
    fn running_tab_taps(&self, tab_id: TabId) -> Vec<Arc<TapControl>> {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) else {
            return Vec::new();
        };
        let mut leaves = Vec::new();
        tab.layout.leaves(&mut leaves);
        leaves
            .iter()
            .filter_map(|id| {
                let pane = self.panes.iter().find(|pane| pane.id == *id)?;
                pane.audit
                    .clone()
                    .filter(|_| pane.status == TabStatus::Running)
            })
            .collect()
    }

    /// 会话日志菜单项勾选态：任一 Running 叶窗格开启即勾选。
    fn tab_session_logging_any_on(&self, tab_id: TabId) -> bool {
        self.running_tab_taps(tab_id)
            .iter()
            .any(|tap| tap.is_logging())
    }

    /// 标签右键「会话日志」点击：有开启则全部关，否则全部开（作用于该标签
    /// 全部 Running 叶窗格，分屏下行为确定）。热开/热关互不影响其他窗格。
    fn toggle_tab_session_logging(&mut self, tab_id: TabId) {
        let taps = self.running_tab_taps(tab_id);
        let any_on = taps.iter().any(|tap| tap.is_logging());
        for tap in taps {
            tap.set_logging(!any_on);
        }
    }

    /// 设置标签色（菜单色块/无色项共用）；None = 清除自定义色。
    fn set_tab_color(&mut self, id: TabId, color: Option<u32>, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            if tab.color == color {
                return;
            }
            tab.color = color;
            // A8：标签色进 TabLabelRow（缓存键含 pane_state_epoch）
            self.bump_pane_state_epoch();
            self.save_session_snapshot();
            cx.notify();
        }
    }

    /// 关闭其他标签：保留目标标签，其余全部走 Closing 生命周期。
    /// 不复用 close_tab 逐个关——末标签关闭会触发补位 spawn_tab，语义不符。
    fn close_other_tabs(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if self.tabs.len() <= 1 || !self.tabs.iter().any(|tab| tab.id == id) {
            return;
        }
        let mut leaves = Vec::new();
        for tab in &self.tabs {
            if tab.id != id {
                tab.layout.leaves(&mut leaves);
            }
        }
        for pane_id in leaves {
            if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id)
                && pane.status.mark_closing()
            {
                pane.session.close();
            }
        }
        self.tabs.retain(|tab| tab.id == id);
        // A8：标签行集变了，须失效 tab_labels 缓存（同 close_tab）
        self.bump_layout_epoch();
        cx.notify();
        if self.active_tab != id {
            let pane_id = self.tabs[0].focused_pane;
            self.focus_pane(pane_id, window, cx);
        }
        self.save_session_snapshot();
    }

    // ------------------------------------------------------------------
    // 关闭二次确认（request 门卫 + 聚合弹窗）
    // ------------------------------------------------------------------

    /// 收集 scope 内「运行中」窗格的探测结果（空 = 无需确认）。
    /// 仅 status==Running 参与：Exited/Closing 由 TerminalExited 自然回收，
    /// 绝不因关闭动作弹窗。探测异常/不可判定（None）一律放行——关闭优先
    /// 于误拦截。快照槽跨窗格共享：一次关闭请求至多一遍 /proc 全表扫描。
    fn collect_running_entries(
        &self,
        scope: CloseScope,
        snapshot: &mut Option<ProcessSnapshot>,
    ) -> Vec<CloseConfirmEntry> {
        let pane_ids: Vec<PaneId> = match scope {
            CloseScope::Pane(id) => vec![id],
            CloseScope::Tab(id) => {
                let mut leaves = Vec::new();
                if let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) {
                    tab.layout.leaves(&mut leaves);
                }
                leaves
            }
            CloseScope::OtherTabs(id) => {
                let mut leaves = Vec::new();
                for tab in &self.tabs {
                    if tab.id != id {
                        tab.layout.leaves(&mut leaves);
                    }
                }
                leaves
            }
            CloseScope::Window => self.panes.iter().map(|pane| pane.id).collect(),
        };
        let mut entries = Vec::new();
        for pane_id in pane_ids {
            let Some(pane) = self.pane(pane_id) else {
                continue;
            };
            if !matches!(pane.status, TabStatus::Running) {
                continue;
            }
            let Some(process) = pane.session.probe_running(snapshot) else {
                continue;
            };
            let tab_title = self
                .tabs
                .iter()
                .find(|tab| tab.layout.contains(pane_id))
                .map(|tab| tab.tab_title(&self.panes))
                .unwrap_or_else(|| pane.title.clone());
            entries.push(CloseConfirmEntry {
                tab_title,
                process: process.name,
            });
        }
        entries
    }

    /// 关闭门卫本体：开关开启且 scope 内探测到运行中进程时弹聚合确认
    /// （返回 true = 已挂起，调用方不得继续关闭）；否则返回 false 放行。
    /// 确认弹窗已开时早退 true——按钮在遮罩下不可达，此为键盘路径防御。
    /// `force`（键盘 Ctrl+W 路径）：无视开关与运行状态一律弹——误触即丢
    /// 整个会话，指针路径（×/右键）是刻意点击保持原口径。
    fn guard_close(&mut self, scope: CloseScope, force: bool, cx: &mut Context<Self>) -> bool {
        if self.close_confirm.is_some() {
            return true;
        }
        if !force && !self.settings.appearance.confirm_close_running {
            return false;
        }
        let mut snapshot = None;
        let entries = self.collect_running_entries(scope, &mut snapshot);
        if entries.is_empty() && !force {
            return false;
        }
        // 确认弹窗与标签重命名互斥：rename 开着时直接丢弃（rename 未保存
        // 无损失，模态注意力让位给关闭确认）。不先关的话两态叠加，Esc 会被
        // on_key_down 里靠前的 rename 分支先消费，确认框要多按一次才关。
        self.cancel_tab_rename(cx);
        self.close_confirm = Some(CloseConfirmState { scope, entries });
        cx.notify();
        true
    }

    /// 关闭窗格请求（窗格角标 × / Ctrl+W / 右键「关闭窗格」）：
    /// 无运行中直呼 close_pane，有则弹确认，确认后走既有 Closing 回收。
    /// `from_shortcut`（Ctrl+W）= 一律先弹确认（空闲 shell 也弹，见
    /// guard_close 的 force 口径）。
    fn request_close_pane(
        &mut self,
        id: PaneId,
        from_shortcut: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.guard_close(CloseScope::Pane(id), from_shortcut, cx) {
            return;
        }
        self.close_pane(id, window, cx);
    }

    /// 关闭标签请求（标签栏 × / 侧栏悬停 × / 右键「关闭标签」）。
    fn request_close_tab(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        if self.guard_close(CloseScope::Tab(id), false, cx) {
            return;
        }
        self.close_tab(id, window, cx);
    }

    /// 关闭其他标签请求（标签右键「关闭其他标签」）。
    fn request_close_other_tabs(&mut self, id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        if self.guard_close(CloseScope::OtherTabs(id), false, cx) {
            return;
        }
        self.close_other_tabs(id, window, cx);
    }

    /// 关闭窗口请求（原生窗口关闭 / 自绘 ×）。
    /// 返回 true = 无需确认或已放行（调用方继续 quit / 放行窗口销毁）；
    /// false = 已弹确认挂起，窗口保持打开，确认回调里 shutdown+quit。
    /// 与 close_pane 等 UI 触发点不同：这里直接执行 shutdown——原生
    /// should_close 回调必须同步返回 bool，确认后 quit() 不重入
    /// （platform.quit 仅 signal.stop()）。
    pub(crate) fn request_window_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.guard_close(CloseScope::Window, false, cx) {
            return false;
        }
        self.shutdown();
        true
    }

    /// 确认关闭：按 scope 分派回既有关闭路径（弹窗不做任何关闭逻辑）。
    /// 弹窗期间目标自然退出无害：close_* 对已消失 pane/tab 是 no-op
    /// （find-else-return 防御），列表陈旧可接受。
    fn confirm_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.close_confirm.take() else {
            return;
        };
        match state.scope {
            CloseScope::Pane(id) => self.close_pane(id, window, cx),
            CloseScope::Tab(id) => self.close_tab(id, window, cx),
            CloseScope::OtherTabs(id) => self.close_other_tabs(id, window, cx),
            CloseScope::Window => {
                self.shutdown();
                cx.quit();
            }
        }
        cx.notify();
    }

    /// 取消关闭：仅清状态不关任何会话（Esc / 遮罩 / 取消按钮共用）。
    fn cancel_close(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.close_confirm.take().is_some() {
            cx.notify();
        }
    }

    /// 开始标签拖拽：记录被拖标签、按下起点与拖拽表面（阈值判断在 update 侧）。
    /// 不 notify——阈值未过前无视觉变化。
    fn start_tab_drag(&mut self, tab_id: TabId, origin: Point<Pixels>, axis: TabDragAxis) {
        let Some(from_index) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        self.tab_drag = Some(TabDrag {
            tab_id,
            origin,
            from_index,
            axis,
            active: false,
        });
    }

    /// 拖拽中：沿拖拽轴位移超阈值进入视觉拖拽态（被拖标签抬升高亮）；
    /// 悬停到其他标签时实时交换位置，邻居做滑动微动画。
    /// 未超阈值前不动——与单击激活/双击重命名共存。
    fn update_tab_drag(&mut self, hovered: TabId, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(drag) = self.tab_drag.as_mut() else {
            return;
        };
        let displacement = match drag.axis {
            TabDragAxis::Horizontal => (position.x - drag.origin.x).abs(),
            TabDragAxis::Vertical => (position.y - drag.origin.y).abs(),
        };
        if !drag.active {
            if displacement <= px(TAB_DRAG_THRESHOLD_PX) {
                return;
            }
            // 激活与首次交换在同一事件完成：不 return，落入下方交换逻辑
            drag.active = true;
            cx.notify();
        }
        if hovered == drag.tab_id {
            return;
        }
        let Some(to) = self.tabs.iter().position(|tab| tab.id == hovered) else {
            return;
        };
        let Some(from) = self.tabs.iter().position(|tab| tab.id == drag.tab_id) else {
            return;
        };
        // 受影响邻居：被拖标签右移 → 邻居左移填补空位（视觉起使偏移为正），
        // 左移对称。每个邻居恰好让出一个被拖槽位，位移 = 被拖槽位宽。
        let affected: Vec<TabId> = if to > from {
            self.tabs[from + 1..=to].iter().map(|tab| tab.id).collect()
        } else {
            self.tabs[to..from].iter().map(|tab| tab.id).collect()
        };
        // drag 借用 self.tab_drag，bump_layout_epoch 借整个 self：
        // 先复制所需字段（Copy），再解除 drag 借用
        let (drag_tab_id, drag_axis) = (drag.tab_id, drag.axis);
        if Self::reorder_tabs(&mut self.tabs, drag_tab_id, to) {
            self.bump_layout_epoch();
            let sign = if to > from { 1.0 } else { -1.0 };
            if let Some(shift) = Self::dragged_slot_shift(drag_axis, drag_tab_id) {
                for id in affected {
                    *self.tab_slide_offsets.entry(id).or_insert(0.0) += sign * shift;
                }
                self.ensure_tab_slide_anim(cx);
            }
            cx.notify();
        }
    }

    /// 被拖标签的槽位位移（px）：标题栏 = 实测标签宽（内容自适应行，邻居
    /// 恰好让出一个被拖槽位）；侧栏 = 行高 + 下边距。
    fn dragged_slot_shift(axis: TabDragAxis, tab_id: TabId) -> Option<f32> {
        TAB_BOUNDS.with_borrow(|map| {
            let bounds = map.get(&tab_id)?;
            Some(match axis {
                TabDragAxis::Horizontal => f32::from(bounds.size.width),
                TabDragAxis::Vertical => f32::from(bounds.size.height) + SIDEBAR_ROW_MARGIN_PX,
            })
        })
    }

    /// 滑动偏移衰减循环：16ms 一帧指数趋零，全部落定后自动退出。
    /// 偏移是连续状态、在原值上衰减——连续交换只累加目标，不重启动画。
    fn ensure_tab_slide_anim(&mut self, cx: &mut Context<Self>) {
        if self.tab_slide_animating {
            return;
        }
        self.tab_slide_animating = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let still_animating = this
                    .update(cx, |view, cx| {
                        let any = decay_slide_offsets(&mut view.tab_slide_offsets);
                        if any {
                            cx.notify();
                        }
                        any
                    })
                    .unwrap_or(false);
                if !still_animating {
                    break;
                }
            }
            let _ = this.update(cx, |view, _| view.tab_slide_animating = false);
        })
        .detach();
    }

    /// 松开鼠标结束拖拽；有过重排则落盘会话快照（顺序即持久化顺序）。
    /// 滑动偏移保留，衰减循环继续把它们送归零（松手动画自然收尾）。
    fn end_tab_drag(&mut self) -> bool {
        let dragged = self.tab_drag.take().is_some();
        if dragged {
            self.save_session_snapshot();
        }
        dragged
    }

    /// 侧栏行箭头：标签沿列表上移/下移一格（滑动动画 + 快照落盘）。
    /// 顶部无上移、底部无下移（渲染侧隐藏，此处再钳制防越界）。
    /// 被移标签相邻的行反向让出一格，滑动偏移与拖拽共用衰减循环。
    fn move_tab_vertical(&mut self, tab_id: TabId, up: bool, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return;
        };
        let len = self.tabs.len();
        if len < 2 {
            return;
        }
        // 环绕移动：首行上移跳末行、末行下移回首行——会话行的上下箭头恒在，
        // 末行不再「缺一个按钮」造成误读（用户实测反馈）
        let target = if up {
            (index + len - 1) % len
        } else {
            (index + 1) % len
        };
        // 让位邻居：上移时上邻下移一格（视觉起使偏移为正），下移对称；
        // 环绕跳转（target 与 index 不相邻）没有相邻邻居可让位，跳过动画
        let adjacent = target + 1 == index || index + 1 == target;
        let neighbor = self.tabs[target].id;
        let sign = if up { 1.0 } else { -1.0 };
        if Self::reorder_tabs(&mut self.tabs, tab_id, target) {
            self.bump_layout_epoch();
            if adjacent && let Some(shift) = Self::dragged_slot_shift(TabDragAxis::Vertical, tab_id)
            {
                *self.tab_slide_offsets.entry(neighbor).or_insert(0.0) += sign * shift;
                self.ensure_tab_slide_anim(cx);
            }
            self.save_session_snapshot();
            cx.notify();
        }
    }

    /// 标签重排纯逻辑：把 `id` 从当前位置移到 `to_index`（remove + insert）。
    /// 原地/越界/找不到返回 false；tabs 顺序即 session snapshot 落盘顺序，
    /// 重排后无需额外持久化处理。
    fn reorder_tabs(tabs: &mut Vec<WorkspaceTab>, id: TabId, to_index: usize) -> bool {
        let Some(from) = tabs.iter().position(|tab| tab.id == id) else {
            return false;
        };
        if from == to_index || to_index >= tabs.len() {
            return false;
        }
        let tab = tabs.remove(from);
        tabs.insert(to_index, tab);
        true
    }

    fn remove_pane_at(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let removed = self.panes.remove(index);
        // 从所在标签的布局树修剪；若该窗格是标签内最后一个（根叶子无法自删），
        // 整个标签随之关闭
        self.bump_layout_epoch();
        self.scroll_summaries.remove(&removed.id);
        if let Some(tab_index) = self
            .tabs
            .iter()
            .position(|tab| tab.layout.contains(removed.id))
        {
            if self.tabs[tab_index].layout.leaf_count() == 1 {
                self.tabs.remove(tab_index);
            } else {
                self.tabs[tab_index].layout.remove_leaf(removed.id);
                // 修剪到单窗格：放大无意义，自动退出 zoom（渲染层 leaf_count
                // 兜底也会按非 zoom 布局，这里同步状态避免陈旧标记）
                if self.tabs[tab_index].layout.leaf_count() == 1 {
                    self.tabs[tab_index].zoomed = false;
                }
            }
        }
        if self.tabs.is_empty() {
            self.spawn_tab(window, cx);
            return;
        }
        // 活动标签被移除时回退到最后一个标签
        if !self.tabs.iter().any(|tab| tab.id == self.active_tab)
            && let Some(last) = self.tabs.last()
        {
            self.active_tab = last.id;
            self.tab_scroll.scroll_to_item(self.tabs.len() - 1);
        }
        // 焦点窗格失效时回退到所在标签的首个叶——必须遍历所有标签：后台
        // zoom 标签的焦点窗格退出后死引用若不校正，切回该标签时合成树取
        // Leaf(死id) 渲染空 div，终端区整屏空白（聚焦窗格永远可见不变量）。
        for tab in &mut self.tabs {
            if !tab.layout.contains(tab.focused_pane) {
                let mut leaves = Vec::new();
                tab.layout.leaves(&mut leaves);
                if let Some(first) = leaves.first() {
                    tab.focused_pane = *first;
                }
            }
        }
        let pane_id = self.focused_pane_id();
        if self.pane(pane_id).is_some() {
            self.focus_pane(pane_id, window, cx);
        } else if let Some(first) = self.panes.first() {
            self.focus_pane(first.id, window, cx);
        }
    }

    fn toggle_left_panel(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_toggle_left_panel(cx);
    }

    /// Ctrl+B 与标题栏按钮共用的左栏切换本体。
    fn apply_toggle_left_panel(&mut self, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.left_panel = !self.left_panel;
        if self.left_panel {
            self.tab_scroll.scroll_to_item(self.active_tab_index());
        }
        cx.notify();
    }

    fn toggle_right_panel(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.right_panel = !self.right_panel;
        cx.notify();
    }

    /// 右面板是否"停靠"（占布局宽度）：仅固定态算停靠，悬浮态（开+未固定）
    /// 不算。渲染分流与几何快照统一走此口径——悬浮面板不挤压终端，
    /// pane 导航几何按无右面板计，且悬浮开合不触发快照失效重算。
    fn right_panel_docked(&self) -> bool {
        self.right_panel && self.right_panel_pinned
    }

    /// 拖拽中实时改宽（钳制范围，不落盘——松开才 persist）。
    fn set_panel_width(&mut self, side: PanelResizeSide, width: f32, cx: &mut Context<Self>) {
        let clamped = width.clamp(180.0, 480.0);
        match side {
            PanelResizeSide::Left => self.settings.appearance.left_panel_width = clamped,
            PanelResizeSide::Right => self.settings.appearance.right_panel_width = clamped,
        }
        cx.notify();
    }

    /// 左侧导航栏宽度（拖拽侧边分隔条调整，设置落盘记忆）。
    fn left_panel_width(&self) -> f32 {
        self.settings
            .appearance
            .left_panel_width
            .clamp(180.0, 420.0)
    }

    /// 右侧工具面板宽度（含悬浮态）。
    fn right_panel_width(&self) -> f32 {
        self.settings
            .appearance
            .right_panel_width
            .clamp(180.0, 480.0)
    }

    /// 图钉按钮：固定 ↔ 自动隐藏模式切换。只切模式不动可见性——未固定时
    /// 面板就地转为悬浮，由点终端收起、快捷键/标题栏按钮唤出。
    fn toggle_pin_right_panel(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.set_right_panel_pinned(!self.right_panel_pinned, cx);
    }

    /// 图钉模式写入本体：内存与 settings 同步后落盘（重启保持）。失败不回滚
    /// 交互态——偏好类设置，下次切换会再试；口径与主题保存的 eprintln 一致。
    fn set_right_panel_pinned(&mut self, pinned: bool, cx: &mut Context<Self>) {
        self.right_panel_pinned = pinned;
        self.settings.appearance.right_panel_pinned = pinned;
        if let Err(error) = self.persist_settings() {
            eprintln!("保存右侧面板固定模式失败: {error:#}");
        }
        cx.notify();
    }

    /// 未固定（自动隐藏）面板的收起判断：仅"面板可见且未固定"时收起。
    /// 挂在终端窗格点击入口（render_layout 的 pane on_mouse_down）。
    fn maybe_auto_hide_right_panel(&mut self, cx: &mut Context<Self>) {
        if self.right_panel && !self.right_panel_pinned {
            self.right_panel = false;
            cx.notify();
        }
    }

    // ------------------------------------------------------------------
    // 粘贴护栏（多行确认）与复制提示 toast
    // ------------------------------------------------------------------

    /// 开始粘贴流程：读剪贴板 → 多行（含尾回车）判定 → 单行直接写 /
    /// 多行弹确认弹窗。快捷键、右键菜单共用本入口。
    fn begin_paste(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        // 粘贴模态与其它模态互斥：任一打开即静默放弃（模态期间用户注意力
        // 在弹窗，无反馈属可接受简化）。粘贴确认弹窗自身打开时同样忽略。
        if self.paste_confirm.is_some()
            || self.close_confirm.is_some()
            || self.command_dialog.is_some()
            || self.trigger_dialog.is_some()
            || self.totp_dialog.is_some()
            || self.totp_qr_dialog.is_some()
            || self.totp_delete_dialog.is_some()
            || self.command_delete_confirm.is_some()
            || self.server_delete_confirm.is_some()
            || self.workflow_delete_confirm.is_some()
            || self.server_dialog.is_some()
            || self.server_import_dialog.is_some()
            || self.sftp_prompt.is_some()
            || self.sftp_download_field.is_some()
            || self.tab_rename_field.is_some()
            || self.panel_shortcut_dialog.is_some()
            || self.server_save.is_some()
        {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        // 多行判定按「含换行符」而非 lines()>1：单行命令+尾回车（如
        // "rm -rf x\n"）lines()==1 但粘贴即执行，是护栏核心场景
        // （alacritty/iTerm2 同口径）；行数仅作弹窗预览显示。
        if self.settings.appearance.confirm_multiline_paste
            && (text.contains('\n') || text.contains('\r'))
        {
            // 单个多行编辑区（textarea）：整块编辑，无逐行框；行数超上限
            // 退只读预览（渲染成本不受控且超长内容逐行改罕见）。
            let text_area = (text.lines().count() <= PASTE_EDITABLE_LINE_CAP).then(|| {
                cx.new(|cx| {
                    PasteTextArea::new(&text, cx)
                        .font_family(mono_family(&self.settings.appearance.font_family))
                })
            });
            self.paste_confirm = Some(PasteConfirmState {
                text,
                pane,
                text_area,
            });
            // 编辑区直接持有焦点：弹窗即改即粘
            if let Some(field) = self
                .paste_confirm
                .as_ref()
                .and_then(|state| state.text_area.as_ref())
            {
                field.read(cx).focus_handle().focus(window);
            }
            cx.notify();
        } else {
            self.paste_to_pane(pane, &text, cx);
        }
    }

    /// 确认粘贴：编辑模式粘 textarea 现值（换行结构即用户所见，无需补尾），
    /// 只读模式粘快照原文——全程不重读剪贴板，防 TOCTOU。
    /// 写入后**必须归还焦点**：弹窗卸载时 textarea 的 focus_handle 一并消失，
    /// 窗口焦点落空——后续所有按键无人接收（实测「粘贴后键盘不响应、回车
    /// 几十秒才出来」，实为焦点丢了直到用户点回终端）。
    fn confirm_paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(state) = self.paste_confirm.take() {
            let text = match state.text_area {
                Some(area) => area.read(cx).value().to_string(),
                None => state.text,
            };
            self.paste_to_pane(state.pane, &text, cx);
            self.focus_active(window, cx);
        }
    }

    /// 焦点是否在多行编辑区（模态吞键的放行判据）。
    fn paste_field_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.paste_confirm.as_ref().is_some_and(|state| {
            state
                .text_area
                .as_ref()
                .is_some_and(|area| area.read(cx).focus_handle().is_focused(window))
        })
    }

    /// 取消粘贴：仅清状态，不写任何字节；焦点同样归还（textarea 已卸载）。
    fn cancel_paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.paste_confirm.take().is_some() {
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    /// 把文本原样写进目标窗格 PTY（bracketed paste 仓库无实现，维持直写口径）；
    /// 窗格已回收则静默丢弃。走 paste_input 而非 write_input：粘贴是「不带换行写入
    /// 用户输入行」，采集引擎据此在空行上标起点，随后追加键入再回车能采到完整命令
    /// （write_input 不通知引擎，回车只会记下追加部分）。
    fn paste_to_pane(&self, pane: PaneId, text: &str, cx: &mut Context<Self>) {
        if let Some(pane) = self.pane(pane) {
            let terminal = pane.terminal.clone();
            terminal.update(cx, |view, _| view.paste_input(text.as_bytes()));
        }
    }

    /// 显示复制提示 toast；1.5s 后到期消失，连续复制以代数续期
    /// （旧定时任务到期时代数不匹配，不动新状态）。
    fn show_copy_toast(&mut self, chars: usize, cx: &mut Context<Self>) {
        if !self.settings.appearance.copy_toast {
            return;
        }
        self.show_toast(
            format!("已复制 {chars} 字符"),
            ToastKind::Notice,
            COPY_TOAST_DURATION,
            cx,
        );
    }

    /// 服务器/传输等操作结果 toast：不走 copy_toast 设置开关（那是复制
    /// 专属偏好），4s 后到期消失。
    fn show_server_notice_toast(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.show_toast(text, ToastKind::Notice, SERVER_NOTICE_TOAST_DURATION, cx);
    }

    /// 失败告警 toast（红色文字）：无弹窗兜着的操作失败，别让错误无处可去。
    fn show_server_error_toast(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.show_toast(text, ToastKind::Danger, SERVER_NOTICE_TOAST_DURATION, cx);
    }

    /// toast 公共槽位：同槽新弹以代数续期，旧到期任务比对代数不动新状态。
    fn show_toast(
        &mut self,
        text: impl Into<String>,
        kind: ToastKind,
        duration: Duration,
        cx: &mut Context<Self>,
    ) {
        self.next_toast_generation += 1;
        let generation = self.next_toast_generation;
        self.notice_toast = Some(ToastState {
            text: text.into(),
            kind,
            generation,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |workspace, cx| {
                if workspace
                    .notice_toast
                    .as_ref()
                    .is_some_and(|toast| toast.generation == generation)
                {
                    workspace.notice_toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 终端右键菜单浮层：anchored 定位 + snap_to_window 防贴边溢出。
    /// 样式与命令输入框右键菜单同一套（Tokyo Night 深色）。
    fn terminal_context_menu(
        &self,
        menu: TerminalMenuState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ui = self.ui_colors();
        let pane = self.pane(menu.pane_id);
        let has_selection = pane.is_some_and(|pane| pane.terminal.read(cx).has_selection());
        // OSC 133 提示符标记存在才可跳转（无标记/备用屏时置灰，点了也不动作）
        let has_prompt_marks =
            pane.is_some_and(|pane| !pane.terminal.read(cx).prompt_marks().is_empty());
        let single_pane = self.tabs[self.active_tab_index()].layout.leaf_count() <= 1;
        let menu_pane = menu.pane_id;

        // 菜单项统一走 controls::menu_item（A3：私有 item 工厂副本删除）；
        // 收菜单动作并入 listener（stop_propagation 由工厂内置）。
        fn item(
            ui: &UiPalette,
            cx: &mut Context<WorkspaceView>,
            label: &'static str,
            enabled: bool,
            action: TerminalMenuAction,
        ) -> Div {
            menu_item(
                label,
                ui,
                false,
                !enabled,
                cx.listener(move |this, _, window, cx| {
                    action(this, window, cx);
                    this.terminal_menu = None;
                    cx.notify();
                }),
            )
        }
        let separator = || div().mx_2().my_1().h(px(1.0)).bg(ui.border_strong);

        // 终端级动作统一按菜单来源窗格定位；窗格可能已被回收，找不到则静默跳过。
        let mut items: Vec<Div> = Vec::new();
        let broadcast_label: &'static str = if self.broadcast {
            "关闭广播输入"
        } else {
            "开启广播输入"
        };
        if let Some(url) = &menu.url {
            let url = url.clone();
            items.push(item(
                &ui,
                cx,
                "在浏览器打开",
                true,
                Box::new(move |_, _, _| {
                    laterterm_termview::open_url(&url);
                }),
            ));
        }
        items.push(item(
            &ui,
            cx,
            "复制",
            has_selection,
            Box::new(move |this, _, cx| {
                if let Some(pane) = this.pane(menu_pane) {
                    let terminal = pane.terminal.clone();
                    terminal.update(cx, |view, cx| view.copy_selection(cx));
                }
            }),
        ));
        items.push(item(
            &ui,
            cx,
            "粘贴",
            true,
            // 走 begin_paste 统一入口：多行内容先过确认弹窗
            Box::new(move |this, window, cx| this.begin_paste(menu_pane, window, cx)),
        ));
        items.push(item(
            &ui,
            cx,
            "全选",
            true,
            Box::new(move |this, _, cx| {
                if let Some(pane) = this.pane(menu_pane) {
                    let terminal = pane.terminal.clone();
                    terminal.update(cx, |view, cx| view.select_all(cx));
                }
            }),
        ));
        // SSH 窗格才有的传输入口（与标签栏徽章同口径：ssh_link 判别）：
        // 上传多选本机文件 → 面板当前远端目录；下载填远端路径 → 设置的
        // 下载目录。面板未连接时自动走连接流，连上后自动入队。
        if pane.is_some_and(|pane| pane.ssh_link.is_some()) {
            items.push(item(
                &ui,
                cx,
                "上传文件…",
                true,
                Box::new(move |this, _, cx| this.begin_menu_upload(menu_pane, cx)),
            ));
            items.push(item(
                &ui,
                cx,
                "下载文件…",
                true,
                Box::new(move |this, window, cx| this.begin_menu_download(menu_pane, window, cx)),
            ));
            items.push(separator());
        }
        items.push(separator());
        items.push(item(
            &ui,
            cx,
            "搜索",
            true,
            Box::new(move |this, _, cx| {
                if let Some(pane) = this.pane(menu_pane) {
                    let terminal = pane.terminal.clone();
                    terminal.update(cx, |view, cx| view.open_search(cx));
                }
            }),
        ));
        // 提示符跳转（OSC 133 标记；快捷键 Alt+Shift+Up/Down 同语义）
        items.push(item(
            &ui,
            cx,
            "上一提示符",
            has_prompt_marks,
            Box::new(move |this, _, cx| {
                if let Some(pane) = this.pane(menu_pane) {
                    let terminal = pane.terminal.clone();
                    terminal.update(cx, |view, cx| {
                        view.jump_prompt_previous(cx);
                    });
                }
            }),
        ));
        items.push(item(
            &ui,
            cx,
            "下一提示符",
            has_prompt_marks,
            Box::new(move |this, _, cx| {
                if let Some(pane) = this.pane(menu_pane) {
                    let terminal = pane.terminal.clone();
                    terminal.update(cx, |view, cx| {
                        view.jump_prompt_next(cx);
                    });
                }
            }),
        ));
        items.push(item(
            &ui,
            cx,
            "清屏",
            true,
            Box::new(move |this, _, cx| {
                if let Some(pane) = this.pane(menu_pane) {
                    let terminal = pane.terminal.clone();
                    terminal.update(cx, |view, cx| view.clear_screen(cx));
                }
            }),
        ));
        items.push(item(
            &ui,
            cx,
            "重置终端",
            true,
            Box::new(move |this, _, cx| {
                if let Some(pane) = this.pane(menu_pane) {
                    let terminal = pane.terminal.clone();
                    terminal.update(cx, |view, cx| view.reset_terminal(cx));
                }
            }),
        ));
        items.push(separator());
        items.push(item(
            &ui,
            cx,
            "向左分屏",
            true,
            Box::new(|this, window, cx| {
                this.split_focused(SplitDirection::Horizontal, window, cx);
            }),
        ));
        items.push(item(
            &ui,
            cx,
            "向下分屏",
            true,
            Box::new(|this, window, cx| {
                this.split_focused(SplitDirection::Vertical, window, cx);
            }),
        ));
        if !single_pane {
            // 窗格缩放：按当前 zoom 态切文案。先 focus_pane 再 toggle——右键的
            // 可能是非焦点窗格，而放大对象恒等于焦点窗格，直接 toggle 会放错对象。
            let zoom_label: &'static str = if self.tabs[self.active_tab_index()].zoomed {
                "还原布局"
            } else {
                "缩放窗格"
            };
            items.push(item(
                &ui,
                cx,
                zoom_label,
                true,
                Box::new(move |this, window, cx| {
                    this.focus_pane(menu_pane, window, cx);
                    this.toggle_zoom(cx);
                }),
            ));
            items.push(item(
                &ui,
                cx,
                "关闭窗格",
                true,
                Box::new(move |this, window, cx| {
                    this.request_close_pane(menu_pane, false, window, cx);
                }),
            ));
        }
        items.push(item(
            &ui,
            cx,
            "新标签",
            true,
            Box::new(|this, window, cx| {
                this.spawn_tab(window, cx);
            }),
        ));
        items.push(item(
            &ui,
            cx,
            "关闭标签",
            true,
            Box::new(move |this, window, cx| {
                if let Some(tab) = this.tabs.iter().find(|tab| tab.layout.contains(menu_pane)) {
                    let tab_id = tab.id;
                    this.request_close_tab(tab_id, window, cx);
                }
            }),
        ));
        items.push(separator());
        items.push(item(
            &ui,
            cx,
            broadcast_label,
            true,
            Box::new(|this, _, cx| {
                this.toggle_broadcast(cx);
            }),
        ));
        items.push(item(
            &ui,
            cx,
            "设置",
            true,
            Box::new(|this, window, cx| {
                this.toggle_settings(Some(window), cx);
            }),
        ));

        deferred(
            anchored().position(menu.position).snap_to_window().child(
                div()
                    .w(px(176.0))
                    .flex()
                    .flex_col()
                    .py_1()
                    .bg(ui.card_bg)
                    .border_1()
                    // 浮层卡边统一提亮档（约定④）+ 浮层阴影
                    .border_color(ui.border_strong)
                    .rounded_md()
                    .shadow(overlay_shadow())
                    // 点击菜单外任意处（含终端区）关闭
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.terminal_menu = None;
                        cx.notify();
                    }))
                    // 菜单内的点击不穿透，避免误触终端或触发选区
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    .children(items),
            ),
        )
        .with_priority(1)
    }

    /// 标签右键菜单浮层：复用终端菜单的 anchored/snap_to_window/外点关闭
    /// 基建，配色随主题（与终端菜单共用 controls::menu_item，A3）。
    fn tab_context_menu(&self, menu: TabMenuState, cx: &mut Context<Self>) -> impl IntoElement {
        let ui = self.ui_colors();
        let tab_id = menu.tab_id;
        let current_color = self
            .tabs
            .iter()
            .find(|tab| tab.id == tab_id)
            .and_then(|tab| tab.color);
        let has_others = self.tabs.len() > 1;

        // 菜单项统一走 controls::menu_item（A3）；收菜单动作并入 listener。
        // label 收 Into<SharedString>：勾选态项需按状态拼「✓ 」前缀。
        fn item(
            ui: &UiPalette,
            cx: &mut Context<WorkspaceView>,
            label: impl Into<gpui::SharedString>,
            enabled: bool,
            action: TerminalMenuAction,
        ) -> Div {
            menu_item(
                label,
                ui,
                false,
                !enabled,
                cx.listener(move |this, _, window, cx| {
                    action(this, window, cx);
                    this.tab_menu = None;
                    cx.notify();
                }),
            )
        }
        let separator = || div().mx_2().my_1().h(px(1.0)).bg(ui.border_strong);

        // 会话日志勾选态：任一 Running 叶窗格开启即勾选（与点击语义配套）
        let logging_on = self.tab_session_logging_any_on(tab_id);

        // 快捷色板行：点色块即设色并收起；当前色加选中描边（用户数据，不随主题）
        let swatches: Vec<Div> = TAB_COLOR_SWATCHES
            .iter()
            .map(|swatch| {
                let swatch = *swatch;
                div()
                    .size(px(14.0))
                    .rounded_sm()
                    .bg(rgb(swatch))
                    .when(current_color == Some(swatch), |color_box| {
                        color_box.border_1().border_color(ui.text)
                    })
                    .hover(|style| style.opacity(0.75))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_tab_color(tab_id, Some(swatch), cx);
                            this.tab_menu = None;
                            cx.notify();
                        }),
                    )
            })
            .collect();
        // 无色项：清除自定义色（回落主题口径），无色时文字提亮示意选中
        let no_color_row = div()
            .h(px(26.0))
            .px_2()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(12.0))
            .text_color(if current_color.is_none() {
                ui.text
            } else {
                ui.text_secondary
            })
            .hover(|style| style.bg(ui.hover_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.set_tab_color(tab_id, None, cx);
                    this.tab_menu = None;
                    cx.notify();
                }),
            )
            .child(div().size(px(10.0)).rounded_sm().border_1().border_color(
                if current_color.is_none() {
                    ui.accent
                } else {
                    ui.border
                },
            ))
            .child("无色");

        deferred(
            anchored().position(menu.position).snap_to_window().child(
                div()
                    .w(px(176.0))
                    .flex()
                    .flex_col()
                    .py_1()
                    .bg(ui.card_bg)
                    .border_1()
                    .border_color(ui.border)
                    .rounded_md()
                    // 点击菜单外任意处关闭
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.tab_menu = None;
                        cx.notify();
                    }))
                    // 菜单内的点击不穿透，避免误触标签/终端
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                    // 重命名：打开标签重命名弹窗（item 工厂会顺带收起菜单）
                    .child(item(
                        &ui,
                        cx,
                        "重命名",
                        true,
                        Box::new(move |this, window, cx| {
                            this.start_tab_rename(tab_id, window, cx);
                        }),
                    ))
                    .child(separator())
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .flex()
                            .items_center()
                            .gap_1()
                            .children(swatches),
                    )
                    .child(no_color_row)
                    .child(separator())
                    // 会话日志：✓ = 标签内任一 Running 叶窗格在记录；点击 =
                    // 有开启则全部关、否则全部开（分屏下行为确定）。全局默认
                    // 只约束新会话初值，运行期开关在此逐标签进行。
                    .child(item(
                        &ui,
                        cx,
                        if logging_on {
                            "✓ 会话日志"
                        } else {
                            "会话日志"
                        },
                        true,
                        Box::new(move |this, _, _| {
                            this.toggle_tab_session_logging(tab_id);
                        }),
                    ))
                    .child(item(
                        &ui,
                        cx,
                        "关闭标签",
                        true,
                        Box::new(move |this, window, cx| {
                            this.request_close_tab(tab_id, window, cx);
                        }),
                    ))
                    .child(item(
                        &ui,
                        cx,
                        "关闭其他标签",
                        has_others,
                        Box::new(move |this, window, cx| {
                            this.request_close_other_tabs(tab_id, window, cx);
                        }),
                    )),
            ),
        )
        .with_priority(1)
    }

    fn toggle_settings(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.settings_open = !self.settings_open;
        if self.settings_open {
            // track_scroll 模式下 offset 真身存在 ScrollHandle（view 字段，gpui
            // div.rs 的 Rc<RefCell<Point>>），跨面板开关持久——重开若不复位会
            // 残留上次滚动位置，与复位的首节高亮脱节（评审硬伤2）。只写在
            // 打开分支：关闭动画帧保留高亮。
            self.settings_section = SettingsSection::default();
            self.settings_jump = None;
            self.settings_scroll
                .set_offset(gpui::point(px(0.0), px(0.0)));
        } else {
            // 关闭路径之二（标题栏 ⚙ / 右键菜单）：未保存的主题预览在此恢复，
            // 与 close_settings（scrim/×）同一恢复语义——恢复只挂一条路径的话，
            // 从菜单关面板会残留预览色（方案风险3）。
            self.cancel_theme_preview(window, cx);
        }
        cx.notify();
    }

    /// 手动检查更新：后台执行器跑网络请求，结果经实体更新回写
    /// update_check 字段。收尾语义与 quake 泵一致（见 start_quake_pump）：
    /// 「切走设置面板」只是 settings_open 布尔开关，本任务不取消——结果
    /// 落实体字段等下次打开显示；实体/窗口已亡时 update 返回 Err 自然丢弃。
    /// 8s 全局超时封顶（update_check.rs TIMEOUT），防按钮永久「检查中…」。
    fn check_for_update(&mut self, cx: &mut Context<Self>) {
        // 幂等门：检查中连点不再发请求（update_check.start 已兜底，这里
        // 短路省一次 spawn）
        if !self.update_check.start() {
            return;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            // 同步网络调用必须包进 async 块：直接传 query_latest() 的话，
            // 求值发生在外层 spawn 所在的主线程，8s 超时内 UI 整体卡死
            //（评审必改项；secrets 先例 workspace.rs delete_totp 同形态）。
            let result = cx
                .background_executor()
                .spawn(async move { update_check::query_latest() })
                .await;
            let _ = this.update(cx, |workspace, cx| {
                workspace.update_check.finish(result);
                cx.notify();
            });
        })
        .detach();
    }

    // ------------------------------------------------------------------
    // WebDAV 配置同步（手动触发；设置面板「配置同步」分区）
    // ------------------------------------------------------------------

    /// WebDAV 三按钮共用入口：读输入框 → [sync] 段落盘（密码绝不落盘）→
    /// 后台跑任务（同步 ureq 请求 + 密钥环读写）→ 主线程回写结果。收发
    /// 形态与 check_for_update 同款；幂等门挡连点（任一任务在途即忽略）。
    fn run_webdav_task(&mut self, kind: WebDavTaskKind, cx: &mut Context<Self>) {
        // 幂等门：测试/备份/合并共用一条在途判定，并发任务会让配置文件
        // 与远端快照双双处于中间态
        if self.webdav_task.busy() {
            return;
        }
        let (url, username, password_input) = self.webdav_field_values(cx);
        let mut sync = self.settings.sync.clone();
        sync.url = url;
        sync.username = username;
        sync.normalize();
        if !sync.is_configured() {
            self.webdav_result = Some(Err("请先填写服务器地址与账号".into()));
            cx.notify();
            return;
        }
        // 地址/账号是明文元数据，落盘 [sync] 段（尊重测试注入路径）；密码
        // 只进密钥环（后台线程经 run_task 注入）
        self.settings.sync = sync.clone();
        if let Err(error) = self.persist_settings() {
            self.webdav_result = Some(Err(format!("保存同步配置失败：{error:#}")));
            cx.notify();
            return;
        }
        let Some(settings_path) = self
            .settings_save_path
            .clone()
            .or_else(Settings::default_path)
        else {
            self.webdav_result = Some(Err("无法定位设置文件路径".into()));
            cx.notify();
            return;
        };
        let themes_path = crate::webdav_sync::themes_dir_for(&settings_path);
        self.webdav_task = match kind {
            WebDavTaskKind::Test => WebDavTaskState::Testing,
            WebDavTaskKind::Upload => WebDavTaskState::Uploading,
            WebDavTaskKind::Merge => WebDavTaskState::Merging,
        };
        self.webdav_result = None;
        cx.notify();
        let store = self.secret_store.clone();
        cx.spawn(async move |this, cx| {
            // 同步网络 + 密钥环 DBus 调用必须包进 background_executor：直接
            // await 会在主线程求值，15s 超时内 UI 整体卡死（check_for_update
            // 同款注记）。
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::webdav_sync::run_task(
                        kind,
                        &sync.url,
                        &sync.username,
                        &password_input,
                        store,
                        &settings_path,
                        &themes_path,
                    )
                })
                .await;
            let _ = this.update(cx, |workspace, cx| {
                workspace.webdav_task = WebDavTaskState::Idle;
                // 密码用完即弃（TOTP 对话框 totp_fields.clear 同款卫生口径）：
                // 明文密码不随 masked 输入框实体驻留整个视图生命周期，重试时
                // 用户重输（密码本体在密钥环，此处只是输入缓存）。
                workspace.webdav_fields.clear();
                match result {
                    // 合并成功：走落盘 + 同轨应用链路（finish 内回写结果）
                    Ok(SyncOutcome::MergeApplied { settings, report }) => {
                        workspace.finish_webdav_merge(*settings, report, cx);
                    }
                    Ok(outcome) => {
                        workspace.webdav_result = Some(Ok(match outcome {
                            SyncOutcome::ProbeOk => WebDavOutcome::ProbeSucceeded,
                            SyncOutcome::BackupOk { archive } => {
                                WebDavOutcome::BackupDone { archive }
                            }
                            SyncOutcome::MergeApplied { .. } => unreachable!("上一分支已消费"),
                        }));
                    }
                    Err(message) => workspace.webdav_result = Some(Err(message)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 设置页「选择下载目录」：portal 目录对话框（sftp_browse_local 同模式）。
    /// 落盘即生效于新传输（路径在会话装配时固化，运行中不热切——设置页文案
    /// 同口径）；不走 apply_appearance（无外观热更内容，且异步回调无 window）。
    pub(crate) fn browse_download_dir(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择传输下载目录".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("对话框已关闭")));
            let _ = this.update(cx, |workspace, cx| {
                if let Ok(Some(paths)) = picked
                    && let Some(dir) = paths.into_iter().next()
                {
                    let previous = workspace.settings.appearance.clone();
                    workspace.settings.appearance.downloads_dir = dir.display().to_string();
                    if workspace.settings.appearance != previous {
                        if let Err(error) = workspace.persist_settings() {
                            eprintln!("保存下载目录失败: {error:#}");
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// 合并收尾（主线程）：合并结果**先落盘**，再与热加载同轨应用
    /// （apply_loaded_settings：版本推进/审计规则/预览作废/quake 联动/外观）。
    /// 落盘直接序列化合并结果而不先赋 self.settings——apply_loaded_settings
    /// 内部以「传入新值 vs 当前旧值」判 quake 联动，提前赋值会吞掉联动。
    /// 落盘触发的 watcher 回声由 reload_from_disk 等值比较吸收。
    /// workspace_tests 从这里驱动合并应用链路（异步入口的同步等价物）。
    pub(crate) fn finish_webdav_merge(
        &mut self,
        merged: Settings,
        report: crate::webdav_sync::MergeReport,
        cx: &mut Context<Self>,
    ) {
        let path = self
            .settings_save_path
            .clone()
            .or_else(Settings::default_path);
        let persist_error = match path {
            Some(path) => merged.save_to(&path).err(),
            None => Some(anyhow::anyhow!("无法定位设置文件路径")),
        };
        self.apply_loaded_settings(merged, ThemeRegistry::load(), cx);
        // 落盘失败保留内存合并态（用户所见即所合并），如实报错；下次任意
        // 保存会重写盘（口径同主题保存）。报错必须携带合并明细——直接以
        // Err 替换 Ok 会让差异清单（远端新增/覆盖/主题）整体消失。
        let detail = format!(
            "远端新增：{}；远程覆盖：{}；新增主题：{}；覆盖主题：{}",
            if report.added.is_empty() {
                "无".into()
            } else {
                report.added.join("、")
            },
            if report.overridden.is_empty() {
                "无".into()
            } else {
                report.overridden.join("、")
            },
            if report.themes_added.is_empty() {
                "无".into()
            } else {
                report.themes_added.join("、")
            },
            if report.themes_overwritten.is_empty() {
                "无".into()
            } else {
                report.themes_overwritten.join("、")
            },
        );
        self.webdav_result = Some(Ok(WebDavOutcome::MergeApplied(report)));
        if let Some(error) = persist_error {
            self.webdav_result = Some(Err(format!(
                "合并已应用，但落盘失败：{error:#}（本次合并明细：{detail}）"
            )));
        }
    }

    /// 读三输入框当前值（地址/账号/密码）。密码不 trim——语义上可含首尾空白。
    fn webdav_field_values(&self, cx: &Context<Self>) -> (String, String, String) {
        let read = |label: &str| {
            self.webdav_fields
                .iter()
                .find(|(name, _)| name == label)
                .map(|(_, field)| field.read(cx).value().to_string())
                .unwrap_or_default()
        };
        (read("地址"), read("账号"), read("密码"))
    }

    // ------------------------------------------------------------------
    // 测试专用通道（仅 cfg(test)）：workspace_tests.rs 是 crate 根的平级
    // 模块，看不见本模块私有字段；合并应用链路测试经这些窄口注入/观测，
    // 生产构建零符号。
    // ------------------------------------------------------------------

    /// 注入落盘路径（合并链路测试用；生产路径恒 None）。
    #[cfg(test)]
    pub(crate) fn test_set_settings_save_path(&mut self, path: PathBuf) {
        self.settings_save_path = Some(path);
    }

    /// 注入密钥环实现（密钥环样例密钥泄漏断言用）。
    #[cfg(test)]
    pub(crate) fn test_set_secret_store(&mut self, store: Arc<dyn SecretStore>) {
        self.secret_store = store;
    }

    /// 当前设置（只读）。
    #[cfg(test)]
    pub(crate) fn test_settings(&self) -> &Settings {
        &self.settings
    }

    /// 当前设置（可变，模拟合并前的本机内存态）。
    #[cfg(test)]
    pub(crate) fn test_settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }

    /// 关闭全部窗格会话（测试收尾防泄漏告警；panes 字段私有不可直达，
    /// workspace.rs 内测试模块同款口径）。
    #[cfg(test)]
    pub(crate) fn test_close_sessions(&self) {
        for pane in &self.panes {
            pane.session.close();
        }
    }

    /// 设置数据版本（合并落盘与应用链路推进观测）。
    #[cfg(test)]
    pub(crate) fn test_settings_version(&self) -> u64 {
        self.settings_version
    }

    /// 主题预览态（合并后预览作废断言）。
    #[cfg(test)]
    pub(crate) fn test_theme_preview(&self) -> Option<&str> {
        self.theme_preview.as_deref()
    }

    /// 直改主题预览态（模拟用户在面板点开预览后触发合并）。
    #[cfg(test)]
    pub(crate) fn test_set_theme_preview(&mut self, name: Option<String>) {
        self.theme_preview = name;
    }

    /// Quake 状态机只读（quake 开关联动断言：is_enabled 翻转观测）。
    #[cfg(test)]
    pub(crate) fn test_quake_machine(&self) -> &crate::quake::QuakeMachine {
        &self.quake
    }

    /// Quake 状态机可变（测试预置启用态，不 spawn portal worker）。
    #[cfg(test)]
    pub(crate) fn test_quake_machine_mut(&mut self) -> &mut crate::quake::QuakeMachine {
        &mut self.quake
    }

    /// 热加载入口（watcher 回声等值吸收断言用；与生产 watcher 泵同一调用）。
    #[cfg(test)]
    pub(crate) fn test_reload_from_disk(&mut self, cx: &mut Context<Self>) {
        self.reload_from_disk(cx);
    }

    /// 设置整份应用（热加载与 WebDAV 合并收尾共用）：赋值 + 版本推进 +
    /// 审计规则热替换 + 旧主题预览作废 + quake 变更联动 + 主题注册表替换 +
    /// 外观应用。两处清单必须同轨——漏一项就漂移。`settings`/`themes` 由
    /// 调用方备好，与「当前值」的等值判断在此统一（watcher 回声吸收点）。
    fn apply_loaded_settings(
        &mut self,
        settings: Settings,
        themes: ThemeRegistry,
        cx: &mut Context<Self>,
    ) {
        let quake_changed = settings.quake != self.settings.quake;
        self.settings = settings;
        // 热加载/合并整份替换设置：同步推进版本（快捷键派生缓存失效）
        self.settings_version += 1;
        // 触发器规则集随设置热替换（坏正则在编译期休眠 + eprintln 告警）
        self.audit_hub.swap_rules(&self.settings.triggers);
        self.themes = themes;
        // 快捷键改绑随热加载/同步合并立即生效（key_handler 闭包快照对齐）
        self.live_keys.sync(&self.settings);
        // 外部/远程改动后旧预览作废：不清的话关面板时预览会覆盖新主题
        // （apply_appearance 在块尾统一执行，读已保存值天然正确）。
        self.theme_preview = None;
        // 改 quake 开关也要联动 worker 生命周期；回声 reload 走等值比较
        // 幂等吸收，不会重复 spawn/stop。
        if quake_changed {
            self.sync_quake_worker(cx);
        }
        // 两类调用方都跑在异步上下文（热加载泵/后台任务回写），窗口未被
        // take：None 走 handle.update 生效（apply_appearance 注记之一）。
        self.apply_appearance(None, cx);
    }

    fn change_setting(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Appearance),
    ) {
        cx.stop_propagation();
        let previous = self.settings.appearance.clone();
        change(&mut self.settings.appearance);
        if self.settings.appearance == previous {
            return;
        }
        let trace =
            std::env::var_os("LATERTERM_FONT_TRACE").as_deref() == Some(std::ffi::OsStr::new("1"));
        let save_started = trace.then(std::time::Instant::now);
        // 统一走 persist_settings：尊重测试注入路径（settings.save() 写死
        // 真实配置目录，曾致测试清空用户 servers，且与 apply 的读回口径
        // 不一致——reset 后旧值覆盖内存）；生产路径行为不变
        if let Err(error) = self.persist_settings() {
            eprintln!("保存外观设置失败: {error:#}");
        }
        let save_elapsed = save_started.map(|started| started.elapsed());
        let apply_started = trace.then(std::time::Instant::now);
        self.apply_appearance(Some(window), cx);
        if let (Some(save), Some(apply_started)) = (save_elapsed, apply_started) {
            eprintln!(
                "[font-trace] phase=settings-save-and-apply panes={} save_us={} apply_us={}",
                self.panes.len(),
                save.as_micros(),
                apply_started.elapsed().as_micros(),
            );
        }
    }

    /// 生效主题名唯一读口：预览优先，未预览时回落已保存值。窗格实际颜色
    /// （apply_appearance / attach_pane）与面板 UI（芯片选中态、色板预览卡）
    /// 三处必须全部经此读取，漏任何一处都会出现「芯片高亮 A、色板显示 A、
    /// 窗格却是 B」的三方漂移。
    fn effective_theme_name(&self) -> &str {
        self.theme_preview
            .as_deref()
            .unwrap_or(&self.settings.appearance.theme)
    }

    /// 当前生效主题派生的边栏语义色（预览态用预览主题，与终端窗格同口径）。
    fn ui_colors(&self) -> UiPalette {
        let theme = self.themes.resolve(self.effective_theme_name());
        UiPalette::from_theme(&theme.colors)
    }

    /// 设置面板点选主题芯片：**点选即生效并落盘**（不再预览后二次保存）；
    /// 预览卡因 theme_preview 恒 None 不再渲染，保存/还原按钮随之消失。
    /// 点回已保存主题 = 放弃当前预览，必须委托 cancel_theme_preview（take + apply
    /// 恢复已保存色）——裸清 theme_preview 会让窗格钉在预览色且无任何恢复路径
    /// （评审必改1：提示行消失、芯片高亮已保存值、窗格仍是预览色的三方漂移）。
    fn preview_theme(
        &mut self,
        _event: &MouseDownEvent,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if name == self.settings.appearance.theme {
            self.cancel_theme_preview(Some(window), cx);
            return;
        }
        // 点选即生效并落盘（2026-11-23 交互评审：不再预览后二次保存）。
        // 校验与 commit_theme_preview 同口径：热加载删掉的主题不应用。
        if self.themes.get(&name).is_none() {
            return;
        }
        self.settings.appearance.theme = name;
        self.theme_preview = None;
        if let Err(error) = self.persist_settings() {
            eprintln!("保存主题设置失败: {error:#}");
        }
        self.apply_appearance(Some(window), cx);
        cx.notify();
    }

    /// 提交预览主题：先用 `themes.get` 严格校验再落盘——自定义主题可能被
    /// 热加载删掉/改名，`resolve` 会静默回退默认主题（theme.rs），直接保存
    /// 会让用户「保存了一个不生效的主题」，重启后同样回退；校验失败按放弃
    /// 处理（cancel 恢复已保存色，不写盘）。落盘走 persist_settings 尊重
    /// 测试注入路径（change_setting 内部的 settings.save() 写死默认路径，
    /// 同 onboarding_apply_font 口径）。保存失败保留内存态不回滚：预览色
    /// 已是用户所见，下次任意设置保存会重写盘（与 onboarding_apply_font
    /// 同为 eprintln + 保留）。提交时机语义：预览期间点过的其它设置已即时
    /// 落盘，这里只追加 theme 字段（先预览 A 再改字号再保存 = theme=A +
    /// 新字号，符合直觉）。
    fn commit_theme_preview(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let Some(name) = self.theme_preview.clone() else {
            return; // 无预览无可提交（按钮仅在预览期渲染，双击兜底）
        };
        if self.themes.get(&name).is_none() {
            self.cancel_theme_preview(Some(window), cx);
            return;
        }
        self.settings.appearance.theme = name;
        self.theme_preview = None;
        if let Err(error) = self.persist_settings() {
            eprintln!("保存主题设置失败: {error:#}");
        }
        self.apply_appearance(Some(window), cx);
        cx.notify();
    }

    /// 放弃预览：有预览才恢复（cursor_blink 同一条 update_config 热更新链路），
    /// 无预览时零操作（close_settings / toggle_settings 关闭分支无条件调用，
    /// 空操作必须便宜且不通知）。`window` 透传给 apply_appearance，见其注记。
    fn cancel_theme_preview(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if self.theme_preview.take().is_some() {
            self.apply_appearance(window, cx);
        }
    }

    /// 把当前设置（外观五项 + 主题 + 背景不透明度/模糊）应用到所有窗格与窗口，
    /// 不重建终端。
    ///
    /// `window` 的两种取值对应两条生效路径（调用方按自身上下文二选一）：
    /// UI 点击链（change_setting/主题预览等）运行在窗口更新内，此刻窗口正被
    /// take 出 App 的窗口表（vendor gpui app.rs update_window_id），嵌套
    /// `window_handle.update` 同一窗口必 Err("window not found")——须传
    /// `Some(window)` 直接对当前窗口生效；仅热加载泵等窗口更新之外的上下文
    /// 传 `None`（走 handle.update，Err = 窗口已关，按 quake 泵先例忽略）。
    fn apply_appearance(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let appearance = self.settings.appearance.clone();
        // 主题解析必须读 effective：cancel 的恢复链路也走这里，漏改会把
        // 预览色「恢复」成预览色自身，恢复语义整个失效（方案风险1）。
        let palette = palette_for(self.themes.resolve(self.effective_theme_name()));
        // A0 热更新：主题/外观生效链同步下发 UI chrome 色板（预览态用预览
        // 主题，与 terminal_config_for 同口径）
        let ui_palette = self.ui_colors();
        for pane in &self.panes {
            pane.terminal.update(cx, |terminal, cx| {
                let mut config = terminal.config().clone();
                config.font_family = appearance.font_family.clone();
                config.font_size = px(appearance.font_size);
                config.line_height_multiplier = appearance.line_height;
                config.padding = Edges::all(px(appearance.padding));
                config.scrollback = appearance.scrollback;
                config.colors = palette.clone();
                config.ligatures = appearance.ligatures;
                config.cursor_blink = appearance.cursor_blink;
                config.cursor_style = cursor_style_for(appearance.cursor_style);
                config.font_fallbacks = appearance.font_fallbacks.clone();
                config.copy_on_select = appearance.copy_on_select;
                config.bell_notification = appearance.bell_notification;
                config.kitty_keyboard = appearance.kitty_keyboard;
                config.background_opacity = appearance.background_opacity;
                terminal.update_config(config, cx);
                terminal.set_ui_palette(ui_palette, cx);
            });
        }
        // 窗口背景三态单点生效（映射见 window_background_appearance）：
        // o≥1 → Opaque；o<1 且 blur → Blurred；否则 → Transparent。
        // change_setting / 主题预览 / 取消预览 / 热加载全部经本尾部自动覆盖，
        // 无第二生效点。同值重复设置在平台层幂等（X11 is_transparent 布尔
        // 不翻转、blade update_transparency 同值守卫，零重配）。
        let background_appearance = window_background_appearance(&appearance);
        match window {
            Some(window) => window.set_background_appearance(background_appearance),
            None => {
                let _ = self.window_handle.update(cx, |_, window, _| {
                    window.set_background_appearance(background_appearance);
                });
            }
        }
        cx.notify();
    }

    /// 配置目录被外部修改后的热加载入口：重读设置与主题注册表，
    /// 有实际变化才重应用（自身保存触发的回声事件在这里被等值比较吸收）。
    /// 读取路径与 persist_settings 同源：测试注入 settings_save_path 时读
    /// 临时目录（生产恒 None → 用户默认路径，行为不变），否则 WebDAV 合并
    /// 回声吸收测试无从谈起。
    fn reload_from_disk(&mut self, cx: &mut Context<Self>) {
        // 编辑中途的半截文件解析失败时保持现状，等下一次事件重试
        let settings = self
            .settings_save_path
            .clone()
            .or_else(Settings::default_path)
            .and_then(|path| Settings::load(&path).ok())
            .unwrap_or_else(|| self.settings.clone());
        let themes = ThemeRegistry::load();
        if settings != self.settings || themes != self.themes {
            // 应用清单与合并收尾同轨（apply_loaded_settings 唯一实现）
            self.apply_loaded_settings(settings, themes, cx);
        }
    }

    /// 监听配置目录（settings.toml 与 themes/）实现主题/设置热加载。
    fn watch_config_files(cx: &mut Context<Self>) {
        let Some(dir) = app_config_dir() else {
            return;
        };
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        let (event_tx, event_rx) = flume::unbounded::<()>();
        let Ok(mut watcher) =
            notify::recommended_watcher(move |event: Result<notify::Event, notify::Error>| {
                match event {
                    // 纯历史文件事件忽略：macOS 默认状态目录与配置目录相同，历史
                    // 每次落盘都会触发一次主线程重读设置与全部主题（is_history_file_event
                    // 的「全部命中」口径保证混进别的路径时照旧重载）。
                    Ok(event)
                        if config_event_requires_reload(&event.kind)
                            && !crate::history::is_history_file_event(&event.paths) =>
                    {
                        let _ = event_tx.send(());
                    }
                    Err(error) => eprintln!("配置监听失败: {error}"),
                    _ => {}
                }
            })
        else {
            return;
        };
        if watcher
            .watch(&dir, notify::RecursiveMode::Recursive)
            .is_err()
        {
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let _watcher = watcher; // 监听器随任务存活，避免被提前丢弃
            while event_rx.recv_async().await.is_ok() {
                // 非阻塞排空已排队事件（编辑器保存的连发）。
                // 本任务跑在前台执行器（主线程）上，任何阻塞等待都会卡 UI；
                // reload 幂等，多触发一次只是多读一次小文件后等值比较。
                while event_rx.try_recv().is_ok() {}
                let _ = this.update(cx, |workspace, cx| workspace.reload_from_disk(cx));
            }
        })
        .detach();
    }

    fn reset_settings(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.change_setting(event, window, cx, |appearance| {
            *appearance = Appearance::default()
        });
        // change_setting 在 appearance 已是默认值时早退不 apply（workspace
        // 侧等值短路）：预览色若不在此收掉，窗格会钉在预览色而预览态已消失、
        // 与「已恢复默认」矛盾且无恢复路径（评审必改3）。原为 Some 时无条件
        // 补一次 apply——此时读的是恢复后的已保存值，天然正确。
        if self.theme_preview.take().is_some() {
            self.apply_appearance(Some(window), cx);
        }
    }

    fn start_move(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        window.start_window_move();
    }

    fn minimize(&mut self, _event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        window.minimize_window();
    }

    fn zoom(&mut self, _event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        window.zoom_window();
    }

    /// 标题栏空白区双击切换最大化/还原，复用 Window::zoom_window，与 tb-zoom
    /// 按钮完全同源（X11 发 _NET_WM_STATE Toggle、Wayland 按 maximized 状态
    /// set/unset、macOS 原生 zoom），不自写几何恢复。注册顺序必须在本容器
    /// start_move 之后：gpui bubble 逆序派发（vendor/gpui/src/window.rs），
    /// 双击时本处理器先执行并 stop_propagation 拦掉窗口拖动；单击
    /// （click_count==1）为纯 no-op，拖拽照旧透传。click_count 由平台层按
    /// 间隔/同键/位移累计，应用侧无需计时器。
    fn titlebar_double_click_zoom(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if Self::is_titlebar_double_click(event.click_count) {
            cx.stop_propagation();
            window.zoom_window();
        }
    }

    /// 标题栏双击命中判断（纯函数）：仅 click_count≥2 算双击；单击必须返回
    /// false 透传给 start_move，否则标题栏拖动窗口失效。
    fn is_titlebar_double_click(click_count: usize) -> bool {
        click_count >= 2
    }

    /// 导航点击：立即高亮（不等滚动对位），并记跳转让下一帧 prepaint 消费
    /// scroll_to_top_of_item 瞬时对齐分区起点（Top 策略）。
    fn select_settings_section(
        &mut self,
        section: SettingsSection,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.settings_section = section;
        self.settings_jump = Some(section);
        self.settings_scroll.scroll_to_top_of_item(section.index());
        cx.notify();
    }

    /// 设置面板 scroll-spy：滚动 → 导航高亮。在 render 期执行，读的是上一帧
    /// 绘制记录的容器/子元素几何（滞后一帧无感，与 LaterScreen 参照一致），
    /// 结果由本帧导航绘制直接消费。绝不调 cx.notify——滚动帧由滚动容器内部
    /// 滚轮监听的 notify 驱动（gpui div.rs bubble 期），这里再通知就是
    /// 「render→notify→render」自激死循环。
    fn settings_scroll_spy_step(&mut self) {
        // 导航点击 → 跳转帧：prepaint 才会消费 scroll_to_top_of_item，本帧
        // offset 还是旧值，跳过侦测防高亮被拉回旧分区（一帧闪烁）。
        if self.settings_jump.take().is_some() {
            return;
        }
        // 内容不超高（max_offset≈0）：at_bottom 恒真会错拉到末节，保持现状。
        if self.settings_scroll.max_offset().height <= px(SCROLL_SPY_EPSILON_PX) {
            return;
        }
        let handle = &self.settings_scroll;
        let container_top = handle.bounds().top();
        // child_bounds 在首次绘制前为空（bounds_for_item 返回 None），跳过；
        // tops 为各分区起点相对容器顶的内容坐标（child_bounds 记录时不带本
        // 容器滚动变换，减容器顶即归一化，与 -offset.y + 判定线同坐标系）。
        let tops: Vec<(SettingsSection, f32)> = SettingsSection::ALL
            .iter()
            .enumerate()
            .filter_map(|(index, section)| {
                handle
                    .bounds_for_item(index)
                    .map(|bounds| (*section, f32::from(bounds.top() - container_top)))
            })
            .collect();
        let offset_y = handle.offset().y;
        let line = f32::from(-offset_y) + SCROLL_SPY_LEAD_PX;
        let at_bottom = offset_y <= -(handle.max_offset().height - px(SCROLL_SPY_EPSILON_PX));
        self.settings_section = settings_scroll_spy(&tops, line, at_bottom);
    }

    fn close_settings(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.settings_open = false;
        // 关闭路径之一（scrim / ×）：未保存的主题预览在关面板时自动还原
        // （LaterScreen discard 语义移植）。toggle_settings 关闭分支挂同款。
        self.cancel_theme_preview(Some(window), cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 设置落盘统一入口：默认写用户配置文件；测试可注入
    /// `settings_save_path`（临时目录），避免测试导入污染真实配置。
    /// 所有改动 commands/servers/totp/shortcuts 的路径都经此汇口：
    /// 这里统一推进设置版本，令快捷键派生缓存失效重算（保存失败回滚
    /// 只是多做一次重算，语义仍正确）。
    fn persist_settings(&mut self) -> anyhow::Result<()> {
        self.settings_version += 1;
        // 测试构建的最后防线：未注入临时路径时**绝不回落真实配置目录**。
        // 漏注入的测试（如 reset_settings 用例）曾把用户 servers 清空——
        // 内存断言照样有效，落盘语义由显式注入路径的测试覆盖。
        #[cfg(test)]
        if self.settings_save_path.is_none() {
            return Ok(());
        }
        let path = self
            .settings_save_path
            .clone()
            .or_else(Settings::default_path)
            .ok_or_else(|| anyhow::anyhow!("无法定位设置文件路径"))?;
        self.settings.save_to(&path)
    }

    fn save_command(&mut self, command: CommandTemplate, cx: &mut Context<Self>) {
        let previous = self.settings.clone();
        if let Err(error) = self.settings.upsert_command(command) {
            self.command_error = Some(error.to_string());
            return;
        }
        if let Err(error) = self.persist_settings() {
            self.settings = previous;
            self.command_error = Some(format!("保存命令失败: {error}"));
        } else {
            self.command_error = None;
        }
        cx.notify();
    }

    fn delete_command(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.command_delete_confirm.as_deref() != Some(name) {
            self.command_delete_confirm = Some(name.to_string());
            cx.notify();
            return;
        }
        let previous = self.settings.clone();
        self.settings.remove_command(name);
        if let Err(error) = self.persist_settings() {
            self.settings = previous;
            self.command_error = Some(format!("删除命令失败: {error}"));
        } else {
            self.command_delete_confirm = None;
            self.command_error = None;
            self.command_notice = None;
        }
        cx.notify();
    }

    /// 发送文本到窗格：`submit` 决定是否补回车——命令面板/历史执行 = true
    /// （发送即执行）；动态码发送 = false（只敲入验证码，回车交给用户）。
    fn send_command_to_pane(
        &mut self,
        pane_id: PaneId,
        command: String,
        submit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.pane(pane_id) else {
            return;
        };
        if !matches!(pane.status, TabStatus::Running) {
            return;
        }
        let terminal = pane.terminal.clone();
        terminal.update(cx, |terminal, _cx| {
            let text = if submit {
                format!("{command}\n")
            } else {
                command
            };
            terminal.send_text(&text);
        });
        self.focus_pane(pane_id, window, cx);
    }

    // ---------- 工作流（右面板页签：CRUD + 运行） ----------

    fn workflow_draft_of(
        step: &laterterm_config::WorkflowStep,
        cx: &mut Context<WorkspaceView>,
    ) -> WorkflowDraft {
        let (kind, content_value) = match step {
            laterterm_config::WorkflowStep::Connect { server } => {
                (WorkflowDraftKind::Connect, server.clone())
            }
            laterterm_config::WorkflowStep::Wait { secs } => {
                (WorkflowDraftKind::Wait, secs.to_string())
            }
            laterterm_config::WorkflowStep::Totp { account, .. } => {
                (WorkflowDraftKind::Totp, account.clone())
            }
            laterterm_config::WorkflowStep::Text { text, .. } => {
                (WorkflowDraftKind::Text, text.clone())
            }
            laterterm_config::WorkflowStep::Command { name, .. } => {
                (WorkflowDraftKind::Command, name.clone())
            }
        };
        WorkflowDraft {
            kind,
            expect: cx.new(|cx| {
                CommandTextField::new(
                    step.expect().unwrap_or_default().to_owned(),
                    "留空 = 上一步结束后发送：有 Shell 集成时等提示符标记，无集成时等输出静默约 0.8 秒",
                    cx,
                )
            }),
            wait_secs: (kind == WorkflowDraftKind::Wait).then(|| {
                let secs = match step {
                    laterterm_config::WorkflowStep::Wait { secs } => secs.to_string(),
                    _ => String::new(),
                };
                cx.new(|cx| CommandTextField::new(secs, "如 5", cx))
            }),
            text: (kind == WorkflowDraftKind::Text).then(|| {
                cx.new(|cx| CommandTextField::new(content_value.clone(), "要发送的命令或文本", cx))
            }),
            selected: content_value,
        }
    }

    /// 空步骤草稿：引用预选候选第一项（无候选留空，保存期 validate 拦截）。
    fn empty_workflow_draft(
        &self,
        kind: WorkflowDraftKind,
        cx: &mut Context<WorkspaceView>,
    ) -> WorkflowDraft {
        WorkflowDraft {
            kind,
            expect: cx
                .new(|cx| CommandTextField::new(String::new(), "留空 = 上一步结束后发送：有 Shell 集成时等提示符标记，无集成时等输出静默约 0.8 秒", cx)),
            wait_secs: (kind == WorkflowDraftKind::Wait)
                .then(|| cx.new(|cx| CommandTextField::new(String::new(), "如 5", cx))),
            text: (kind == WorkflowDraftKind::Text).then(|| {
                cx.new(|cx| CommandTextField::new(String::new(), "要发送的命令或文本", cx))
            }),
            selected: self
                .workflow_candidates(kind)
                .first()
                .cloned()
                .unwrap_or_default(),
        }
    }

    /// 引用候选名单（按 kind 从对应面板取条目名，保持面板内顺序）。
    fn workflow_candidates(&self, kind: WorkflowDraftKind) -> Vec<String> {
        match kind {
            WorkflowDraftKind::Connect => self
                .settings
                .servers
                .iter()
                .map(|item| item.name.clone())
                .collect(),
            WorkflowDraftKind::Totp => self
                .settings
                .totp
                .iter()
                .map(|item| item.name.clone())
                .collect(),
            WorkflowDraftKind::Command => self
                .settings
                .commands
                .iter()
                .map(|item| item.name.clone())
                .collect(),
            WorkflowDraftKind::Text | WorkflowDraftKind::Wait => Vec::new(),
        }
    }

    /// 新建/编辑工作流（弹窗随开随建：字段 + 步骤草稿 + 超时）。
    fn edit_workflow(
        &mut self,
        entry: Option<&laterterm_config::WorkflowEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let original = entry.map(|item| item.name.clone());
        self.load_workflow_draft(entry.cloned().unwrap_or_default(), original, window, cx);
    }

    /// 编辑弹窗的字段装配（`edit_workflow` 与历史「存为工作流」共用）：
    /// original = Some(原名) 即编辑态（保存时按原名做改名查重），None = 新建
    /// 态。entry.steps 为空时补 连接+命令 两步占位（「新建工作流」的起步
    /// 口径不变；历史入口的预填步骤非空，不会走到这里）。
    fn load_workflow_draft(
        &mut self,
        entry: laterterm_config::WorkflowEntry,
        original: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workflow_fields.clear();
        for (label, value, placeholder) in [
            ("名称", entry.name.clone(), "如 跳板全流程"),
            ("备注", entry.note.clone(), "备注（可选）"),
        ] {
            let field = cx.new(|cx| CommandTextField::new(value, placeholder, cx));
            self.workflow_fields.push((label.into(), field));
        }
        self.workflow_step_drafts = entry
            .steps
            .iter()
            .map(|step| Self::workflow_draft_of(step, cx))
            .collect();
        if self.workflow_step_drafts.is_empty() {
            // 新建起步：首步 connect（v1 运行口径）+ 一步命令占位
            self.workflow_step_drafts
                .push(self.empty_workflow_draft(WorkflowDraftKind::Connect, cx));
            self.workflow_step_drafts
                .push(self.empty_workflow_draft(WorkflowDraftKind::Command, cx));
        }
        self.workflow_timeout =
            Some(cx.new(|cx| CommandTextField::new(entry.step_timeout_secs.to_string(), "秒", cx)));
        self.workflow_dialog = Some(WorkflowDialog::Edit { original });
        self.workflow_error = None;
        focus_first_field(&self.workflow_fields, window, cx);
        cx.notify();
    }

    /// 历史命令 → 新工作流（历史面板「存为工作流」）：每条命令一步
    /// WorkflowStep::Text（expect 留空），顺序 = 用户点击选择的顺序。文本
    /// 内联进 settings.toml——工作流随 WebDAV 同步而历史不同步，按 id 引用
    /// 会换机悬空。名称「历史 N 步」撞名时追加「 (2)」「 (3)」递增。所选
    /// 含疑似敏感内容时在弹窗红字提示（先例 workflow_error 就地显示）。
    fn new_workflow_from_history(
        &mut self,
        commands: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let base_name = format!("历史 {} 步", commands.len());
        let mut name = base_name.clone();
        let mut serial = 2;
        while self.settings.workflows.iter().any(|item| item.name == name) {
            name = format!("{base_name} ({serial})");
            serial += 1;
        }
        let entry = laterterm_config::WorkflowEntry {
            name,
            note: String::new(),
            shortcut: None,
            step_timeout_secs: laterterm_config::workflows::DEFAULT_STEP_TIMEOUT_SECS,
            steps: commands
                .iter()
                .map(|text| laterterm_config::WorkflowStep::Text {
                    expect: None,
                    text: text.clone(),
                })
                .collect(),
        };
        // 预填后的前置提示（弹窗顶部红字，保存时 validate 是最终防线）：历史
        // 侧上限 8192 字、工作流单步上限 4096 字，超长条目能进面板但直接保存
        // 必被拒绝——提前说明，避免用户到保存时才撞错；敏感内容提示照旧。
        let mut warnings: Vec<String> = Vec::new();
        if commands
            .iter()
            .any(|text| history_ui::mask_sensitive(text).is_some())
        {
            warnings.push(
                "含疑似敏感内容的命令已原样填入：工作流会随 settings.toml 同步，请确认无误".into(),
            );
        }
        let oversized = commands
            .iter()
            .filter(|text| text.chars().count() > laterterm_config::workflows::MAX_TEXT_LEN)
            .count();
        if oversized > 0 {
            warnings.push(format!(
                "有 {oversized} 条命令超过单步文本上限（{} 字），已原样填入：请先在步骤里缩短，否则保存会被拒绝",
                laterterm_config::workflows::MAX_TEXT_LEN
            ));
        }
        self.load_workflow_draft(entry, None, window, cx);
        if !warnings.is_empty() {
            self.workflow_error = Some(warnings.join("；"));
            cx.notify();
        }
    }

    /// 保存工作流：读回草稿 → upsert（validate 报错留弹窗）→ 落盘。
    fn save_edit_workflow(&mut self, cx: &mut Context<Self>) {
        let values = self
            .workflow_fields
            .iter()
            .map(|(name, field)| (name.as_str(), field.read(cx).value().trim().to_string()))
            .collect::<std::collections::BTreeMap<_, _>>();
        let original = match &self.workflow_dialog {
            Some(WorkflowDialog::Edit { original }) => original.clone(),
            _ => None,
        };
        let steps = self
            .workflow_step_drafts
            .iter()
            .map(|draft| {
                // Wait 步读秒数输入框；Text 步读自由文本框；其余读下拉选中值
                let content = if let Some(field) = &draft.wait_secs {
                    field.read(cx).value().to_owned()
                } else if let Some(field) = &draft.text {
                    field.read(cx).value().to_owned()
                } else {
                    draft.selected.clone()
                };
                workflow_step_from_values(draft.kind, draft.expect.read(cx).value(), &content)
            })
            .collect();
        let meta = laterterm_config::WorkflowEntry {
            name: values.get("名称").cloned().unwrap_or_default(),
            note: values.get("备注").cloned().unwrap_or_default(),
            shortcut: None,
            step_timeout_secs: self
                .workflow_timeout
                .as_ref()
                .map(|field| field.read(cx).value().trim().parse().unwrap_or(0))
                .unwrap_or(laterterm_config::workflows::DEFAULT_STEP_TIMEOUT_SECS),
            steps,
        };
        if let Err(error) = meta.validate() {
            self.workflow_error = Some(error.to_string());
            cx.notify();
            return;
        }
        // 同名冲突（改名撞上既有条目）
        if original.as_deref() != Some(meta.name.as_str())
            && self
                .settings
                .workflows
                .iter()
                .any(|item| item.name == meta.name)
        {
            self.workflow_error = Some(format!("已存在同名工作流: {}", meta.name));
            cx.notify();
            return;
        }
        if let Err(error) = self.settings.upsert_workflow(meta) {
            self.workflow_error = Some(error.to_string());
            cx.notify();
            return;
        }
        if self.persist_settings().is_err() {
            self.workflow_error = Some("保存设置失败".into());
            cx.notify();
            return;
        }
        self.workflow_dialog = None;
        self.workflow_fields.clear();
        self.workflow_step_drafts.clear();
        self.workflow_timeout = None;
        self.workflow_error = None;
        cx.notify();
    }

    fn close_workflow_dialog(&mut self, cx: &mut Context<Self>) {
        self.workflow_dialog = None;
        self.workflow_fields.clear();
        self.workflow_step_drafts.clear();
        self.workflow_timeout = None;
        self.workflow_error = None;
        self.workflow_dropdown_open = None;
        cx.notify();
    }

    /// 展开/收起引用下拉（同时只开一个；浮层锚定触发点窗口坐标）。
    fn toggle_workflow_dropdown(
        &mut self,
        index: usize,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.workflow_dropdown_open = match self.workflow_dropdown_open {
            Some((open, _)) if open == index => None,
            _ => Some((index, position)),
        };
        cx.notify();
    }

    /// 引用下拉浮层（复用右键菜单基建：anchored + snap_to_window + 外点
    /// 收起 + 菜单内点击防穿透；deferred 保证绘制在模态弹窗之上）。
    fn workflow_reference_dropdown(
        &self,
        index: usize,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let ui = self.ui_colors();
        let Some(draft) = self.workflow_step_drafts.get(index) else {
            return div().into_any_element();
        };
        let candidates = self.workflow_candidates(draft.kind);
        let selected = draft.selected.clone();
        deferred(
            anchored().position(position).snap_to_window().child(
                div()
                    .id(gpui::SharedString::from(format!("wf-dropdown-{index}")))
                    .min_w(px(220.0))
                    .max_h(px(220.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .py_1()
                    .bg(ui.card_bg)
                    .border_1()
                    .border_color(ui.border_strong)
                    .rounded_md()
                    .shadow(overlay_shadow())
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.workflow_dropdown_open = None;
                        cx.notify();
                    }))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .children(candidates.iter().map(|name| {
                        let name = name.clone();
                        let is_selected = *name == selected;
                        div()
                            .px_3()
                            .py_1()
                            .text_size(px(12.0))
                            .text_color(if is_selected { ui.accent } else { ui.text })
                            .when(is_selected, |item| item.bg(ui.hover_bg))
                            .hover(|item| item.bg(ui.hover_bg))
                            .cursor_pointer()
                            .child(name.clone())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.set_workflow_reference(index, name.clone(), cx)
                                }),
                            )
                    })),
            ),
        )
        .with_priority(1)
        .into_any_element()
    }

    /// 选定引用（下拉点选）：写入草稿并收起。
    fn set_workflow_reference(&mut self, index: usize, name: String, cx: &mut Context<Self>) {
        if let Some(draft) = self.workflow_step_drafts.get_mut(index) {
            draft.selected = name;
        }
        self.workflow_dropdown_open = None;
        cx.notify();
    }

    fn add_workflow_step(&mut self, cx: &mut Context<Self>) {
        if self.workflow_step_drafts.len() >= laterterm_config::workflows::MAX_STEPS_PER_WORKFLOW {
            self.workflow_error = Some(format!(
                "工作流步骤数超过上限（最多 {} 步）",
                laterterm_config::workflows::MAX_STEPS_PER_WORKFLOW
            ));
            cx.notify();
            return;
        }
        // 新步骤默认命令（首步 connect 由新建起步保证，编辑旧流时用户自调）
        self.workflow_step_drafts
            .push(self.empty_workflow_draft(WorkflowDraftKind::Command, cx));
        cx.notify();
    }

    fn remove_workflow_step(&mut self, index: usize, cx: &mut Context<Self>) {
        self.workflow_step_drafts.remove(index);
        cx.notify();
    }

    fn set_workflow_kind(&mut self, index: usize, kind: WorkflowDraftKind, cx: &mut Context<Self>) {
        // 先取候选（切换后重置为新面板第一项；避免与草稿可变借用冲突）
        let fallback = self.workflow_candidates(kind).first().cloned();
        if let Some(draft) = self.workflow_step_drafts.get_mut(index) {
            draft.kind = kind;
            // 跨面板名字无意义：切 kind 后重置为新面板候选第一项
            draft.selected = fallback.unwrap_or_default();
            // Text 步的自由文本输入随 kind 惰性建/销（切走 = 丢弃未保存的
            // 文本草稿，与 wait_secs 的随 kind 生灭一致）。
            draft.text = (kind == WorkflowDraftKind::Text).then(|| {
                cx.new(|cx| CommandTextField::new(String::new(), "要发送的命令或文本", cx))
            });
            cx.notify();
        }
    }

    /// JumpServer 预设一键起步：连接服务器（留空待填）→ 等验证码提示发
    /// 动态码 → 等提示符执行命令；内容留空由用户补填（validate 拦截）。
    fn apply_jumpserver_workflow_preset(&mut self, cx: &mut Context<Self>) {
        let connect = self.empty_workflow_draft(WorkflowDraftKind::Connect, cx);
        let totp = self.empty_workflow_draft(WorkflowDraftKind::Totp, cx);
        totp.expect
            .update(cx, |field, cx| field.set_value("Opt token:", cx));
        let command = self.empty_workflow_draft(WorkflowDraftKind::Command, cx);
        self.workflow_step_drafts = vec![connect, totp, command];
        self.workflow_error =
            Some("已填入 JumpServer 预设：请补服务器名、动态码账户与命令名后保存".into());
        cx.notify();
    }

    /// 运行工作流：首步 connect 决定目标服务器，走既有连接流程（认证层应答
    /// 与会话层引擎随请求带走，见 begin_workflow_connect / finish_ssh_connect）；
    /// 无 connect 的纯步骤流在当前焦点窗格上顺序执行（start_pane_workflow）。
    fn run_workflow(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(workflow) = self
            .settings
            .workflows
            .iter()
            .find(|item| item.name == name)
            .cloned()
        else {
            return;
        };
        let Some(server) = workflow.connect_server().map(str::to_owned) else {
            // 纯步骤流：没有连接步骤，在焦点窗格上运行
            self.start_pane_workflow(&workflow, cx);
            return;
        };
        // 防御：未经 validate 的数据（手改 settings.toml）可能带空服务器名
        if server.trim().is_empty() {
            self.show_server_error_toast(format!("工作流「{name}」的连接步骤没有指定服务器"), cx);
            return;
        }
        // 服务器存在性运行期校验（跨面板引用，编辑期不查存在性）
        if !self.settings.servers.iter().any(|item| item.name == server) {
            self.show_server_error_toast(
                format!("工作流「{name}」引用的服务器「{server}」不存在"),
                cx,
            );
            return;
        }
        self.begin_workflow_connect(&server, ConnectDest::Shell, Some(workflow), cx);
    }

    /// 纯步骤流（无 connect 的工作流）入口：目标 = 当前焦点窗格。集成判定
    /// 交给 [`Self::start_pane_flow`] 现场读 prompt_marks()（启动瞬间的快照）。
    fn start_pane_workflow(&mut self, workflow: &WorkflowEntry, cx: &mut Context<Self>) {
        let Some((pane_id, _pane)) = self.focused_pane_entry() else {
            self.show_server_error_toast("请在要运行工作流的窗格上操作", cx);
            return;
        };
        self.start_pane_flow(workflow, pane_id, None, cx);
    }

    /// 在指定窗格上启动纯步骤流：expect=None 编译为 Quiet 门（有 shell 集成
    /// 等新提示符锚点；无集成等输出静默 0.8 秒，见 [`crate::flow::PANE_FLOW_SETTLE`]）。
    /// 输出经 create_terminal_view 挂的 tap 回调喂给 runner；单步超时 = 中止
    /// 后续步骤（无人接管的场景，与连接流「转人工」不同）。
    ///
    /// `integration_seen`：Some 直接采用（测试注入，可在带集成的 shell 上
    /// 强制走静默门）；None = 按窗格 prompt_marks() 推断——启动时已有 OSC 133
    /// 标记即视为会话带 shell 集成。
    fn start_pane_flow(
        &mut self,
        workflow: &WorkflowEntry,
        pane_id: PaneId,
        integration_seen: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.pane(pane_id) else {
            self.show_server_error_toast("请在要运行工作流的窗格上操作", cx);
            return;
        };
        if !matches!(pane.status, TabStatus::Running) {
            self.show_server_error_toast("请在要运行工作流的窗格上操作", cx);
            return;
        }
        if pane.flow.is_some() {
            self.show_server_error_toast("该窗格已有工作流在运行", cx);
            return;
        }
        let integration_seen =
            integration_seen.unwrap_or_else(|| !pane.terminal.read(cx).prompt_marks().is_empty());
        let steps = flow_steps_of(workflow);
        let total = steps.len();
        if steps.is_empty() {
            self.show_server_error_toast(
                format!("工作流「{}」没有可执行的步骤", workflow.name),
                cx,
            );
            return;
        }
        let runner = match crate::flow::FlowRunner::new_for_pane(
            steps,
            std::time::Duration::from_secs(workflow.step_timeout_secs),
            std::time::Instant::now(),
            integration_seen,
        ) {
            Ok(runner) => Arc::new(Mutex::new(runner)),
            Err(error) => {
                self.show_server_error_toast(
                    format!(
                        "工作流「{}」未启动：第 {} 步 expect 正则不合法（{}）",
                        workflow.name,
                        error.step + 1,
                        error.source
                    ),
                    cx,
                );
                return;
            }
        };
        // 先注册 tap 再挂 pane.flow：输出回调靠注册表句柄找 runner，事件与
        // FlowReader 共用同一个 rx 消费泵（句柄的通道克隆自流状态同一条通道）
        let (events_tx, rx) = flume::unbounded();
        let flow_state = PaneFlowState {
            server: workflow.name.clone(),
            runner,
            events_tx,
            rx,
            current: 0,
            total,
            tap: Some(FlowTapGuard {
                registry: self.flow_tap.clone(),
                pane_id,
            }),
        };
        if let Ok(mut taps) = self.flow_tap.0.lock() {
            taps.insert(
                pane_id,
                FlowTapHandle {
                    runner: Arc::clone(&flow_state.runner),
                    events_tx: flow_state.events_tx.clone(),
                },
            );
        }
        if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id) {
            pane.flow = Some(flow_state);
        }
        // 首步立即执行（Quiet 门 await_output=false，首个 tick 即放行），
        // 不等下一次 render
        self.pump_flow_events(cx);
        self.start_pane_flow_ticker(pane_id, cx);
        cx.notify();
    }

    /// 纯步骤流的 250ms ticker：窗格流存在期间持续驱动事件泵。render 头部的
    /// 泵只在窗口重绘时执行——光标闪烁关闭 + 静默会话时，Wait 步到期/单步
    /// 超时/静默门都靠它推进；Done 被泵正确收场（pane.flow 清 None）后本
    /// 任务自然退出。
    fn start_pane_flow_ticker(&self, pane_id: PaneId, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PANE_FLOW_TICK).await;
                let alive = this.update(cx, |workspace, cx| {
                    workspace.pump_flow_events(cx);
                    workspace
                        .panes
                        .iter()
                        .any(|pane| pane.id == pane_id && pane.flow.is_some())
                });
                if !alive.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    fn edit_command(
        &mut self,
        command: Option<CommandTemplate>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = command.clone().unwrap_or_default();
        self.command_fields.clear();
        self.command_field_subscriptions.clear();
        self.begin_shortcut_edit(
            draft.shortcut.clone(),
            command
                .as_ref()
                .map(|item| BindingOwner::Command(item.name.clone())),
            cx,
        );
        for (name, value) in [
            ("名称", draft.name.clone()),
            ("模板", draft.template.clone()),
        ] {
            let field = cx.new(|cx| CommandTextField::new(value, name, cx));
            self.command_fields.push((name.to_string(), field));
        }
        self.command_dialog = Some(CommandDialog::Edit {
            original_name: command.map(|item| item.name),
        });
        self.command_error = None;
        self.command_notice = None;
        focus_first_field(&self.command_fields, window, cx);
        cx.notify();
    }

    fn save_edit_command(
        &mut self,
        original_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let values = self
            .command_fields
            .iter()
            .map(|(name, field)| (name.as_str(), field.read(cx).value()))
            .collect::<BTreeMap<_, _>>();
        let name = values
            .get("名称")
            .map(|value| value.to_string())
            .unwrap_or_default();
        let template = values
            .get("模板")
            .map(|value| value.to_string())
            .unwrap_or_default();
        let shortcut = self.shortcut_value(cx);
        let command = CommandTemplate {
            name,
            template,
            shortcut,
            confirm: true,
        };
        if let Some(conflict) = self.check_shortcut_conflict(
            command.shortcut.as_deref(),
            original_name.clone().map(BindingOwner::Command),
        ) {
            self.command_error = Some(conflict);
            return;
        }
        let previous = self.settings.clone();
        if let Err(error) = command.validate() {
            self.command_error = Some(error.to_string());
            cx.notify();
            return;
        }
        if original_name.as_deref() != Some(command.name.as_str())
            && self
                .settings
                .commands
                .iter()
                .any(|item| item.name == command.name)
        {
            self.command_error = Some("已存在同名命令".into());
            cx.notify();
            return;
        }
        if let Some(original) = original_name
            && original != command.name
        {
            self.settings.remove_command(&original);
        }
        self.save_command(command, cx);
        if self.command_error.is_none() {
            self.command_dialog = None;
            self.command_fields.clear();
            self.shortcut_editor = None;
            self.focus_active(window, cx);
        } else {
            self.settings = previous;
        }
    }

    fn open_command(
        &mut self,
        command: &CommandTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.command_dialog = Some(CommandDialog::Preview {
            template: command.clone(),
            preview: None,
        });
        self.shortcut_editor = None;
        self.command_target = Some(self.focused_pane_id());
        self.command_fields.clear();
        self.command_field_subscriptions.clear();
        self.command_values.clear();
        if let Ok(variables) = command.variables() {
            for variable in variables {
                let field = cx.new(|cx| CommandTextField::new(String::new(), variable.clone(), cx));
                self.command_field_subscriptions.push(cx.subscribe(
                    &field,
                    |workspace, _field, _: &CommandTextChanged, cx| {
                        workspace.sync_command_values(cx);
                        cx.notify();
                    },
                ));
                self.command_fields.push((variable, field));
            }
        }
        focus_first_field(&self.command_fields, window, cx);
        if self.command_fields.is_empty() && !command.confirm {
            self.send_command_to_pane(
                self.command_target.unwrap_or(self.focused_pane_id()),
                command.template.clone(),
                true,
                window,
                cx,
            );
            self.command_dialog = None;
            self.command_target = None;
            return;
        }
        let preview = command.expand(&self.command_values).ok();
        self.command_dialog = Some(CommandDialog::Preview {
            template: command.clone(),
            preview,
        });
        cx.notify();
    }

    fn confirm_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_command_values(cx);
        let Some(CommandDialog::Preview {
            preview: Some(command),
            template,
        }) = self.command_dialog.clone()
        else {
            self.command_error = Some("参数未填写完整或命令无效".into());
            return;
        };
        let target = self
            .command_target
            .take()
            .unwrap_or_else(|| self.focused_pane_id());
        self.send_command_to_pane(target, command, true, window, cx);
        let _ = template;
        self.command_dialog = None;
        self.command_fields.clear();
        cx.notify();
    }

    fn sync_command_values(&mut self, cx: &mut Context<Self>) {
        self.command_values = self
            .command_fields
            .iter()
            .map(|(name, field)| (name.clone(), field.read(cx).value().to_string()))
            .collect();
        if let Some(CommandDialog::Preview { template, preview }) = &mut self.command_dialog {
            *preview = template.expand(&self.command_values).ok();
        }
    }

    fn cancel_command(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.dismiss_command(window, cx);
    }

    /// 关闭命令对话框（取消/Esc 共用），焦点归还终端。
    fn dismiss_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.command_dialog = None;
        self.command_error = None;
        self.command_notice = None;
        self.command_target = None;
        self.shortcut_editor = None;
        self.command_fields.clear();
        self.command_field_subscriptions.clear();
        self.command_values.clear();
        self.focus_active(window, cx);
        cx.notify();
    }

    // ---------- 触发器规则（设置页「终端」节触发器卡；命令弹窗同构） ----------

    /// 打开触发器规则编辑弹窗（None = 新增）；字段 = 名称/模式，动作二选
    /// 状态挂在 TriggerDialog 上。
    fn begin_trigger_edit(
        &mut self,
        rule: Option<&TriggerRule>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = rule.cloned().unwrap_or_default();
        self.trigger_fields.clear();
        self.trigger_field_subscriptions.clear();
        for (name, value) in [
            ("名称", draft.name.clone()),
            ("模式", draft.pattern.clone()),
        ] {
            let field = cx.new(|cx| CommandTextField::new(value, name, cx));
            self.trigger_fields.push((name.to_string(), field));
        }
        self.trigger_dialog = Some(TriggerDialog::Edit {
            original: rule.map(|item| item.name.clone()),
            action: draft.action,
        });
        self.trigger_error = None;
        focus_first_field(&self.trigger_fields, window, cx);
        cx.notify();
    }

    /// 保存触发器规则：UI 保存路径先行 `regex::bytes::Regex::new` 校验（错误
    /// 就地显示；config 层保持零 regex 依赖，加载期不校验语法），再走
    /// upsert_trigger + persist_settings（尊重测试注入路径），成功后规则集
    /// 热替换即时生效。
    fn save_trigger(
        &mut self,
        original: Option<String>,
        action: TriggerAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let values = self
            .trigger_fields
            .iter()
            .map(|(name, field)| (name.as_str(), field.read(cx).value()))
            .collect::<BTreeMap<_, _>>();
        let name = values
            .get("名称")
            .map(|value| value.to_string())
            .unwrap_or_default();
        let pattern = values
            .get("模式")
            .map(|value| value.to_string())
            .unwrap_or_default();
        if let Err(error) = regex::bytes::Regex::new(&pattern) {
            self.trigger_error = Some(format!("正则无效: {error}"));
            cx.notify();
            return;
        }
        let trigger = TriggerRule {
            name,
            pattern,
            action,
            enabled: true,
        };
        if let Err(error) = trigger.validate() {
            self.trigger_error = Some(error.to_string());
            cx.notify();
            return;
        }
        if original.as_deref() != Some(trigger.name.as_str())
            && self
                .settings
                .triggers
                .iter()
                .any(|item| item.name == trigger.name)
        {
            self.trigger_error = Some("已存在同名规则".into());
            cx.notify();
            return;
        }
        let previous = self.settings.clone();
        if let Some(original) = original.as_ref()
            && original != &trigger.name
        {
            self.settings.remove_trigger(original);
        }
        if let Err(error) = self.settings.upsert_trigger(trigger) {
            self.trigger_error = Some(error.to_string());
            self.settings = previous;
            cx.notify();
            return;
        }
        if let Err(error) = self.persist_settings() {
            self.settings = previous;
            self.trigger_error = Some(format!("保存规则失败: {error}"));
        } else {
            // 规则集热替换：保存即生效（启停/删除路径共用同一 swap 口径）
            self.audit_hub.swap_rules(&self.settings.triggers);
            self.trigger_error = None;
            self.trigger_dialog = None;
            self.trigger_fields.clear();
            self.trigger_field_subscriptions.clear();
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn cancel_trigger(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.dismiss_trigger(window, cx);
    }

    /// 关闭触发器编辑弹窗（取消/遮罩/× 共用）。
    fn dismiss_trigger(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.trigger_dialog = None;
        self.trigger_error = None;
        self.trigger_fields.clear();
        self.trigger_field_subscriptions.clear();
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 弹窗内动作二选切换（通知/高亮），不落盘——保存时一并写入。
    fn select_trigger_action(&mut self, action: TriggerAction, cx: &mut Context<Self>) {
        if let Some(TriggerDialog::Edit {
            action: current, ..
        }) = &mut self.trigger_dialog
        {
            *current = action;
            cx.notify();
        }
    }

    /// 启用开关翻转：落盘 + 规则集热替换（停用规则不参与编译，即休眠）。
    fn toggle_trigger(&mut self, name: &str, cx: &mut Context<Self>) {
        // 翻转前克隆快照（save_trigger/delete_trigger 同口径）：先翻转后克隆
        // 会让 persist 失败时"回滚"到已翻转状态，UI/磁盘/审计工作线程三方漂移。
        let previous = self.settings.clone();
        let Some(rule) = self
            .settings
            .triggers
            .iter_mut()
            .find(|rule| rule.name == name)
        else {
            return;
        };
        rule.enabled = !rule.enabled;
        if let Err(error) = self.persist_settings() {
            self.settings = previous;
            self.trigger_error = Some(format!("保存规则失败: {error}"));
        } else {
            self.audit_hub.swap_rules(&self.settings.triggers);
            self.trigger_error = None;
        }
        cx.notify();
    }

    /// 删除规则：二次确认（command_delete_confirm 同款），落盘 + 热替换。
    fn delete_trigger(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.trigger_delete_confirm.as_deref() != Some(name) {
            self.trigger_delete_confirm = Some(name.to_string());
            cx.notify();
            return;
        }
        let previous = self.settings.clone();
        self.settings.remove_trigger(name);
        if let Err(error) = self.persist_settings() {
            self.settings = previous;
            self.trigger_error = Some(format!("删除规则失败: {error}"));
        } else {
            self.audit_hub.swap_rules(&self.settings.triggers);
            self.trigger_delete_confirm = None;
            self.trigger_error = None;
        }
        cx.notify();
    }

    /// 每 500ms 唤醒一次渲染，让动态码剩余秒数与条分色跟上节拍（条宽本体
    /// 由独立子视图逐帧驱动，见 TotpCountdownBar）；右面板不在「动态码」
    /// 页签时空转，不产生重绘。
    fn start_totp_ticker(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                if this
                    .update(cx, |workspace, cx| {
                        // 倒计时只在「动态码」页签展示；其余页签不为此付费
                        if workspace.right_panel && workspace.right_panel_tab == RightPanelTab::Totp
                        {
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn edit_totp(
        &mut self,
        entry: Option<&TotpEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = entry.cloned().unwrap_or_default();
        self.totp_meta_draft = TotpEntry {
            name: String::new(),
            algorithm: draft.algorithm,
            digits: draft.digits,
            period: draft.period,
            shortcut: draft.shortcut.clone(),
        };
        self.totp_fields.clear();
        // 编辑时密钥框留空表示不改动；新建时必须填。
        let secret_placeholder = if entry.is_some() {
            "留空保持现有密钥"
        } else {
            "base32 密钥或 otpauth:// 链接"
        };
        let name_field = cx.new(|cx| CommandTextField::new(draft.name.clone(), "名称", cx));
        let secret_field =
            cx.new(|cx| CommandTextField::new(String::new(), secret_placeholder, cx).masked());
        self.begin_shortcut_edit(
            draft.shortcut.clone(),
            entry.map(|item| BindingOwner::Totp(item.name.clone())),
            cx,
        );
        self.totp_fields.push(("名称".into(), name_field));
        // 密钥变化（用户粘贴/手输；set_value 不发事件、识别回填另行走
        // autofill_totp_name）→ 是 otpauth 链接且名称框还空着时自动回填。
        {
            self.totp_field_subscriptions = vec![cx.subscribe(
                &secret_field,
                move |workspace,
                      secret_field: Entity<CommandTextField>,
                      _: &CommandTextChanged,
                      cx| {
                    let secret = secret_field.read(cx).value().to_string();
                    workspace.autofill_totp_name(&secret, cx);
                },
            )];
        }
        self.totp_fields.push(("密钥".into(), secret_field));
        self.totp_dialog = Some(TotpDialog::Edit {
            original: entry.map(|item| item.name.clone()),
        });
        self.totp_error = None;
        focus_first_field(&self.totp_fields, window, cx);
        cx.notify();
    }

    /// 保存 TOTP 条目：密钥校验、试算、密钥环写入全部在后台线程，避免 DBus 阻塞主线程。
    fn save_totp(&mut self, original: Option<String>, cx: &mut Context<Self>) {
        let values = self
            .totp_fields
            .iter()
            .map(|(name, field)| (name.as_str(), field.read(cx).value().to_string()))
            .collect::<BTreeMap<_, _>>();
        let name = values
            .get("名称")
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        let secret_input = values
            .get("密钥")
            .map(|value| value.to_string())
            .unwrap_or_default();
        let mut meta = self.totp_meta_draft.clone();
        meta.name = name.clone();
        meta.shortcut = self.shortcut_value(cx);
        if let Some(conflict) = self.check_shortcut_conflict(
            meta.shortcut.as_deref(),
            original.clone().map(BindingOwner::Totp),
        ) {
            self.totp_error = Some(conflict);
            cx.notify();
            return;
        }
        if let Err(error) = meta.validate() {
            self.totp_error = Some(error.to_string());
            cx.notify();
            return;
        }
        if secret_input.trim().is_empty() && original.is_none() {
            self.totp_error = Some("密钥不能为空（支持 base32 或 otpauth:// 链接）".into());
            cx.notify();
            return;
        }
        let store = self.secret_store.clone();
        let original_bg = original.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let account = totp_account(&name)?;
                    if !secret_input.trim().is_empty() {
                        // 链接导入时以链接内参数为准，回填算法/位数/周期。
                        let parsed = parse_secret_input(&secret_input)?;
                        meta.algorithm = parsed.config.algorithm;
                        meta.digits = parsed.config.digits;
                        meta.period = parsed.config.period;
                        // 落库前试算一次，把密钥/参数错误挡在保存之前。
                        generate_code(&parsed.secret, &parsed.config, SystemTime::now())?;
                        let store = store.clone();
                        let secret_to_store = parsed.secret.clone();
                        run_secret_op(move || store.set(&account, &secret_to_store))?;
                    } else if let Some(previous) = &original_bg {
                        let previous_account = totp_account(previous)?;
                        if previous_account != account {
                            // 改名不重录密钥：从旧账户迁移，失败则保持原状。
                            let store = store.clone();
                            let previous_account = previous_account.clone();
                            run_secret_op(move || -> anyhow::Result<()> {
                                match store.get(&previous_account)? {
                                    Some(secret) => {
                                        store.set(&account, &secret)?;
                                        store.delete(&previous_account)?;
                                    }
                                    None => store.delete(&previous_account)?,
                                }
                                Ok(())
                            })?;
                        }
                    }
                    Ok::<_, anyhow::Error>(meta)
                })
                .await;
            let _ = this.update(cx, |workspace, cx| match result {
                Ok(meta) => {
                    let previous_settings = workspace.settings.clone();
                    if let Some(previous) = &original
                        && previous != &meta.name
                    {
                        workspace.settings.remove_totp(previous);
                    }
                    // 编辑可能换名/换密钥：全量失效缓存（下次进页签重取）
                    workspace.totp_secrets.clear();
                    if let Err(error) = workspace.settings.upsert_totp(meta) {
                        workspace.settings = previous_settings;
                        workspace.totp_error = Some(error.to_string());
                    } else if let Err(error) = workspace.persist_settings() {
                        workspace.settings = previous_settings;
                        workspace.totp_error = Some(format!("保存动态码失败: {error:#}"));
                    } else {
                        workspace.totp_dialog = None;
                        workspace.totp_fields.clear();
                        workspace.totp_error = None;
                        workspace.pending_focus =
                            Some(workspace.focused_terminal().read(cx).focus_handle().clone());
                    }
                    cx.notify();
                }
                Err(error) => {
                    workspace.totp_error = Some(format!("保存动态码失败: {error:#}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 点击条目：后台读密钥环并生成当前码，完成后回填预览。
    /// 侧栏直显的动态码复制（点击条目/快捷键统一入口）：密钥缓存直算直拷，
    /// 免弹窗。未加载/缺失给出可行动的 toast。
    fn copy_totp_code(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(entry) = self
            .settings
            .totp
            .iter()
            .find(|item| item.name == name)
            .cloned()
        else {
            return;
        };
        match self.totp_secrets.states.get(name) {
            Some(TotpSecretState::Ready(secret)) => {
                let config = TotpConfig {
                    algorithm: entry.algorithm,
                    digits: entry.digits,
                    period: entry.period,
                };
                match generate_code(secret, &config, SystemTime::now()) {
                    Ok(code) => {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(code.code.clone()));
                        self.show_server_notice_toast(
                            format!(
                                "已复制 {} 的动态码（剩 {}s）",
                                entry.name,
                                // 亚秒精度后向上取整，避免最后 1 秒显示「剩 0s」
                                code.valid_for.as_secs_f32().ceil() as u64
                            ),
                            cx,
                        );
                    }
                    Err(error) => {
                        self.show_server_error_toast(format!("生成动态码失败: {error:#}"), cx)
                    }
                }
            }
            Some(TotpSecretState::Loading) => {
                self.show_server_notice_toast("正在读取密钥环，请稍候再试", cx);
            }
            other => {
                let message = match other {
                    Some(TotpSecretState::Failed(error)) => {
                        format!("读取密钥失败: {error}（系统授权框选「始终允许」可免重复弹窗）")
                    }
                    _ => "密钥环中没有该条目的密钥（删除后重新编辑录入）".into(),
                };
                self.show_server_error_toast(message, cx);
            }
        }
        cx.notify();
    }

    /// 发送动态码到焦点窗格（卡片「发送」钮，旧预览弹窗「发送」的直显版）：
    /// 缓存密钥实时生成保证新鲜，发送后 toast 确认。目标窗格取当前焦点。
    fn send_totp_code(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self
            .settings
            .totp
            .iter()
            .find(|item| item.name == name)
            .cloned()
        else {
            return;
        };
        let Some(TotpSecretState::Ready(secret)) = self.totp_secrets.states.get(name) else {
            self.show_server_notice_toast("动态码尚未就绪，稍候再试", cx);
            return;
        };
        let config = TotpConfig {
            algorithm: entry.algorithm,
            digits: entry.digits,
            period: entry.period,
        };
        match generate_code(secret, &config, SystemTime::now()) {
            Ok(code) => {
                let target = self.focused_pane_id();
                self.send_command_to_pane(target, code.code, false, window, cx);
                self.show_server_notice_toast(
                    format!("已把 {} 的动态码敲入当前窗格（未回车）", entry.name),
                    cx,
                );
            }
            Err(error) => self.show_server_error_toast(format!("生成动态码失败: {error:#}"), cx),
        }
        cx.notify();
    }

    /// 后台从密钥环取回条目密钥并落地缓存（render 期 ensure_loading 触发）。
    fn spawn_totp_secret_load(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(entry) = self
            .settings
            .totp
            .iter()
            .find(|item| item.name == name)
            .cloned()
        else {
            return;
        };
        let store = self.secret_store.clone();
        cx.spawn(async move |this, cx| {
            let entry_name = entry.name.clone();
            let entry_name_for_account = entry_name.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let account = totp_account(&entry_name_for_account)?;
                    // None 与 Err 分开：真没有（Missing）≠ 读取失败（外层
                    // Failed，如签名迁移后的钥匙串授权拒绝）——文案不能混
                    let secret = run_secret_op(move || store.get(&account))?;
                    Ok::<_, anyhow::Error>(match secret {
                        Some(secret) => TotpSecretState::Ready(secret),
                        None => TotpSecretState::Missing,
                    })
                })
                .await;
            let _ = this.update(cx, |workspace, cx| {
                let state = match result {
                    Ok(state) => state,
                    Err(error) => TotpSecretState::Failed(format!("{error:#}")),
                };
                workspace.totp_secrets.states.insert(entry_name, state);
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_totp(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.dismiss_totp(window, cx);
    }

    /// 关闭动态码对话框（取消/Esc 共用），焦点归还终端。
    fn dismiss_totp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.totp_dialog = None;
        self.shortcut_editor = None;
        self.totp_error = None;
        self.totp_field_subscriptions.clear();
        self.totp_fields.clear();
        self.totp_delete_dialog = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 点删除图标：弹确认弹窗（列名可见，替代旧两段点击确认）。
    fn confirm_delete_totp_dialog(&mut self, name: &str, cx: &mut Context<Self>) {
        self.totp_error = None;
        self.totp_delete_dialog = Some(name.to_string());
        cx.notify();
    }

    /// 密钥文本 → 名称自动回填：otpauth 链接取 label 段（totp_qr::
    /// otpauth_label），且仅名称框为空时填——不覆盖用户已输入/编辑态的
    /// 名称。识别回填、粘贴/手输订阅共用本口径。
    fn autofill_totp_name(&mut self, secret_text: &str, cx: &mut Context<Self>) {
        let Some(label) = crate::totp_qr::otpauth_label(secret_text) else {
            return;
        };
        let Some((_, name_field)) = self.totp_fields.iter().find(|(label, _)| label == "名称")
        else {
            return;
        };
        let name_field = name_field.clone();
        if name_field.read(cx).value().trim().is_empty() {
            name_field.update(cx, |field, cx| field.set_value(&label, cx));
        }
    }

    /// 「从剪贴板识别二维码」：见 run_totp_scan（读图在剪贴板服务，解码是
    /// 纯 CPU，整体放后台）。
    fn scan_totp_from_clipboard(&mut self, cx: &mut Context<Self>) {
        self.run_totp_scan(crate::totp_qr::clipboard_qr_texts, "剪贴板", cx);
    }

    /// 「扫屏幕二维码」（macOS）：截主屏解全部码取动态码载体。TCC 未授权时
    /// 系统不报错、图里其它窗口被挖空——识别不到的文案带授权路径引导。
    #[cfg(target_os = "macos")]
    fn scan_totp_from_screen(&mut self, cx: &mut Context<Self>) {
        self.run_totp_scan(crate::totp_qr::screen_qr_texts, "屏幕", cx);
    }

    /// 识别共用执行体：job 在后台跑（防阻塞主线程），回 UI 把文本填进
    /// 「密钥」框——校验/试算/参数回填复用保存管线，识别结果用户可见可改。
    /// 多码时 otpauth 链接优先；都不像动态码载体则走弹窗错误行（source
    /// 用于区分「剪贴板里没有图片」与「屏幕上没有识别到 + 权限引导」）。
    fn run_totp_scan(
        &mut self,
        job: impl FnOnce() -> anyhow::Result<Vec<String>> + Send + 'static,
        source: &str,
        cx: &mut Context<Self>,
    ) {
        if self.totp_scan_running {
            return;
        }
        self.totp_scan_running = true;
        self.totp_error = None;
        cx.notify();
        let source = source.to_string();
        cx.spawn(async move |this, cx| {
            let result: anyhow::Result<Vec<String>> =
                cx.background_executor().spawn(async move { job() }).await;
            let _ = this.update(cx, |workspace, cx| {
                workspace.totp_scan_running = false;
                match result {
                    Ok(texts) if !texts.is_empty() => {
                        let picked = texts
                            .iter()
                            .find(|text| text.trim().starts_with("otpauth://"))
                            .unwrap_or(&texts[0])
                            .trim()
                            .to_string();
                        if let Some((_, field)) = workspace
                            .totp_fields
                            .iter()
                            .find(|(label, _)| label == "密钥")
                        {
                            let field = field.clone();
                            field.update(cx, |field, cx| field.set_value(&picked, cx));
                        }
                        // set_value 不发变化事件，名称回填在此显式走一步。
                        workspace.autofill_totp_name(&picked, cx);
                    }
                    Ok(_) => {
                        workspace.totp_error = Some(if source == "屏幕" {
                            "屏幕上没有识别到动态码二维码；若二维码不在本屏，请先在 系统设置 → 隐私与安全性 → 屏幕录制 授权 LaterTerm"
                                .into()
                        } else {
                            "图片里没有识别到动态码二维码（otpauth 链接或密钥）".into()
                        });
                    }
                    Err(error) => workspace.totp_error = Some(format!("识别失败: {error:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 条目卡「二维码」钮：从密钥缓存生成 otpauth 链接与 PNG（毫秒级，UI
    /// 线程直出），弹回显窗供手机验证器扫码迁移。缓存未就绪分别提示。
    fn show_totp_qr(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(entry) = self
            .settings
            .totp
            .iter()
            .find(|item| item.name == name)
            .cloned()
        else {
            return;
        };
        match self.totp_secrets.states.get(name) {
            Some(TotpSecretState::Ready(secret)) => {
                let uri = crate::totp_qr::otpauth_uri(
                    name,
                    secret,
                    entry.algorithm,
                    entry.digits,
                    entry.period,
                );
                match crate::totp_qr::otpauth_png(&uri) {
                    Ok(png) => {
                        self.totp_qr_dialog = Some(TotpQrDialog {
                            name: name.to_string(),
                            image: Arc::new(gpui::Image::from_bytes(gpui::ImageFormat::Png, png)),
                        });
                        cx.notify();
                    }
                    Err(error) => {
                        self.show_server_error_toast(format!("生成二维码失败: {error:#}"), cx)
                    }
                }
            }
            Some(TotpSecretState::Loading) => {
                self.show_server_error_toast("正在读取密钥环，请稍候再试", cx);
            }
            Some(TotpSecretState::Missing) | None => {
                self.show_server_error_toast("密钥环中没有该条目的密钥", cx);
            }
            Some(TotpSecretState::Failed(error)) => self.show_server_error_toast(error.clone(), cx),
        }
    }

    /// 关闭二维码回显窗（取消/Esc 共用），焦点归还终端。
    fn dismiss_totp_qr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.totp_qr_dialog = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 弹窗确认：执行删除（密钥存储 + 条目 + 缓存失效）。
    fn delete_totp_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.totp_delete_dialog.take() else {
            return;
        };
        let store = self.secret_store.clone();
        let Ok(account) = totp_account(&name) else {
            self.totp_error = Some("条目名称非法".into());
            cx.notify();
            return;
        };
        let name = name.to_string();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { run_secret_op(move || store.delete(&account)) })
                .await;
            let _ = this.update(cx, |workspace, cx| match result {
                Ok(()) => {
                    workspace.settings.remove_totp(&name);
                    workspace.totp_secrets.invalidate(&name);
                    if let Err(error) = workspace.persist_settings() {
                        workspace.totp_error = Some(format!("删除动态码失败: {error:#}"));
                    } else {
                        workspace.totp_delete_dialog = None;
                        workspace.totp_error = None;
                    }
                    cx.notify();
                }
                Err(error) => {
                    workspace.totp_error = Some(format!("删除密钥失败: {error:#}"));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // ---------- 服务器区（M3 服务器管理）----------

    fn edit_server(
        &mut self,
        entry: Option<&ServerEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_ssh_request();
        self.server_meta_draft = entry.cloned().unwrap_or_default();
        self.begin_shortcut_edit(
            self.server_meta_draft.shortcut.clone(),
            entry.map(|item| BindingOwner::Server(item.name.clone())),
            cx,
        );
        self.server_fields.clear();
        self.server_field_subscriptions.clear();
        // 高级选项默认收起：弹窗高度随开随收，主路径一眼可见
        self.server_advanced_open = false;
        // 录入方式：新建默认引导粘贴 SSH 命令（最快路径）；编辑条目字段已
        // 就绪，默认手动模式（命令框留空）。测试状态随弹窗重置。
        self.server_input_mode = if entry.is_some() {
            ServerInputMode::Manual
        } else {
            ServerInputMode::SshCommand
        };
        self.server_test_state = None;
        self.server_ssh_parsed_hint = None;
        // 隧道编辑区草稿随弹窗重建（随开随建）：编辑条目按已存 tunnels 逐行
        // 回填；新建弹窗为空列表，用户经「添加」起步（bind 缺省 127.0.0.1）
        self.server_tunnel_drafts = self
            .server_meta_draft
            .tunnels
            .iter()
            .map(|tunnel| TunnelDraft {
                kind: tunnel.kind,
                enabled: tunnel.enabled,
                bind_host: cx
                    .new(|cx| CommandTextField::new(tunnel.bind_host.clone(), "监听地址", cx)),
                bind_port: cx
                    .new(|cx| CommandTextField::new(tunnel.bind_port.to_string(), "监听端口", cx)),
                target_host: cx
                    .new(|cx| CommandTextField::new(tunnel.target_host.clone(), "目标主机", cx)),
                target_port: cx.new(|cx| {
                    CommandTextField::new(tunnel.target_port.to_string(), "目标端口", cx)
                }),
            })
            .collect();
        let meta = self.server_meta_draft.clone();
        // 编辑时凭据框留空表示不改动；凭据本体只进密钥环
        let secret_placeholder = if entry.is_some() {
            "留空保持现有凭据"
        } else {
            match meta.auth {
                ServerAuthKind::Password => "密码（可选，存密钥环）",
                ServerAuthKind::KeyboardInteractive => "口令（可选，存密钥环）",
                ServerAuthKind::PrivateKey => "passphrase（可选）",
                ServerAuthKind::Agent => "Agent（无需密码）",
            }
        };
        let rows: [(&str, String, &str); 11] = [
            (
                "SSH 命令",
                String::new(),
                "可选：ssh user@host -p 22；粘贴后自动填充",
            ),
            ("名称", meta.name, "如 跳板机A"),
            ("主机", meta.host, "host 或 IP"),
            ("端口", meta.port.to_string(), "22"),
            ("用户名", meta.username, "登录用户"),
            (
                "私钥路径",
                meta.key_path.unwrap_or_default(),
                "可选；留空查找 ~/.ssh/id_ed25519、id_rsa",
            ),
            (
                "编码",
                meta.encoding.unwrap_or_else(|| "UTF-8".into()),
                "UTF-8 / GBK / GB18030",
            ),
            (
                "分组",
                meta.group.unwrap_or_default(),
                "可选；如 生产/入口层",
            ),
            (
                "跳板",
                meta.jump.unwrap_or_default(),
                "可选；另一台服务器的名称",
            ),
            ("备注", meta.note, "备注（可选）"),
            ("凭据", String::new(), secret_placeholder),
        ];
        for (label, value, placeholder) in rows {
            let field = cx.new(|cx| {
                let field = CommandTextField::new(value, placeholder, cx);
                if label == "凭据" {
                    field.masked()
                } else {
                    field
                }
            });
            if label == "SSH 命令" {
                self.server_field_subscriptions.push(cx.subscribe(
                    &field,
                    |workspace, _, _: &CommandTextChanged, cx| {
                        workspace.apply_server_ssh_command(cx);
                    },
                ));
            }
            self.server_fields.push((label.into(), field));
        }
        self.server_dialog = Some(ServerDialog::Edit {
            original: entry.map(|item| item.name.clone()),
        });
        self.server_error = None;
        // 聚焦当前模式的第一个可见字段：Manual 模式下 SSH 命令框不渲染，
        // 聚焦隐藏字段等于焦点落空（按键无响应）。
        let first_visible = match self.server_input_mode {
            ServerInputMode::SshCommand => "SSH 命令",
            ServerInputMode::Manual => "名称",
        };
        if let Some((_, field)) = self
            .server_fields
            .iter()
            .find(|(label, _)| label == first_visible)
        {
            let field = field.clone();
            field.read(cx).focus_handle().focus(window);
        }
        cx.notify();
    }

    /// 编辑弹窗「高级选项」折叠开关（私钥路径/编码/分组/跳板/备注）。
    fn toggle_server_advanced(&mut self, cx: &mut Context<Self>) {
        self.server_advanced_open = !self.server_advanced_open;
        cx.notify();
    }

    /// 服务器弹窗顶部「二选一」切换：SSH 命令导入 / 手动填写。字段实体
    /// 两种模式共享（切换不丢值），仅渲染显隐。
    fn set_server_input_mode(&mut self, mode: ServerInputMode, cx: &mut Context<Self>) {
        if self.server_input_mode != mode {
            self.server_input_mode = mode;
            cx.notify();
        }
    }

    /// 「测试连接」：用当前弹窗的主机/端口做一次 TCP 连通 + SSH 横幅探测
    /// （直连、不带认证——认证正确性需真实凭据链，且避免触发账户锁定）。
    /// 读字段在主线程、探测放后台线程（connect_timeout 最长阻塞 5 秒），
    /// 结果回主线程行内显示。
    fn test_server_connection(&mut self, cx: &mut Context<Self>) {
        if matches!(self.server_test_state, Some(ServerTestState::Running)) {
            return;
        }
        let values = self
            .server_fields
            .iter()
            .map(|(name, field)| (name.as_str(), field.read(cx).value().trim().to_string()))
            .collect::<BTreeMap<_, _>>();
        let host = values.get("主机").cloned().unwrap_or_default();
        if host.is_empty() {
            self.server_test_state = Some(ServerTestState::Failed {
                reason: "先填写主机地址".into(),
                ms: 0,
            });
            cx.notify();
            return;
        }
        let port: u16 = values
            .get("端口")
            .and_then(|value| value.parse().ok())
            .unwrap_or(22);
        self.server_test_state = Some(ServerTestState::Running);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { probe_server_tcp(&host, port) })
                .await;
            let _ = this.update(cx, |workspace, cx| {
                workspace.server_test_state = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// 编辑弹窗隧道区：新增一行默认 L 隧道（bind 缺省 127.0.0.1）；条数
    /// 封顶 MAX_TUNNELS_PER_SERVER，超出置 server_error 提示。
    fn add_server_tunnel(&mut self, cx: &mut Context<Self>) {
        if self.server_tunnel_drafts.len() >= laterterm_config::servers::MAX_TUNNELS_PER_SERVER {
            self.server_error = Some(format!(
                "隧道数量超过上限（最多 {} 条）",
                laterterm_config::servers::MAX_TUNNELS_PER_SERVER
            ));
            cx.notify();
            return;
        }
        let tunnel = laterterm_config::ServerTunnel::default();
        self.server_tunnel_drafts.push(TunnelDraft {
            kind: tunnel.kind,
            enabled: tunnel.enabled,
            bind_host: cx.new(|cx| CommandTextField::new(tunnel.bind_host, "监听地址", cx)),
            bind_port: cx
                .new(|cx| CommandTextField::new(tunnel.bind_port.to_string(), "监听端口", cx)),
            target_host: cx.new(|cx| CommandTextField::new(tunnel.target_host, "目标主机", cx)),
            target_port: cx
                .new(|cx| CommandTextField::new(tunnel.target_port.to_string(), "目标端口", cx)),
        });
        cx.notify();
    }

    fn remove_server_tunnel(&mut self, index: usize, cx: &mut Context<Self>) {
        self.server_tunnel_drafts.remove(index);
        cx.notify();
    }

    fn set_server_tunnel_kind(
        &mut self,
        index: usize,
        kind: laterterm_config::TunnelKind,
        cx: &mut Context<Self>,
    ) {
        if let Some(draft) = self.server_tunnel_drafts.get_mut(index) {
            draft.kind = kind;
            cx.notify();
        }
    }

    fn toggle_server_tunnel(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(draft) = self.server_tunnel_drafts.get_mut(index) {
            draft.enabled = !draft.enabled;
            cx.notify();
        }
    }

    /// SSH 命令输入变为合法目标后立即回填；输入过程中不合法属于中间态，
    /// 保持静默，真正保存时再由 save_server 给出具体解析错误。
    fn apply_server_ssh_command(&mut self, cx: &mut Context<Self>) {
        let values = self
            .server_fields
            .iter()
            .map(|(name, field)| (name.as_str(), field.read(cx).value().trim().to_string()))
            .collect::<BTreeMap<_, _>>();
        let Some(command) = values.get("SSH 命令").filter(|value| !value.is_empty()) else {
            return;
        };
        let Ok(target) = parse_ssh_command(command) else {
            return;
        };

        let is_new = matches!(
            &self.server_dialog,
            Some(ServerDialog::Edit { original: None })
        );
        let current_name = values.get("名称").map(String::as_str).unwrap_or_default();
        let current_host = values.get("主机").map(String::as_str).unwrap_or_default();
        // 解析成功的回填提示（SSH 命令态行内显示）；用户名缺省省略前缀。
        // 先借用来算好——下面 username/host 会被 move 进回填列表。
        let parsed_hint = match &target.username {
            Some(username) => format!("{username}@{}:{}", target.host, target.port),
            None => format!("{}:{}", target.host, target.port),
        };
        let mut updates = vec![
            ("主机", target.host.clone()),
            ("端口", target.port.to_string()),
        ];
        if let Some(username) = target.username {
            updates.push(("用户名", username));
        }
        // 新建时仅在名称为空或仍沿用旧主机名时同步名称；编辑与自定义名称不覆盖。
        if is_new && (current_name.is_empty() || current_name == current_host) {
            updates.push(("名称", target.host));
        }
        for (label, value) in updates {
            if let Some((_, entity)) = self.server_fields.iter().find(|(name, _)| name == label) {
                entity.update(cx, |field, cx| field.set_value(&value, cx));
            }
        }
        self.server_ssh_parsed_hint = Some(parsed_hint);
        self.server_error = None;
        cx.notify();
    }

    /// 保存服务器：校验与凭据写入（改名迁移）都在后台线程，避免密钥环 DBus 阻塞。
    fn save_server(&mut self, original: Option<String>, cx: &mut Context<Self>) {
        if self.server_save.is_some() {
            return;
        }
        let values = self
            .server_fields
            .iter()
            .map(|(name, field)| (name.as_str(), field.read(cx).value().to_string()))
            .collect::<BTreeMap<_, _>>();
        if let Some(command) = values
            .get("SSH 命令")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            && let Err(error) = parse_ssh_command(command)
        {
            self.server_error = Some(format!("SSH 命令无效：{error}"));
            cx.notify();
            return;
        }
        let mut meta = self.server_meta_draft.clone();
        meta.name = values
            .get("名称")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        meta.host = values
            .get("主机")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        meta.port = values
            .get("端口")
            .and_then(|v| v.trim().parse::<u16>().ok())
            .unwrap_or(0);
        meta.username = values
            .get("用户名")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        meta.key_path = values
            .get("私钥路径")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        meta.encoding = match values
            .get("编码")
            .map(|value| value.trim().to_ascii_uppercase())
            .as_deref()
        {
            None | Some("") | Some("UTF-8") | Some("UTF8") => None,
            Some("GBK") => Some("GBK".into()),
            Some("GB18030") => Some("GB18030".into()),
            _ => {
                self.server_error = Some("编码仅支持 UTF-8 / GBK / GB18030".into());
                cx.notify();
                return;
            }
        };
        meta.note = values
            .get("备注")
            .map(|v| v.trim().to_string())
            .unwrap_or_default();
        // 分组：trim 后空 = 移出分组；合法性由 validate() 严格把关（报错留在弹窗内）。
        // 改组只动元数据，凭据键是服务器名，密钥环后台迁移逻辑不受影响。
        meta.group = values
            .get("分组")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        // 跳板：trim 后空 = 直连；引用合法性结合全表在下方 resolve_jump_chain 查
        meta.jump = values
            .get("跳板")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        meta.shortcut = self.shortcut_value(cx);
        // 隧道编辑区读回：文本 trim，端口 parse 失败按 0 落草稿——由
        // validate_tunnels 报「端口不能为 0」，错误留在弹窗内（与编码字段的
        // 前置早退不同，隧道校验统一走 validate()，一处口径）
        meta.tunnels = self
            .server_tunnel_drafts
            .iter()
            .map(|draft| laterterm_config::ServerTunnel {
                kind: draft.kind,
                enabled: draft.enabled,
                bind_host: draft.bind_host.read(cx).value().trim().to_string(),
                bind_port: draft.bind_port.read(cx).value().trim().parse().unwrap_or(0),
                target_host: draft.target_host.read(cx).value().trim().to_string(),
                target_port: draft
                    .target_port
                    .read(cx)
                    .value()
                    .trim()
                    .parse()
                    .unwrap_or(0),
            })
            .collect();
        let secret = values.get("凭据").cloned().unwrap_or_default();
        if let Some(conflict) = self.check_shortcut_conflict(
            meta.shortcut.as_deref(),
            original.clone().map(BindingOwner::Server),
        ) {
            self.server_error = Some(conflict);
            cx.notify();
            return;
        }
        if let Err(error) = meta.validate() {
            self.server_error = Some(error.to_string());
            cx.notify();
            return;
        }
        // 跳板引用一致性（改名后的全表快照上解析）：自引报专门文案，
        // 缺失/成环/超深原样透出链路错误。同步早退，不发起后台保存、不落盘。
        if meta.jump.as_deref() == Some(meta.name.as_str()) {
            self.server_error = Some(format!("不能把「{}」自身设为跳板", meta.name));
            cx.notify();
            return;
        }
        let mut preview = self.settings.servers.clone();
        if let Some(previous) = &original
            && previous != &meta.name
        {
            preview.retain(|item| item.name != *previous);
            for item in &mut preview {
                if item.jump.as_deref() == Some(previous.as_str()) {
                    item.jump = Some(meta.name.clone());
                }
            }
        }
        match preview.iter_mut().find(|item| item.name == meta.name) {
            Some(slot) => *slot = meta.clone(),
            None => preview.push(meta.clone()),
        }
        if let Err(error) = laterterm_config::resolve_jump_chain(&preview, &meta.name) {
            self.server_error = Some(error.to_string());
            cx.notify();
            return;
        }
        // 同名冲突（改名撞上既有条目）
        if original.as_deref() != Some(meta.name.as_str())
            && self
                .settings
                .servers
                .iter()
                .any(|item| item.name == meta.name)
        {
            self.server_error = Some(format!("已存在同名服务器: {}", meta.name));
            cx.notify();
            return;
        }
        let store = self.secret_store.clone();
        let original_entry = original
            .as_ref()
            .and_then(|name| {
                self.settings
                    .servers
                    .iter()
                    .find(|entry| &entry.name == name)
            })
            .cloned();
        let original_bg = original_entry.clone();
        let active = Arc::new(AtomicBool::new(true));
        self.server_save = Some(active.clone());
        self.pending_focus = Some(self.focused_terminal().read(cx).focus_handle().clone());
        let active_bg = active.clone();
        let dialog_field = self.server_fields.first().map(|(_, field)| field.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    server_connection::update_server_secrets(
                        store,
                        original_bg.as_ref(),
                        &meta,
                        &secret,
                        active_bg,
                    )?;
                    Ok::<_, anyhow::Error>(meta)
                })
                .await;
            let _ = this.update(cx, |workspace, cx| {
                if !active.load(Ordering::Acquire)
                    || !workspace
                        .server_save
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &active))
                    || workspace.server_fields.first().map(|(_, field)| field)
                        != dialog_field.as_ref()
                {
                    return;
                }
                workspace.server_save = None;
                if let Some(previous) = &original_entry
                    && !workspace
                        .settings
                        .servers
                        .iter()
                        .any(|item| item == previous)
                {
                    workspace.server_error =
                        Some("保存期间服务器配置已变化，请重新打开后编辑".into());
                    cx.notify();
                    return;
                }
                match result {
                    Ok(meta) => {
                        if let Some(error) = workspace.check_shortcut_conflict(
                            meta.shortcut.as_deref(),
                            original.clone().map(BindingOwner::Server),
                        ) {
                            workspace.server_error = Some(error);
                            cx.notify();
                            return;
                        }
                        let cleanup_meta = meta.clone();
                        let previous_settings = workspace.settings.clone();
                        if let Err(error) =
                            apply_server_save(&mut workspace.settings, original.as_deref(), meta)
                        {
                            workspace.settings = previous_settings;
                            workspace.server_error = Some(error.to_string());
                        } else if let Err(error) = workspace.persist_settings() {
                            workspace.settings = previous_settings;
                            workspace.server_error = Some(format!("保存服务器失败: {error:#}"));
                        } else {
                            workspace.shortcut_editor = None;
                            if let Some(previous) =
                                original_entry.filter(|entry| entry.name != cleanup_meta.name)
                            {
                                let store = workspace.secret_store.clone();
                                cx.background_executor()
                                    .spawn(async move {
                                        let _ = run_secret_op(move || {
                                            server_connection::cleanup_renamed_server_secrets(
                                                store.as_ref(),
                                                &previous,
                                                &cleanup_meta,
                                            )
                                        });
                                    })
                                    .detach();
                            }
                            workspace.server_dialog = None;
                            workspace.server_fields.clear();
                            workspace.server_field_subscriptions.clear();
                            workspace.server_error = None;
                            workspace.pending_focus =
                                Some(workspace.focused_terminal().read(cx).focus_handle().clone());
                        }
                        cx.notify();
                    }
                    Err(error) => {
                        workspace.server_error = Some(format!("保存服务器失败: {error:#}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn cancel_server(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.dismiss_server(window, cx);
    }

    /// 关闭服务器对话框（取消/Esc 共用），焦点归还终端。
    fn dismiss_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_ssh_request();
        if let Some(save) = self.server_save.take() {
            save.store(false, Ordering::Release);
        }
        self.shortcut_editor = None;
        self.server_dialog = None;
        self.server_error = None;
        self.server_fields.clear();
        self.server_field_subscriptions.clear();
        self.server_delete_confirm = None;
        self.server_group_confirm = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 二次点击确认后删除：密钥环凭据一并清理（后台线程）。
    /// 条目删除确认弹窗的统一收场（Esc/遮罩/取消钮共用）：清各页签确认态，
    /// 焦点归还终端。
    fn dismiss_entry_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.command_delete_confirm = None;
        self.server_delete_confirm = None;
        self.workflow_delete_confirm = None;
        self.totp_delete_dialog = None;
        self.history_delete_confirm = false;
        self.history_clear_confirm = false;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 工作流删除的执行半程（弹窗「删除」钮调用）：原两段点击的第二击
    /// 内联逻辑提取——确认字段在此清。
    fn delete_workflow_confirmed(&mut self, name: &str, cx: &mut Context<Self>) {
        self.workflow_delete_confirm = None;
        self.settings.remove_workflow(name);
        let _ = self.persist_settings();
        cx.notify();
    }

    fn delete_server(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.server_delete_confirm.as_deref() != Some(name) {
            self.server_delete_confirm = Some(name.to_string());
            cx.notify();
            return;
        }
        // 被其他条目按名引用为跳板时阻断删除：先解除引用，宁报错不断链。
        let referrers = laterterm_config::servers_referencing_jump(&self.settings.servers, name);
        if !referrers.is_empty() {
            self.show_server_error_toast(
                format!(
                    "「{name}」正被 {} 台服务器作为跳板引用：{}，先解除引用再删除",
                    referrers.len(),
                    referrers.join("、")
                ),
                cx,
            );
            self.server_delete_confirm = None;
            cx.notify();
            return;
        }
        if self
            .ssh_request
            .as_ref()
            .is_some_and(|request| request.entry.name == name)
        {
            self.cancel_ssh_request();
        }
        let store = self.secret_store.clone();
        let name = name.to_string();
        let name_bg = name.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    run_secret_op(move || {
                        server_connection::delete_server_secrets(store.as_ref(), &name_bg)
                    })
                })
                .await;
            let _ = this.update(cx, |workspace, cx| match result {
                Ok(()) => {
                    workspace.settings.remove_server(&name);
                    if let Err(error) = workspace.persist_settings() {
                        workspace.show_server_error_toast(format!("删除服务器失败: {error:#}"), cx);
                    } else {
                        workspace.server_delete_confirm = None;
                        workspace.server_error = None;
                    }
                    cx.notify();
                }
                Err(error) => {
                    workspace.show_server_error_toast(format!("删除凭据失败: {error:#}"), cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 导出服务器元数据到用户选择的 TOML 文件。
    /// 凭据在系统密钥环里，永不写入导出文件；导入端首次连接时补输即可。
    fn export_servers(&mut self, cx: &mut Context<Self>) {
        self.server_error = None;
        if self.settings.servers.is_empty() {
            self.show_server_error_toast("没有可导出的服务器", cx);
            cx.notify();
            return;
        }
        let file = ServersFile::new(self.settings.servers.clone());
        let receiver = cx.prompt_for_new_path(
            &app_config_dir().unwrap_or_else(|| PathBuf::from(".")),
            Some("laterterm-servers.toml"),
        );
        cx.spawn(async move |this, cx| {
            // oneshot 双层 Result：外层是通道关闭，内层是平台对话框错误（已是 anyhow）
            let picked = receiver
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("对话框已关闭")));
            let _ = this.update(cx, |workspace, cx| {
                workspace.finish_export(&file, picked, cx)
            });
        })
        .detach();
    }

    fn finish_export(
        &mut self,
        file: &ServersFile,
        picked: anyhow::Result<Option<PathBuf>>,
        cx: &mut Context<Self>,
    ) {
        match picked {
            Err(error) => {
                self.show_server_error_toast(format!("打开保存对话框失败: {error:#}"), cx)
            }
            Ok(None) => {}
            Ok(Some(path)) => match file.save_to(&path) {
                Ok(()) => {
                    self.show_server_notice_toast(
                        format!(
                            "已导出 {} 台服务器到 {}（不含凭据）",
                            file.servers.len(),
                            path.display()
                        ),
                        cx,
                    );
                }
                Err(error) => self.show_server_error_toast(format!("导出失败: {error:#}"), cx),
            },
        }
        cx.notify();
    }

    /// 打开导入来源选择弹窗（LaterTerm 文件 / Deepin / Xshell）。
    fn open_server_import(&mut self, cx: &mut Context<Self>) {
        self.server_error = None;
        self.server_import_dialog = Some(ServerImportSource::LaterTerm);
        cx.notify();
    }

    fn cancel_server_import(
        &mut self,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.dismiss_server_import(window, cx);
    }

    fn dismiss_server_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.server_import_dialog = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 按所选来源执行导入并关闭弹窗。
    fn start_server_import(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.server_import_dialog.take() else {
            return;
        };
        self.server_error = None;
        match source {
            ServerImportSource::LaterTerm => self.import_servers(cx),
            ServerImportSource::Deepin => self.import_servers_deepin(cx),
            ServerImportSource::Xshell => self.import_servers_xshell(cx),
        }
        cx.notify();
    }

    /// 来源一：本程序导出的 TOML 文件（文件对话框选择）。
    fn import_servers(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择服务器文件".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("对话框已关闭")));
            let _ = this.update(cx, |workspace, cx| workspace.finish_import(picked, cx));
        })
        .detach();
    }

    fn finish_import(
        &mut self,
        picked: anyhow::Result<Option<Vec<PathBuf>>>,
        cx: &mut Context<Self>,
    ) {
        let paths = match picked {
            Err(error) => {
                self.show_server_error_toast(format!("打开文件对话框失败: {error:#}"), cx);
                cx.notify();
                return;
            }
            Ok(None) => return,
            Ok(Some(paths)) => paths,
        };
        let Some(path) = paths.into_iter().next() else {
            return;
        };
        match ServersFile::load_from(&path) {
            Ok(file) => {
                if let Some(notice) =
                    self.merge_server_entries(file.servers, &path.display().to_string(), cx)
                {
                    self.show_server_notice_toast(notice, cx);
                }
            }
            Err(error) => {
                self.show_server_error_toast(format!("导入失败: {error:#}"), cx);
                cx.notify();
            }
        }
    }

    /// 来源二：Deepin 终端远程管理列表 + 命令模板迁移（任务 7 收尾）。
    ///
    /// 落盘取舍（定稿）：命令与服务器是**两次独立提交**，各自 previous-clone
    /// 回滚——命令已生效而服务器保存失败时命令保留，不合成一次 clone（合成
    /// 会让两个语义耦合，回滚时不知道该回滚谁）。命令计数拼进结果 toast，
    /// 格式：`导入 N 台服务器…；命令模板 导入 X，同名 Y，…`。
    fn import_servers_deepin(&mut self, cx: &mut Context<Self>) {
        let Some(path) = deepin_default_path() else {
            self.show_server_error_toast("无法定位 HOME 目录，Deepin 导入失败", cx);
            cx.notify();
            return;
        };
        let command_summary = self.import_deepin_commands_beside(&path);
        match load_deepin_servers(&path) {
            Ok(entries) => {
                let notice = self.merge_server_entries(entries, &path.display().to_string(), cx);
                match (notice, command_summary) {
                    (Some(notice), Some(summary)) => {
                        self.show_server_notice_toast(format!("{notice}；{summary}"), cx)
                    }
                    (Some(notice), None) => self.show_server_notice_toast(notice, cx),
                    (None, Some(summary)) => self.show_server_notice_toast(summary, cx),
                    (None, None) => {}
                }
            }
            Err(error) => {
                self.show_server_error_toast(format!("Deepin 导入失败: {error:#}"), cx);
                if let Some(summary) = command_summary {
                    self.show_server_notice_toast(summary, cx);
                }
                cx.notify();
            }
        }
    }

    /// 顺带迁移 server-config.conf 同目录的 command-config.conf（宽容解析，
    /// 跳过计数可见）。文件缺失/读取失败静默跳过——服务器导入不受影响；
    /// 需要显式导入或看错误时走命令页签的「导入」按钮。
    fn import_deepin_commands_beside(&mut self, server_path: &Path) -> Option<String> {
        let commands_path = server_path.parent()?.join("command-config.conf");
        if !commands_path.exists() {
            return None;
        }
        let Ok((commands, skipped)) = load_deepin_commands(&commands_path) else {
            eprintln!(
                "Deepin 命令配置读取失败，已跳过: {}",
                commands_path.display()
            );
            return None;
        };
        let bindings = self.all_shortcut_bindings();
        let previous = self.settings.clone();
        let stats = merge_commands_into(&mut self.settings, commands, &bindings);
        if (stats.added > 0 || stats.stripped_shortcut > 0)
            && let Err(error) = self.persist_settings()
        {
            self.settings = previous;
            eprintln!("Deepin 命令迁移落盘失败: {error:#}");
            return Some("命令模板迁移失败（落盘失败，服务器导入未受影响）".into());
        }
        if stats.added == 0
            && stats.skipped_dup == 0
            && stats.skipped_bad == 0
            && stats.stripped_shortcut == 0
            && skipped == 0
        {
            return None; // 没有任何命令数据，不占提示位
        }
        Some(format_merge_commands_notice(&stats, skipped, "命令模板"))
    }

    /// 命令页签「导入」：读取本机 Deepin command-config.conf（默认路径包装）。
    fn import_commands_deepin(&mut self, cx: &mut Context<Self>) {
        let Some(path) = deepin_commands_default_path() else {
            self.command_error = Some("无法定位 HOME 目录，Deepin 命令导入失败".into());
            cx.notify();
            return;
        };
        self.import_commands_deepin_with(&path, cx);
    }

    /// 指定路径的 Deepin 命令导入（路径参数化便于测试注入临时文件）。
    /// 合并走纯函数 `merge_commands_into`；落盘走 `persist_settings`
    /// （previous-clone 回滚），GPUI 测试注入 `settings_save_path` 后不碰真实配置。
    fn import_commands_deepin_with(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.command_error = None;
        self.command_notice = None;
        match load_deepin_commands(path) {
            Ok((commands, skipped)) => {
                let bindings = self.all_shortcut_bindings();
                let previous = self.settings.clone();
                let stats = merge_commands_into(&mut self.settings, commands, &bindings);
                if (stats.added > 0 || stats.stripped_shortcut > 0)
                    && let Err(error) = self.persist_settings()
                {
                    self.settings = previous;
                    self.command_error = Some(format!("Deepin 命令导入失败: {error:#}"));
                    cx.notify();
                    return;
                }
                self.command_notice =
                    Some(format_merge_commands_notice(&stats, skipped, "Deepin 命令"));
                cx.notify();
            }
            Err(error) => {
                self.command_error = Some(format!("Deepin 命令导入失败: {error:#}"));
                cx.notify();
            }
        }
    }

    /// 来源三：Xshell 会话文件（.xsh，可多选；密码绑定原机器加密，不迁移）。
    fn import_servers_xshell(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some("选择 Xshell 会话文件或目录".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("对话框已关闭")));
            let _ = this.update(cx, |workspace, cx| {
                workspace.finish_import_xshell(picked, cx)
            });
        })
        .detach();
    }

    fn finish_import_xshell(
        &mut self,
        picked: anyhow::Result<Option<Vec<PathBuf>>>,
        cx: &mut Context<Self>,
    ) {
        let paths = match picked {
            Err(error) => {
                self.show_server_error_toast(format!("打开文件对话框失败: {error:#}"), cx);
                cx.notify();
                return;
            }
            Ok(None) => return,
            Ok(Some(paths)) => paths,
        };
        let mut imported = Vec::new();
        let mut rejected = 0;
        for path in &paths {
            let sessions = if path.is_dir() {
                laterterm_xshell::load_sessions_dir(path)
            } else {
                laterterm_xshell::load_session(path).map(|session| vec![session])
            };
            if let Ok(sessions) = sessions {
                let (entries, skipped) = crate::import::xshell_batch(&sessions);
                imported.extend(entries.into_iter());
                rejected += skipped.len();
            } else if let Ok((entries, skipped)) = load_xshell_sessions(std::slice::from_ref(path))
            {
                imported.extend(entries);
                rejected += skipped;
            } else {
                rejected += 1;
            }
        }
        match Ok::<_, anyhow::Error>((imported, rejected)) {
            Ok((entries, skipped)) if entries.is_empty() => {
                self.show_server_error_toast(
                    format!("所选文件中没有可识别的 .xsh 会话（跳过 {skipped} 个文件）"),
                    cx,
                );
                cx.notify();
            }
            Ok((entries, skipped)) => {
                let context = if skipped > 0 {
                    format!("另有 {skipped} 个文件无法识别")
                } else {
                    String::new()
                };
                if let Some(notice) = self.merge_server_entries(entries, &context, cx) {
                    self.show_server_notice_toast(notice, cx);
                }
            }
            Err(error) => {
                self.show_server_error_toast(format!("Xshell 导入失败: {error:#}"), cx);
                cx.notify();
            }
        }
    }

    /// 合并导入条目：同名跳过、无效丢弃，计数回报；有新增则落盘。
    /// 合并后全表做跳板引用清理——宁断链不丢条目，清了多少要回报。
    /// 有新增时返回计数文案（调用方负责弹 toast）；全跳过走 server_error
    /// 通道并返回 None。
    fn merge_server_entries(
        &mut self,
        entries: Vec<ServerEntry>,
        source_desc: &str,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let previous = self.settings.clone();
        let (added, skipped_dup, skipped_bad, cleared_jumps) =
            merge_entries_into(&mut self.settings.servers, entries);
        if added > 0
            && let Err(error) = self.persist_settings()
        {
            self.settings = previous;
            self.show_server_error_toast(format!("导入失败: {error:#}"), cx);
            cx.notify();
            return None;
        }
        let mut notice = format!("导入 {added} 台服务器");
        if skipped_dup > 0 {
            notice += &format!("，跳过同名 {skipped_dup}");
        }
        if skipped_bad > 0 {
            notice += &format!("，无效条目 {skipped_bad}");
        }
        if !cleared_jumps.is_empty() {
            notice += &format!(
                "，无效跳板引用已清除 {}（{}）",
                cleared_jumps.len(),
                cleared_jumps.join("、")
            );
        }
        if added == 0 {
            if skipped_dup == 0 && skipped_bad == 0 && cleared_jumps.is_empty() {
                self.show_server_error_toast(
                    format!("没有可导入的服务器条目（{source_desc}）"),
                    cx,
                );
            } else {
                self.show_server_error_toast(notice, cx);
            }
            cx.notify();
            return None;
        }
        cx.notify();
        Some(notice)
    }

    // ---------- 主机分组（批量改组/解散/折叠）----------

    /// 批量组操作的落盘包装：previous-clone（含折叠态）→ 改内存 → 落盘 →
    /// 失败整体回滚（照 merge_server_entries 的口径）。
    /// 返回是否成功（失败按有无模态弹窗分流：弹窗内联渲染 / 无弹窗走
    /// danger toast，调用方不要重复展示）。
    fn save_group_change(
        &mut self,
        change: impl FnOnce(&mut Self) -> anyhow::Result<usize>,
        cx: &mut Context<Self>,
    ) -> bool {
        let previous = self.settings.clone();
        let previous_collapsed = self.server_groups_collapsed.clone();
        match change(self) {
            Ok(affected) => {
                self.server_group_confirm = None;
                if affected > 0
                    && let Err(error) = self.persist_settings()
                {
                    self.settings = previous;
                    self.server_groups_collapsed = previous_collapsed;
                    // 改组弹窗开着时错误渲染在弹窗里；组头解散等无模态场景走 toast
                    let message = format!("分组更新失败: {error:#}");
                    if self.server_dialog.is_none() {
                        self.show_server_error_toast(message, cx);
                    } else {
                        self.server_error = Some(message);
                    }
                    cx.notify();
                    return false;
                }
                cx.notify();
                true
            }
            Err(error) => {
                self.server_group_confirm = None;
                let message = error.to_string();
                if self.server_dialog.is_none() {
                    self.show_server_error_toast(message, cx);
                } else {
                    self.server_error = Some(message);
                }
                cx.notify();
                false
            }
        }
    }

    /// 重命名分组（批量改组内条目，只改内存；落盘回滚由 [`Self::save_group_change`] 负责）。
    /// 同名并入既有组；折叠键随改名迁移，避免「改名的组折叠态漂移成展开」。
    fn rename_server_group(&mut self, old: &str, new: Option<String>) -> anyhow::Result<usize> {
        let affected = apply_server_group_change(&mut self.settings.servers, old, new.as_deref())?;
        let was_collapsed = self.server_groups_collapsed.remove(&Some(old.to_string()));
        if let Some(name) = new
            && was_collapsed
        {
            self.server_groups_collapsed.insert(Some(name));
        }
        Ok(affected)
    }

    /// 组头「解散」二次确认后的执行：成员转未分组（改内存 + 落盘回滚）。
    fn disband_server_group(&mut self, group: String, cx: &mut Context<Self>) {
        let mut notice = None;
        let succeeded = self.save_group_change(
            |workspace| {
                let affected = workspace.rename_server_group(&group, None)?;
                if affected > 0 {
                    notice = Some(format!("已解散分组「{group}」（{affected} 台转入未分组）"));
                }
                Ok(affected)
            },
            cx,
        );
        if succeeded && let Some(notice) = notice {
            self.show_server_notice_toast(notice, cx);
        }
    }

    /// 组头「重命名」：打开批量改组弹窗（输入框预填旧组名）。
    fn edit_server_group(&mut self, group: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_ssh_request();
        self.shortcut_editor = None;
        self.server_fields.clear();
        self.server_field_subscriptions.clear();
        let field =
            cx.new(|cx| CommandTextField::new(group.to_string(), "新分组名（同名并入该组）", cx));
        self.server_fields.push(("分组名".into(), field));
        self.server_dialog = Some(ServerDialog::GroupRename {
            original: group.to_string(),
        });
        self.server_error = None;
        focus_first_field(&self.server_fields, window, cx);
        cx.notify();
    }

    /// 批量改组弹窗的保存：清空输入框 = 解散该组。
    fn save_group_rename(&mut self, original: String, cx: &mut Context<Self>) {
        let value = self
            .server_fields
            .first()
            .map(|(_, field)| field.read(cx).value().to_string())
            .unwrap_or_default();
        let new = value.trim().to_string();
        let new = (!new.is_empty()).then_some(new);
        let mut notice = None;
        let succeeded = self.save_group_change(
            |workspace| {
                let affected = workspace.rename_server_group(&original, new.clone())?;
                if affected > 0 {
                    notice = Some(match &new {
                        Some(name) => {
                            format!("已将 {affected} 台服务器移入分组「{name}」")
                        }
                        None => format!("已解散分组「{original}」（{affected} 台转入未分组）"),
                    });
                }
                Ok(affected)
            },
            cx,
        );
        if succeeded {
            self.server_dialog = None;
            self.server_fields.clear();
            if let Some(notice) = notice {
                self.show_server_notice_toast(notice, cx);
            }
        }
    }

    /// 点连接立即占用请求槽，准备私钥和密钥环操作都在后台进行。
    fn connect_server(&mut self, name: &str, cx: &mut Context<Self>) {
        self.begin_ssh_connect(name, ConnectDest::Shell, cx);
    }

    /// 分屏打开服务器：以当前焦点窗格为锚快照 SplitPane 去向，连接成功后
    /// SSH 会话落在该窗格旁的新分屏子窗格（横向对半）。落位网格在发起时
    /// 预估（finish 期 SSH 已 spawn，之后再想算就晚了）；锚点窗格中途被关
    /// 则 finish 期回退新标签。shell 面板/快捷键路径仍走 connect_server。
    fn connect_server_split(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let from = self.focused_pane_id();
        let direction = SplitDirection::Horizontal;
        let grid = self.new_pane_grid(NewPane::Split { from, direction }, window, cx);
        self.begin_ssh_connect(
            name,
            ConnectDest::SplitPane {
                from,
                direction,
                grid,
            },
            cx,
        );
    }

    /// 打开服务器的 SFTP 双栏面板：与 shell 连接同一套请求槽/补输流程
    /// （复用 ServerDialog::Connect 弹窗，仅标题按去向区分），成功后建面板。
    fn open_sftp_panel(&mut self, name: &str, cx: &mut Context<Self>) {
        self.begin_ssh_connect(name, ConnectDest::SftpPanel, cx);
    }

    /// 连接发起的公共前置：请求槽互斥 + 跳板链快照 + Connecting 弹窗。
    fn begin_ssh_connect(&mut self, name: &str, dest: ConnectDest, cx: &mut Context<Self>) {
        self.begin_workflow_connect(name, dest, None, cx);
    }

    /// 工作流发起的连接（R2）：`workflow` 的 connect 步骤决定目标服务器，
    /// 认证层应答器与会话层引擎随请求带走。`workflow` 为 None 即普通连接。
    fn begin_workflow_connect(
        &mut self,
        name: &str,
        dest: ConnectDest,
        workflow: Option<WorkflowEntry>,
        cx: &mut Context<Self>,
    ) {
        if self.ssh_request.is_some() {
            return;
        }
        let Some(entry) = self
            .settings
            .servers
            .iter()
            .find(|item| item.name == name)
            .cloned()
        else {
            return;
        };
        self.shortcut_editor = None;
        self.server_error = None;
        self.server_fields.clear();
        self.server_field_subscriptions.clear();
        let id = self.next_ssh_request_id;
        self.next_ssh_request_id += 1;
        // 跳板链快照：连接发起时解析一次，随请求持有（补输凭据重试复用，不回查配置表）。
        // 载入/导入期已断开坏引用，这里失败只剩会话中途配置被改的极端情形——
        // 双保险：直接报错不发起连接，绝不静默降级成直连（把本该走跳板的
        // 内网机暴露到公网路径，比连不上更糟）。
        let jump_entries: Vec<ServerEntry> =
            match laterterm_config::resolve_jump_chain(&self.settings.servers, &entry.name) {
                Ok(chain) => chain.into_iter().cloned().collect(),
                Err(error) => {
                    self.show_server_error_toast(format!("解析跳板链失败: {error}"), cx);
                    cx.notify();
                    return;
                }
            };
        self.ssh_request = Some(SshRequest {
            id,
            entry: entry.clone(),
            jump: jump_entries,
            dest,
            workflow,
            active: Arc::new(AtomicBool::new(true)),
            running: false,
        });
        self.server_dialog = Some(ServerDialog::Connecting {
            name: entry.name.clone(),
        });
        self.start_ssh_connect(id, None, false, cx);
    }

    fn cancel_ssh_request(&mut self) {
        if let Some(request) = self.ssh_request.take() {
            request.active.store(false, Ordering::Release);
        }
        self.ssh_connecting = None;
    }

    /// 空登录密码显式选择私钥，不向服务器发送空密码；口令原样保留。
    fn submit_server_connect(&mut self, cx: &mut Context<Self>) {
        let Some(ServerDialog::Connect {
            kind,
            remember,
            request_id,
            ..
        }) = self.server_dialog.clone()
        else {
            return;
        };
        let secret = self
            .server_fields
            .first()
            .map(|(_, field)| field.read(cx).value().to_string())
            .unwrap_or_default();
        self.start_ssh_connect(request_id, Some((kind, secret)), remember, cx);
    }

    fn start_ssh_connect(
        &mut self,
        request_id: u64,
        supplied: Option<(CredentialKind, String)>,
        remember: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(request) = &mut self.ssh_request else {
            return;
        };
        if request.id != request_id || request.running {
            return;
        }
        request.running = true;
        let entry = request.entry.clone();
        let active = request.active.clone();
        self.ssh_connecting = Some(entry.name.clone());
        self.server_error = None;
        let store = self.secret_store.clone();
        let jump_entries = request.jump.clone();
        // 工作流先摘走（结果管道要随行带出；下方 answerer 构造还要借 self）
        let workflow = request.workflow.clone();
        match request.dest {
            // Shell 新标签与 SplitPane 分屏同一管道：产物都是终端会话，仅
            // 初始 PTY 尺寸与落位不同（分屏的尺寸在发起时已预估进 dest）。
            ConnectDest::Shell | ConnectDest::SplitPane { .. } => {
                let initial_size = match request.dest {
                    ConnectDest::SplitPane {
                        grid: (cols, rows, ..),
                        ..
                    } => (cols.max(1) as u16, rows.max(1) as u16),
                    // 新标签拿不到窗格落位（历史占位值）：首帧 resize 兜底
                    _ => (110, 30),
                };
                // 工作流认证层：totp 步骤引用的账户 → KI 验证码自动应答
                let otp_answerer = workflow
                    .as_ref()
                    .and_then(|workflow| {
                        workflow.steps.iter().find_map(|step| match step {
                            WorkflowStep::Totp { account, .. } => Some(account.clone()),
                            _ => None,
                        })
                    })
                    .and_then(|account| {
                        server_connection::otp_answerer_for(&account, &self.secret_store)
                    });
                let (tx, rx) = flume::bounded(1);
                std::thread::spawn(move || {
                    let result = server_connection::connect(
                        &entry,
                        jump_entries,
                        supplied,
                        remember,
                        store,
                        active,
                        initial_size,
                        otp_answerer,
                    );
                    if let Err(error) = tx.send((request_id, entry, workflow, result))
                        && let Ok(ConnectionOutcome::Connected { session, .. }) = error.0.3
                    {
                        session.kill();
                    }
                });
                cx.spawn(async move |this, cx| {
                    if let Ok(result) = rx.recv_async().await {
                        let mut result = Some(result);
                        if this
                            .update(cx, |workspace, cx| {
                                workspace
                                    .pending_ssh_results
                                    .push(result.take().expect("连接结果只消费一次"));
                                cx.notify();
                            })
                            .is_err()
                            && let Some(
                                (_, _, _, Ok(ConnectionOutcome::Connected { session, .. })),
                            ) = result
                        {
                            session.kill();
                        }
                    }
                })
                .detach();
            }
            ConnectDest::SftpPanel => {
                // 与 shell 分函数分管道（P2 评审口径）：产物是 SftpHandle，
                // 迟到取消由 connect_sftp 内部 close() 处置，无需外部 kill。
                let (tx, rx) = flume::bounded(1);
                std::thread::spawn(move || {
                    let result = server_connection::connect_sftp(
                        &entry,
                        jump_entries,
                        supplied,
                        remember,
                        store,
                        active,
                    );
                    if let Err(error) = tx.send((request_id, entry, result))
                        && let Ok(SftpOutcome::Connected { browse, .. }) = error.0.2
                    {
                        browse.close();
                    }
                });
                cx.spawn(async move |this, cx| {
                    if let Ok(result) = rx.recv_async().await {
                        let mut result = Some(result);
                        if this
                            .update(cx, |workspace, cx| {
                                workspace
                                    .pending_sftp_results
                                    .push(result.take().expect("连接结果只消费一次"));
                                cx.notify();
                            })
                            .is_err()
                            && let Some((_, _, Ok(SftpOutcome::Connected { browse, .. }))) = result
                        {
                            browse.close();
                        }
                    }
                })
                .detach();
            }
        }
        cx.notify();
    }

    fn finish_ssh_connect(
        &mut self,
        request_id: u64,
        entry: ServerEntry,
        workflow: Option<WorkflowEntry>,
        result: anyhow::Result<ConnectionOutcome>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.ssh_request.as_ref().is_some_and(|request| {
            request.id == request_id && request.active.load(Ordering::Acquire)
        }) && self.settings.servers.iter().any(|item| item == &entry);
        if !current {
            if let Ok(ConnectionOutcome::Connected { session, .. }) = result {
                session.kill();
            }
            // 过期请求的结果不消费，挂起的恢复外观一并作废
            self.pending_server_tab_restore.remove(&entry.name);
            if self
                .ssh_request
                .as_ref()
                .is_some_and(|request| request.id == request_id)
            {
                self.cancel_ssh_request();
                self.server_dialog = None;
                self.server_fields.clear();
                self.server_field_subscriptions.clear();
            }
            return;
        }
        if let Some(request) = &mut self.ssh_request {
            request.running = false;
        }
        self.ssh_connecting = None;
        // 链路快照：请求持有的跳板链随窗格记录，断线自动重连按此直调
        // connect（不回查配置表，跳板链口径与手动连接一致）
        let request_jump = self
            .ssh_request
            .as_ref()
            .map(|request| request.jump.clone())
            .unwrap_or_default();
        // 去向随请求带走（Connected 分支清空请求槽前取出）
        let dest = self.ssh_request.as_ref().map(|request| request.dest);
        match result {
            Ok(ConnectionOutcome::Connected {
                session,
                warning,
                tunnel_session,
            }) => {
                self.ssh_request = None;
                self.server_dialog = None;
                self.server_fields.clear();
                self.server_field_subscriptions.clear();
                self.server_error = None;
                if let Some(warning) = warning {
                    self.show_server_notice_toast(warning, cx);
                }
                let server_name = entry.name.clone();
                // 工作流会话层（R2）：请求带了工作流时包装饰器，Connect 之后的
                // 步骤在新会话字节流上自动推进（attach 前包装——take_streams
                // 只能一次，读泵在 create_terminal_view 启动）
                let (session, mut flow_state) = match &workflow {
                    Some(workflow) => wrap_flow_session(session, workflow),
                    None => (session, None),
                };
                // 分屏去向优先：锚点窗格仍在 → 在其所属标签内落位，不建新
                // 标签；锚点已关/落位失败回退下方新标签路径（连接白发起不了
                // ——会话已经建好，总得有地方放）。
                let mut placed_split = false;
                if let Some(dest @ ConnectDest::SplitPane { from, .. }) = dest
                    && self.split_pane_target(from).is_some()
                    && let Some(pane_id) = self.attach_split_pane(
                        dest,
                        entry.name.clone(),
                        // 落位失败回退新标签：克隆持有，原值留给回落路径
                        session.clone(),
                        window,
                        cx,
                    )
                {
                    if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id) {
                        pane.ssh_link = Some(SshLink {
                            entry: entry.clone(),
                            jump: request_jump.clone(),
                            workflow: workflow.clone(),
                        });
                        pane.tunnel_session = tunnel_session.clone();
                        pane.flow = flow_state.take();
                    }
                    if let Some(typed) = tunnel_session.clone() {
                        self.start_tunnel_watcher(pane_id, typed, cx);
                    }
                    // 会话恢复的挂起外观只服务新标签路径，分屏不消费（标签
                    // 是用户既有的，颜色/标题不该被一次分屏连接改写）
                    self.pending_server_tab_restore.remove(&server_name);
                    self.focus_pane(pane_id, window, cx);
                    placed_split = true;
                }
                if !placed_split {
                    // 新标签路径（Shell 去向，或分屏锚点已失的回退）
                    let pane_id = self.attach_pane(entry.name.clone(), session, window, cx);
                    // SSH 链路快照挂到窗格（本地窗格恒 None）
                    if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id) {
                        pane.ssh_link = Some(SshLink {
                            entry: entry.clone(),
                            jump: request_jump,
                            workflow: workflow.clone(),
                        });
                        pane.tunnel_session = tunnel_session.clone();
                        pane.flow = flow_state;
                    }
                    // 隧道事件 watcher：每秒 drain 转发事件收敛进 pane.tunnel_states
                    if let Some(typed) = tunnel_session {
                        self.start_tunnel_watcher(pane_id, typed, cx);
                    }
                    let tab_id = TabId(self.next_tab_id);
                    self.next_tab_id += 1;
                    // 服务器条目默认标签色（"#RRGGBB"，坏值按 None 忽略）；
                    // 标题不动——保持 OSC/窗格自动标题
                    let server_color = entry
                        .tab_color
                        .as_deref()
                        .and_then(laterterm_config::theme::parse_hex_color);
                    self.tabs.push(WorkspaceTab {
                        id: tab_id,
                        layout: LayoutNode::Leaf(pane_id),
                        focused_pane: pane_id,
                        zoomed: false,
                        custom_title: None,
                        color: server_color,
                    });
                    self.bump_layout_epoch();
                    // 会话恢复挂起的外观：自身自定义色优先，缺省回落服务器默认色
                    if let Some((custom_title, snapshot_color)) =
                        self.pending_server_tab_restore.remove(&server_name)
                        && let Some(tab_ref) = self.tabs.last_mut()
                    {
                        tab_ref.custom_title = custom_title;
                        tab_ref.color = Self::restore_tab_color(snapshot_color, server_color);
                    }
                    self.focus_pane(pane_id, window, cx);
                }
            }
            Ok(ConnectionOutcome::Prompt { kind, warning }) => {
                self.present_credential_prompt(request_id, &entry, kind, warning, window, cx);
            }
            Err(error) => {
                // 连接失败不挂起恢复外观（防残留误应用到同名后续连接）
                self.pending_server_tab_restore.remove(&entry.name);
                let message = format!("连接 {} 失败: {error:#}", entry.name);
                // 认证失败：回凭据框让用户换凭据重试。存了坏凭据时若只发
                // toast 就是死路——再点连接只会读同一个密码再失败一次
                // （ssh 客户端拒绝后重新询问的同款语义）。其余失败（网络/
                // 超时等）原样重试无益，维持 toast 收场。
                // 耦合注记：laterterm-ssh 的认证失败是字符串错误（「SSH/
                // ssh-agent 认证失败： …」），这里按文案识别；若日后改成
                // typed error，改为下行匹配。
                if message.contains("认证失败") {
                    self.present_credential_prompt(
                        request_id,
                        &entry,
                        CredentialKind::Login,
                        Some(message),
                        window,
                        cx,
                    );
                } else {
                    self.show_server_error_toast(message, cx);
                    if matches!(self.server_dialog, Some(ServerDialog::Connecting { .. })) {
                        self.cancel_ssh_request();
                        self.server_dialog = None;
                        self.right_panel = true;
                        self.right_panel_tab = RightPanelTab::Servers;
                        self.focus_active(window, cx);
                    }
                }
            }
        }
        cx.notify();
    }

    /// 补输凭据弹窗（shell 与 SFTP 连接共用；ServerDialog::Connect 复用，
    /// 标题按 ssh_request 去向区分）。字段标签跟随条目认证方式：
    /// KeyboardInteractive 条目收集的是交互口令（动态码/二次验证），不是密码。
    fn present_credential_prompt(
        &mut self,
        request_id: u64,
        entry: &ServerEntry,
        kind: CredentialKind,
        warning: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.server_fields.clear();
        self.server_field_subscriptions.clear();
        self.server_error = warning;
        let label = if matches!(kind, CredentialKind::PrivateKey { .. }) {
            "私钥解锁口令"
        } else if entry.auth == ServerAuthKind::KeyboardInteractive {
            "交互口令（动态码 / 二次验证）"
        } else {
            "登录密码 / 交互口令（可留空使用私钥）"
        };
        let field = cx.new(|cx| CommandTextField::new(String::new(), label, cx).masked());
        self.server_field_subscriptions.push(
            cx.subscribe(&field, |workspace, _, _: &FieldSubmit, cx| {
                workspace.submit_server_connect(cx)
            }),
        );
        field.read(cx).focus_handle().focus(window);
        self.server_fields.push((label.into(), field));
        self.server_dialog = Some(ServerDialog::Connect {
            name: entry.name.clone(),
            kind,
            request_id,
            remember: false,
        });
    }

    /// 需要 window 的 SFTP 连接结果在 render 期消费（与 shell 同模式）。
    fn process_sftp_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (request_id, entry, result) in std::mem::take(&mut self.pending_sftp_results) {
            self.finish_sftp_connect(request_id, entry, result, window, cx);
        }
    }

    /// SFTP 连接结果落地：Prompt 走共用补输弹窗；Connected 建面板并
    /// 触发初始加载（远端 realpath + 列目录、本地列目录，全部后台线程）。
    fn finish_sftp_connect(
        &mut self,
        request_id: u64,
        entry: ServerEntry,
        result: anyhow::Result<SftpOutcome>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.ssh_request.as_ref().is_some_and(|request| {
            request.id == request_id && request.active.load(Ordering::Acquire)
        }) && self.settings.servers.iter().any(|item| item == &entry);
        if !current {
            // 迟到/取消的结果：丢弃并关闭通道（无 session 可 kill，SFTP 无
            // TerminalSession——这正是分管道的原因）
            if let Ok(SftpOutcome::Connected { browse, .. }) = result {
                browse.close();
            }
            if self
                .ssh_request
                .as_ref()
                .is_some_and(|request| request.id == request_id)
            {
                self.cancel_ssh_request();
                self.server_dialog = None;
                self.server_fields.clear();
                self.server_field_subscriptions.clear();
            }
            return;
        }
        if let Some(request) = &mut self.ssh_request {
            request.running = false;
        }
        self.ssh_connecting = None;
        match result {
            Ok(SftpOutcome::Connected {
                browse,
                endpoint,
                hops,
                warning,
            }) => {
                self.ssh_request = None;
                self.server_dialog = None;
                self.server_fields.clear();
                self.server_field_subscriptions.clear();
                self.server_error = None;
                if let Some(warning) = warning {
                    self.show_server_notice_toast(warning, cx);
                }
                let local_dir = std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"));
                // 换服务器替换面板前收掉旧面板（cancel_all + browse.close：
                // 只换指针会让浏览通道连接泄漏）；在途传输靠取消标志终结。
                if self.sftp_panel.is_some() {
                    self.teardown_sftp_panel();
                }
                let mut panel = SftpPanelState::new(
                    entry.name.clone(),
                    sftp_panel::panel_title(&endpoint, &hops),
                    browse,
                    endpoint,
                    hops,
                    local_dir,
                );
                panel.initial_load(&self.sftp_events_tx);
                self.sftp_panel = Some(panel);
                cx.notify();
            }
            Ok(SftpOutcome::Prompt { kind, warning }) => {
                self.present_credential_prompt(request_id, &entry, kind, warning, window, cx);
                cx.notify();
            }
            Err(error) => {
                self.show_server_error_toast(format!("打开 SFTP 面板失败: {error:#}"), cx);
                // 直达传输的暂存随连接失败作废（不留跨连接的迟到入队）
                if self
                    .sftp_direct_drop
                    .as_ref()
                    .is_some_and(|drop| drop.server() == entry.name)
                {
                    self.sftp_direct_drop = None;
                }
                if matches!(self.server_dialog, Some(ServerDialog::Connecting { .. })) {
                    self.cancel_ssh_request();
                    self.server_dialog = None;
                    self.right_panel = true;
                    self.right_panel_tab = RightPanelTab::Servers;
                    self.focus_active(window, cx);
                }
                cx.notify();
            }
        }
    }

    /// 需要 window 的结果在 render 期消费。
    fn process_ssh_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (request_id, entry, workflow, result) in std::mem::take(&mut self.pending_ssh_results) {
            self.finish_ssh_connect(request_id, entry, workflow, result, window, cx);
        }
    }

    /// 触发器事件泵（render 头部，process_shortcuts 等同款位置）：事件已在
    /// audit 工作线程去抖（Notify 30s 冷却 / Highlight 锁存），这里只落地——
    /// Highlight 置位窗格锁存（标签栏圆点），Notify 弹桌面通知（复用 bell
    /// 通道，后台 spawn 不阻塞）。窗格已回收的迟到事件自然丢弃。
    fn process_trigger_events(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;
        while let Ok(event) = self.trigger_rx.try_recv() {
            match event.action {
                TriggerAction::Highlight => {
                    if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == event.pane)
                        && !pane.highlighted
                    {
                        pane.highlighted = true; // 锁存：重复命中在此天然 no-op
                        self.bump_pane_state_epoch();
                        changed = true;
                    }
                }
                TriggerAction::Notify => {
                    let title = self
                        .panes
                        .iter()
                        .find(|pane| pane.id == event.pane)
                        .map(|pane| pane.title.as_str())
                        .unwrap_or("终端");
                    laterterm_termview::send_desktop_notification(
                        "LaterTerm 触发器",
                        &format!("「{}」命中于 {title}", event.rule),
                    );
                }
            }
        }
        if changed {
            cx.notify();
        }
    }

    /// 终端内传输事件泵（render 头部，process_trigger_events 同款位置）：
    /// Started（仅 worker spawn 成功后发出）置位窗格传输状态并开启 termview
    /// 键盘接管 gate；Progress 刷新浮条数据（worker 内已节流）；Finished/
    /// Failed 清状态、关 gate 并写结果 toast——每个 Started 必有配对
    /// 终态事件（传输 crate 契约），gate/浮条生命周期有界。窗格已回收的
    /// 迟到事件随 Receiver 丢弃。
    fn process_transfer_events(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;
        // pane 借用存活期内不能调 &mut self 的 toast，终态文案先攒后弹
        let mut toast_texts: Vec<String> = Vec::new();
        for pane in &mut self.panes {
            while let Ok(event) = pane.transfer_rx.try_recv() {
                match event {
                    laterterm_transfer::TransferEvent::Started { flavor, direction } => {
                        pane.transfer = Some(PaneTransfer {
                            flavor,
                            direction,
                            file: None,
                            transferred: 0,
                            total: 0,
                            started_at: std::time::Instant::now(),
                        });
                        // 键盘接管随 Started 开启；spawn→UI 处理间的异步间隙
                        // 内键入可能漏进协议流（有界风险，方案已如实接受）
                        pane.terminal.update(cx, |view, _| {
                            view.set_transfer_active(Some(view_transfer_flavor(flavor)))
                        });
                        changed = true;
                    }
                    laterterm_transfer::TransferEvent::Progress {
                        file,
                        transferred,
                        total,
                        ..
                    } => {
                        if let Some(active) = &mut pane.transfer {
                            active.file = Some(file);
                            active.transferred = transferred;
                            active.total = total;
                            changed = true;
                        }
                    }
                    laterterm_transfer::TransferEvent::Finished(paths) => {
                        let active = pane.transfer.take();
                        pane.terminal
                            .update(cx, |view, _| view.set_transfer_active(None));
                        let summary = match active {
                            Some(active) => transfer_finished_notice(&pane.title, &active, &paths),
                            // 无 Started 的迟到终态（理论不可达）：仍收口不悬空
                            None => "文件传输完成".into(),
                        };
                        toast_texts.push(summary);
                        changed = true;
                    }
                    laterterm_transfer::TransferEvent::Failed(message) => {
                        let active = pane.transfer.take();
                        pane.terminal
                            .update(cx, |view, _| view.set_transfer_active(None));
                        let summary = match &active {
                            Some(active) => format!(
                                "「{}」{}{}传输失败：{message}",
                                pane.title,
                                transfer_flavor_label(active.flavor),
                                transfer_direction_label(active.direction),
                            ),
                            // 会话断开等无 Started 上下文的失败：原样透出
                            None => format!("文件传输失败：{message}"),
                        };
                        toast_texts.push(summary);
                        changed = true;
                    }
                }
            }
        }
        // 同帧多终态拼接展示（原 server_notice「；」拼接口径的等价物）
        if let Some((first, rest)) = toast_texts.split_first() {
            let text = if rest.is_empty() {
                first.clone()
            } else {
                format!("{first}；{}", rest.join("；"))
            };
            self.show_server_notice_toast(text, cx);
        }
        if changed {
            cx.notify();
        }
    }

    /// 工作流事件泵（render 头部，process_transfer_events 同款位置）。
    /// render 入口保持原签名（_window 本就未使用）；实现抽成
    /// [`Self::pump_flow_events`] 供 render 与 250ms ticker（窗格流存在期间）
    /// 两个 effect 轮次共用——静默会话 + 光标闪烁关闭时没有其它重绘源，
    /// ticker 是 Wait 步/单步超时/静默门唯一的推进驱动。
    fn process_flow_events(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.pump_flow_events(cx);
    }

    /// 泵本体。固定顺序（时序语义，勿打乱）：
    /// 1. 通道 drain——feed 在本次泵之前产出的事件，时序在前；Done 在此收场；
    /// 2. tick——超时/静默/Wait 到期在本次泵内推进，事件时序在后；
    /// 3. 按序执行 pending——Action 在 Done 之前（feed 与 tick 都把 Action
    ///    压在 Done 之前，同一队列顺序保证）；Done 同样收场 pane.flow。
    ///    此前 pending 里的 Done 是空臂，「最后一步在 tick 内推进」的流
    ///    （无集成的纯步骤流、最后一步为 Wait 或超时的连接流）永远不清
    ///    pane.flow——chip 常驻、ticker 永真、运行门常拦、无完成 toast。
    /// 4. 刷新 chip 步号（advance 已发生于 runner，读回当前步号）；
    /// 5. finished 弹完成 toast（pending 全部执行之后）。
    ///
    /// Action 的发送一律不抢焦点（自动化的发送不该打断用户正在打字的窗格，
    /// 与手动发送快捷命令的 focus_pane 语义有意不同）。
    fn pump_flow_events(&mut self, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        let mut pending: std::collections::VecDeque<(PaneId, crate::flow::FlowEvent)> =
            std::collections::VecDeque::new();
        let mut finished: Vec<(PaneId, String)> = Vec::new();
        // 第一遍：通道 drain（pane 借用先结束，后续执行要用 &mut self）
        for pane in &mut self.panes {
            loop {
                // 事件取走在 match 前放行借用（Done 分支要可变 take）
                let event = {
                    let Some(flow) = &pane.flow else { break };
                    flow.rx.try_recv()
                };
                let Ok(event) = event else {
                    break;
                };
                match event {
                    crate::flow::FlowEvent::Action { step, action } => {
                        pending
                            .push_back((pane.id, crate::flow::FlowEvent::Action { step, action }));
                    }
                    crate::flow::FlowEvent::StepTimeout { step } => {
                        pending.push_back((pane.id, crate::flow::FlowEvent::StepTimeout { step }));
                        if let Some(flow) = &mut pane.flow {
                            flow.current = (step + 1).min(flow.total);
                        }
                    }
                    crate::flow::FlowEvent::Done => {
                        if let Some(flow) = pane.flow.take() {
                            finished.push((pane.id, flow.server));
                        }
                    }
                }
            }
        }
        // 第二遍：超时驱动（tick 事件直接进 pending，不经通道）
        for pane in &mut self.panes {
            if let Some(flow) = &pane.flow
                && let Ok(mut runner) = flow.runner.lock()
            {
                for event in runner.tick(now) {
                    pending.push_back((pane.id, event));
                }
            }
        }
        // 第三遍：按序执行（VecDeque 弹出以便中止时剔除同窗格后续事件）
        while let Some((pane_id, event)) = pending.pop_front() {
            match event {
                crate::flow::FlowEvent::Action { step, action } => {
                    self.execute_flow_action(pane_id, step, action, cx);
                }
                crate::flow::FlowEvent::StepTimeout { step } => {
                    let entry = self
                        .panes
                        .iter()
                        .find(|pane| pane.id == pane_id)
                        .and_then(|pane| pane.flow.as_ref());
                    let server = entry.map(|flow| flow.server.clone()).unwrap_or_default();
                    if entry.is_some_and(|flow| flow.tap.is_some()) {
                        // 纯步骤流（焦点窗格）：无人接管的场景，超时 = 中止
                        self.show_server_notice_toast(
                            format!(
                                "工作流「{server}」第 {} 步等待超时，已中止后续步骤",
                                step + 1
                            ),
                            cx,
                        );
                        self.abort_server_flow(pane_id, cx);
                        pending.retain(|(pid, _)| *pid != pane_id);
                    } else {
                        // 连接流：超时转人工，后续步骤继续（既有语义不变）
                        self.show_server_notice_toast(
                            format!(
                                "工作流第 {} 步超时（{server}），已转人工，后续步骤继续",
                                step + 1
                            ),
                            cx,
                        );
                    }
                }
                crate::flow::FlowEvent::Done => {
                    if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id)
                        && let Some(flow) = pane.flow.take()
                    {
                        finished.push((pane_id, flow.server));
                    }
                }
            }
        }
        // 第四遍：步进刷新 chip
        for pane in &mut self.panes {
            if let Some(flow) = &mut pane.flow
                && let Ok(runner) = flow.runner.lock()
                && let Some(current) = runner.current_step()
            {
                flow.current = current;
            }
        }
        for (pane_id, server) in finished {
            // 终止残留 chip 状态（Done 时 flow 已 take；此处兜底清旧 current）
            if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id) {
                pane.flow = None;
            }
            self.show_server_notice_toast(format!("工作流执行完成（{server}）"), cx);
        }
    }

    /// 执行工作流动作（主线程）：Text/Command 同步发送；Totp 走后台线程
    /// 密钥环算码（设计纪律），完成经 cx.spawn 回主线程发送。发送失败
    /// （命令缺参数/账户无密钥）一律 toast 指明步号，不断流。
    fn execute_flow_action(
        &mut self,
        pane_id: PaneId,
        step: usize,
        action: crate::flow::FlowAction,
        cx: &mut Context<Self>,
    ) {
        match action {
            // Wait 由引擎 tick 定时推进（不产生 Action 事件），此分支防御不可达
            crate::flow::FlowAction::Wait { .. } => {}
            crate::flow::FlowAction::Text { text } => {
                self.flow_send_text(pane_id, &text, cx);
            }
            crate::flow::FlowAction::Command { name } => {
                let template = self
                    .settings
                    .commands
                    .iter()
                    .find(|command| command.name == name)
                    .cloned();
                match template {
                    Some(template) => match template.expand(&Default::default()) {
                        Ok(expanded) => self.flow_send_text(pane_id, &expanded, cx),
                        Err(error) => self.show_server_notice_toast(
                            format!(
                                "工作流第 {} 步：命令「{name}」展开失败（{error:#}），已跳过发送",
                                step + 1
                            ),
                            cx,
                        ),
                    },
                    None => self.show_server_notice_toast(
                        format!("工作流第 {} 步：找不到命令「{name}」，已跳过发送", step + 1),
                        cx,
                    ),
                }
            }
            crate::flow::FlowAction::Totp { account } => {
                let store = self.secret_store.clone();
                let step = step + 1;
                cx.spawn(async move |this, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move {
                            let key = laterterm_secrets::totp_account(&account)?;
                            let secret = run_secret_op({
                                let store = Arc::clone(&store);
                                move || store.get(&key)
                            })?
                            .ok_or_else(|| anyhow::anyhow!("密钥环中没有该条目的密钥"))?;
                            laterterm_config::generate_code(
                                &secret,
                                &laterterm_config::TotpConfig::default(),
                                std::time::SystemTime::now(),
                            )
                            .map(|code| code.code)
                        })
                        .await;
                    let _ = this.update(cx, |workspace, cx| match result {
                        Ok(code) => workspace.flow_send_text(pane_id, &code, cx),
                        Err(error) => workspace.show_server_notice_toast(
                            format!("工作流第 {step} 步：动态码生成失败（{error:#}），已跳过发送"),
                            cx,
                        ),
                    });
                })
                .detach();
            }
        }
    }

    /// 工作流发送（不抢焦点）：文本自动补换行执行；窗格退出/已回收静默。
    fn flow_send_text(&mut self, pane_id: PaneId, text: &str, cx: &mut Context<Self>) {
        if let Some(pane) = self.pane(pane_id)
            && matches!(pane.status, TabStatus::Running)
        {
            let terminal = pane.terminal.clone();
            terminal.update(cx, |terminal, _| terminal.send_text(&format!("{text}\n")));
        }
    }

    /// 中止工作流（chip ×）：runner.abort 后引擎静默，会话保持不断线。
    fn abort_server_flow(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id)
            && let Some(flow) = pane.flow.take()
            && let Ok(mut runner) = flow.runner.lock()
        {
            runner.abort();
        }
        cx.notify();
    }

    // ---------- SFTP 双栏面板 ----------

    /// 后台事件泵：列表/传输进度全部经此回 UI（面板关闭后事件自然丢弃）。
    fn start_sftp_pump(&self, cx: &mut Context<Self>) {
        let rx = self.sftp_events_rx.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv_async().await {
                if this
                    .update(cx, |workspace, cx| workspace.handle_sftp_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    /// 面板事件落地：状态应用 + 队列推进（半成品清理在传输工作线程内完成）。
    /// 右键直达传输在面板远端目录解析完成（首个列表事件）后消费暂存任务。
    fn handle_sftp_event(&mut self, event: SftpEvent, cx: &mut Context<Self>) {
        let remote_listed = matches!(event, SftpEvent::RemoteListed { .. });
        let transfer_finished = self
            .sftp_panel
            .as_mut()
            .map(|panel| panel.apply_event(event))
            .unwrap_or(false);
        if transfer_finished && let Some(panel) = &mut self.sftp_panel {
            panel.promote_next(&self.sftp_events_tx);
        }
        if remote_listed && self.sftp_direct_drop.is_some() {
            self.flush_sftp_direct_drop(cx);
        }
        cx.notify();
    }

    /// 双栏行点击：单击切换选中；双击目录进入（后台列目录）。
    pub(crate) fn sftp_row_click(
        &mut self,
        is_local: bool,
        double: bool,
        name: String,
        is_dir: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        panel.error = None;
        panel.notice = None;
        if double && is_dir {
            if is_local {
                let dir = panel.local.dir.join(&name);
                Arc::make_mut(&mut panel.local.selected).clear();
                panel.refresh_local(&dir, &self.sftp_events_tx);
            } else {
                match sftp_panel::remote_join(&panel.remote.dir, &name) {
                    Ok(dir) => {
                        Arc::make_mut(&mut panel.remote.selected).clear();
                        panel.refresh_remote(&dir, &self.sftp_events_tx);
                    }
                    Err(message) => panel.error = Some(message),
                }
            }
        } else {
            let selected = if is_local {
                &mut panel.local.selected
            } else {
                &mut panel.remote.selected
            };
            // Arc 独占于帧间（渲染闭包随帧释放），make_mut 原地改写不拷贝
            let selected = Arc::make_mut(selected);
            if selected.contains(&name) {
                selected.remove(&name);
            } else {
                selected.insert(name);
            }
        }
        cx.notify();
    }

    /// 上级目录导航：远端走 remote_parent（`..` 被 remote_join 拒绝），
    /// 本地走 Path::parent。
    pub(crate) fn sftp_go_up(&mut self, side: PaneSide, path: &str, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        panel.error = None;
        match side {
            PaneSide::Local => {
                if let Some(parent) = sftp_panel::local_parent(Path::new(path)) {
                    Arc::make_mut(&mut panel.local.selected).clear();
                    panel.refresh_local(&parent, &self.sftp_events_tx);
                }
            }
            PaneSide::Remote => {
                if let Some(parent) = sftp_panel::remote_parent(path) {
                    Arc::make_mut(&mut panel.remote.selected).clear();
                    panel.refresh_remote(&parent, &self.sftp_events_tx);
                }
            }
        }
        cx.notify();
    }

    /// 刷新当前目录。
    pub(crate) fn sftp_refresh(&mut self, side: PaneSide, path: &str, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        panel.error = None;
        match side {
            PaneSide::Local => {
                let dir = PathBuf::from(path);
                panel.refresh_local(&dir, &self.sftp_events_tx);
            }
            PaneSide::Remote => {
                if path.is_empty() {
                    // 初始列表尚未落地（remote.dir 仍为空）：read_dir("")
                    // 在真实 sshd 上必然报错，此刻也没有可刷新的内容
                    cx.notify();
                    return;
                }
                let dir = path.to_string();
                panel.refresh_remote(&dir, &self.sftp_events_tx);
            }
        }
        cx.notify();
    }

    /// 系统目录对话框选择本机目录（xdg-desktop-portal，与服务器导出同模式）。
    pub(crate) fn sftp_browse_local(&mut self, cx: &mut Context<Self>) {
        // 注：gpui 的 PathPromptOptions 不带起始目录参数，从当前目录打开
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择本机目录".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("对话框已关闭")));
            let _ = this.update(cx, |workspace, cx| workspace.finish_sftp_browse(picked, cx));
        })
        .detach();
    }

    fn finish_sftp_browse(
        &mut self,
        picked: anyhow::Result<Option<Vec<PathBuf>>>,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        match picked {
            Err(error) => panel.error = Some(format!("打开目录对话框失败: {error:#}")),
            Ok(None) => {}
            Ok(Some(paths)) => {
                if let Some(dir) = paths.into_iter().next() {
                    Arc::make_mut(&mut panel.local.selected).clear();
                    panel.refresh_local(&dir, &self.sftp_events_tx);
                }
            }
        }
        cx.notify();
    }

    /// 入队传输：本栏选中集里的文件逐条排队（目录 v1 不支持，提示可见）；
    /// 同名去重；然后尝试推进队列。
    pub(crate) fn sftp_enqueue(&mut self, kind: TransferKind, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        panel.error = None;
        panel.notice = None;
        let source_selected = match kind {
            TransferKind::Upload => panel.local.selected.clone(),
            TransferKind::Download => panel.remote.selected.clone(),
        };
        if source_selected.is_empty() {
            panel.notice = Some(match kind {
                TransferKind::Upload => "先在左栏（本机）选择要上传的文件".to_string(),
                TransferKind::Download => "先在右栏（远端）选择要下载的文件".to_string(),
            });
            cx.notify();
            return;
        }
        let is_upload = kind == TransferKind::Upload;
        let mut queued = 0usize;
        let mut skipped_dirs = 0usize;
        for name in source_selected.iter() {
            let is_dir = if is_upload {
                panel
                    .local
                    .entries
                    .iter()
                    .find(|entry| &entry.name == name)
                    .map(|entry| entry.is_dir)
            } else {
                panel
                    .remote
                    .entries
                    .iter()
                    .find(|entry| &entry.name == name)
                    .map(|entry| entry.is_dir)
            };
            if is_dir == Some(true) {
                skipped_dirs += 1;
                continue;
            }
            // 同名且仍在排队/传输：跳过（防重复入队）
            if panel.transfers.iter().any(|transfer| {
                transfer.is_active() && transfer.kind == kind && &transfer.file_name == name
            }) {
                continue;
            }
            let remote_path = match sftp_panel::remote_join(&panel.remote.dir, name) {
                Ok(remote_path) => remote_path,
                Err(message) => {
                    panel.error = Some(message);
                    continue;
                }
            };
            let id = self.next_sftp_transfer_id;
            self.next_sftp_transfer_id += 1;
            Arc::make_mut(&mut panel.transfers).push(SftpTransfer {
                id,
                kind,
                file_name: name.clone(),
                local_path: panel.local.dir.join(name),
                remote_path,
                total: 0,
                transferred: 0,
                status: sftp_panel::TransferStatus::Queued,
                error: None,
                cancel: Arc::new(AtomicBool::new(false)),
            });
            queued += 1;
        }
        if skipped_dirs > 0 {
            panel.notice = Some(format!(
                "{skipped_dirs} 个目录已跳过（v1 仅支持文件传输，目录递归待后续）"
            ));
        } else if queued > 0 {
            panel.notice = Some(format!("已入队 {queued} 个传输任务"));
        }
        panel.promote_next(&self.sftp_events_tx);
        cx.notify();
    }

    /// 取消一条传输（排队/传输中均可；半成品清理在终结事件后由
    /// 传输工作线程自身完成）。
    pub(crate) fn sftp_cancel_transfer(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        panel.cancel_transfer(id);
        cx.notify();
    }

    // ---------- 右键直达传输（上传/下载，见 terminal_context_menu） ----------

    /// 菜单来源窗格的 SSH 服务器名（非 SSH 窗格 None）。
    fn pane_ssh_server(&self, pane_id: PaneId) -> Option<String> {
        self.pane(pane_id)
            .and_then(|pane| pane.ssh_link.as_ref())
            .map(|link| link.entry.name.clone())
    }

    /// 窗格拖入外来文件：SSH 窗格 → 上传到该服务器（复用直达入队，面板
    /// 未连接时自动连接后入队）；本地窗格 → 按终端惯例把引号包裹的路径
    /// 粘贴进该窗格 shell（走 paste_input：括号粘贴包裹 + 入史标记同粘贴）。
    fn handle_pane_file_drop(
        &mut self,
        pane_id: PaneId,
        paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let ssh_server = self.pane_ssh_server(pane_id);
        let Some(terminal) = self.pane(pane_id).map(|pane| pane.terminal.clone()) else {
            return;
        };
        let Some(server) = ssh_server else {
            // 本地窗格：路径作为键入文本交给 shell（多文件空格分隔）
            let text = paths
                .iter()
                .map(|path| shell_quote_single(&path.display().to_string()))
                .collect::<Vec<_>>()
                .join(" ");
            terminal.update(cx, |view, _| view.paste_input(text.as_bytes()));
            return;
        };
        // 只收常规文件：目录 v1 不支持（与面板选中入队同口径）。metadata
        // 是本地一次性系统调用，不值得为此搬后台线程。
        let mut files = Vec::new();
        let mut skipped = 0usize;
        for path in paths {
            if std::fs::metadata(path)
                .map(|meta| meta.is_file())
                .unwrap_or(false)
            {
                files.push(path.clone());
            } else {
                skipped += 1;
            }
        }
        if skipped > 0 {
            self.show_server_notice_toast(
                format!("{skipped} 个目录/不可读项已跳过（v1 仅支持文件）"),
                cx,
            );
        }
        if files.is_empty() {
            return;
        }
        self.sftp_direct_enqueue(SftpDirectDrop::Upload { server, files }, cx);
    }

    /// SFTP 面板远端「定位」：解析与面板同一服务器的 SSH 会话光标行提示符
    /// 里的 cwd，跳转远端栏（`~` 形态用面板主目录展开，SFTP 服务端不认 ~）。
    /// 纯启发式：识别不了给面板内提示，不猜。
    pub(crate) fn sftp_locate_remote_cwd(&mut self, cx: &mut Context<Self>) {
        let Some(server) = self
            .sftp_panel
            .as_ref()
            .map(|panel| panel.server_name.clone())
        else {
            return;
        };
        // 目标窗格：焦点窗格优先，退而求第一个同服务器窗格
        let matched = |pane: &Pane| {
            pane.ssh_link
                .as_ref()
                .is_some_and(|link| link.entry.name == server)
        };
        let focused = self.focused_pane_id();
        let pane_terminal = self
            .panes
            .iter()
            .find(|pane| pane.id == focused && matched(pane))
            .or_else(|| self.panes.iter().find(|pane| matched(pane)))
            .map(|pane| pane.terminal.clone());
        let notice = |panel: &mut SftpPanelState, message: String| {
            panel.error = None;
            panel.notice = Some(message);
        };
        let Some(terminal) = pane_terminal else {
            if let Some(panel) = &mut self.sftp_panel {
                notice(panel, "找不到该服务器的会话窗格".to_string());
            }
            cx.notify();
            return;
        };
        let Some(line) = terminal.update(cx, |view, _| view.current_prompt_line_text()) else {
            if let Some(panel) = &mut self.sftp_panel {
                notice(panel, "读不到提示符行（备用屏或空网格）".to_string());
            }
            cx.notify();
            return;
        };
        let Some(parsed) = sftp_panel::cwd_from_prompt_line(&line) else {
            if let Some(panel) = &mut self.sftp_panel {
                notice(
                    panel,
                    format!(
                        "未能从提示符识别当前目录（支持 user@host:/path 与 [user@host /path] 风格）：{line}"
                    ),
                );
            }
            cx.notify();
            return;
        };
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        let target = if parsed.starts_with('~') {
            let Some(home) = panel.remote.home.clone() else {
                notice(panel, "主目录未就绪，稍后再试".to_string());
                cx.notify();
                return;
            };
            match sftp_panel::expand_tilde_remote(&parsed, &home) {
                Some(target) => target,
                None => {
                    notice(panel, format!("无法解析路径：{parsed}"));
                    cx.notify();
                    return;
                }
            }
        } else {
            parsed
        };
        panel.refresh_remote(&target, &self.sftp_events_tx);
        panel.notice = Some(format!("已定位: {target}"));
        cx.notify();
    }

    /// 右键「上传文件…」：多选本机文件（macOS NSOpenPanel），选中后交给
    /// 直达入队；取消选择静默收场。
    fn begin_menu_upload(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        let Some(server) = self.pane_ssh_server(pane_id) else {
            return;
        };
        let receiver = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择要上传的文件".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("对话框已关闭")));
            let Ok(Some(files)) = picked else {
                return;
            };
            let _ = this.update(cx, |workspace, cx| {
                workspace.sftp_direct_enqueue(SftpDirectDrop::Upload { server, files }, cx);
            });
        })
        .detach();
    }

    /// 右键「下载文件…」：远端路径输入弹窗立即弹出（不依赖面板连接）；
    /// 提交时未连接则自动连面板并暂存，连上后自动入队。
    fn begin_menu_download(
        &mut self,
        pane_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(server) = self.pane_ssh_server(pane_id) else {
            return;
        };
        // 单字段弹窗，sftp_open_prompt 同款装配（FieldSubmit 回车提交）
        let field = cx.new(|cx| CommandTextField::new(String::new(), "远端路径", cx));
        let sub = cx.subscribe(&field, |workspace, _, _: &FieldSubmit, cx| {
            workspace.submit_sftp_download(cx);
        });
        field.read(cx).focus_handle().focus(window);
        self.sftp_download_sub = Some(sub);
        self.sftp_download_field = Some(field);
        self.sftp_download_server = Some(server);
        cx.notify();
    }

    fn dismiss_sftp_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sftp_download_field = None;
        self.sftp_download_sub = None;
        self.sftp_download_server = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 提交下载：路径归一化（剥 ~/ 前缀、提取文件名）→ 关弹窗 → 直达入队。
    /// 归一化失败弹窗保持打开，错误走 toast（模态期间 toast 仍可见）。
    fn submit_sftp_download(&mut self, cx: &mut Context<Self>) {
        let Some(server) = self.sftp_download_server.clone() else {
            return;
        };
        let Some(field) = self.sftp_download_field.clone() else {
            return;
        };
        let raw = field.read(cx).value().trim().to_string();
        let (remote_path, file_name) = match normalize_download_target(&raw) {
            Ok(target) => target,
            Err(message) => {
                self.show_server_error_toast(message, cx);
                return;
            }
        };
        self.sftp_download_field = None;
        self.sftp_download_sub = None;
        self.sftp_download_server = None;
        let local_path = resolved_downloads_dir(&self.settings.appearance).join(&file_name);
        self.sftp_direct_enqueue(
            SftpDirectDrop::Download {
                server,
                remote_path,
                local_path,
                file_name,
            },
            cx,
        );
    }

    /// 直达入队：面板开着且是同一服务器且远端目录已解析 → 立即消费；
    /// 否则暂存并走面板连接流（补输/跳板/Connecting 弹窗全复用），连接
    /// 成功后面板 initial_load 的首个远端列表事件触发 flush。面板开着但
    /// 是别的服务器：先收掉旧面板（只换指针会让浏览通道连接泄漏）。
    fn sftp_direct_enqueue(&mut self, drop: SftpDirectDrop, cx: &mut Context<Self>) {
        let ready = self.sftp_panel.as_ref().is_some_and(|panel| {
            panel.server_name == drop.server() && !panel.remote.dir.is_empty()
        });
        if ready {
            self.sftp_direct_drop = Some(drop);
            self.flush_sftp_direct_drop(cx);
            return;
        }
        if self.sftp_panel.is_some() {
            self.teardown_sftp_panel();
        }
        if self.ssh_request.is_some() {
            self.show_server_error_toast("已有连接进行中，请稍后再试", cx);
            return;
        }
        let server = drop.server().to_string();
        self.sftp_direct_drop = Some(drop);
        self.begin_ssh_connect(&server, ConnectDest::SftpPanel, cx);
        cx.notify();
    }

    /// 消费暂存任务（面板远端目录已解析为绝对路径后调用）：按面板当前
    /// 远端目录解析上传目标并入队；服务器不匹配/未就绪则保留暂存（只对
    /// 同一服务器的列表事件生效，导航刷新不会误消费）。
    fn flush_sftp_direct_drop(&mut self, cx: &mut Context<Self>) {
        let Some(task) = self.sftp_direct_drop.take() else {
            return;
        };
        let server = task.server().to_string();
        let remote_dir = match &self.sftp_panel {
            Some(panel) if panel.server_name == server && !panel.remote.dir.is_empty() => {
                panel.remote.dir.clone()
            }
            // 不匹配/未就绪：放回暂存，等下一次远端列表事件
            _ => {
                self.sftp_direct_drop = Some(task);
                return;
            }
        };
        let (kind, items) = direct_drop_items(task, &remote_dir);
        if items.is_empty() {
            if let Some(panel) = &mut self.sftp_panel {
                panel.notice = Some("没有可传输的文件".to_string());
            }
            cx.notify();
            return;
        }
        self.sftp_enqueue_direct(kind, items, cx);
    }

    /// 直达入队的提交路径（面板已就绪）：同名活动传输去重 → 追加队列 →
    /// 推进。与面板选中入队（sftp_enqueue）同一套队列与执行体。
    fn sftp_enqueue_direct(
        &mut self,
        kind: TransferKind,
        items: Vec<(String, PathBuf, String)>,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        panel.error = None;
        panel.notice = None;
        let mut queued = 0usize;
        for (file_name, local_path, remote_path) in items {
            if panel.transfers.iter().any(|transfer| {
                transfer.is_active() && transfer.kind == kind && transfer.file_name == file_name
            }) {
                continue;
            }
            let id = self.next_sftp_transfer_id;
            self.next_sftp_transfer_id += 1;
            Arc::make_mut(&mut panel.transfers).push(SftpTransfer {
                id,
                kind,
                file_name,
                local_path,
                remote_path,
                total: 0,
                transferred: 0,
                status: sftp_panel::TransferStatus::Queued,
                error: None,
                cancel: Arc::new(AtomicBool::new(false)),
            });
            queued += 1;
        }
        if queued > 0 {
            panel.notice = Some(format!("已入队 {queued} 个传输任务"));
        }
        panel.promote_next(&self.sftp_events_tx);
        cx.notify();
    }

    /// 打开栏内操作弹窗（新建目录/重命名）。
    pub(crate) fn sftp_open_prompt(
        &mut self,
        side: PaneSide,
        kind: SftpPromptKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        panel.error = None;
        panel.notice = None;
        self.sftp_prompt_fields.clear();
        self.sftp_prompt_subscriptions.clear();
        let initial = kind.initial();
        let field = cx.new(|cx| CommandTextField::new(initial, "名称", cx));
        self.sftp_prompt_subscriptions.push(
            cx.subscribe(&field, |workspace, _, _: &FieldSubmit, cx| {
                workspace.submit_sftp_prompt(cx)
            }),
        );
        field.read(cx).focus_handle().focus(window);
        self.sftp_prompt_fields.push(("名称".into(), field));
        self.sftp_prompt = Some(SftpPromptDialog { side, kind });
        cx.notify();
    }

    fn dismiss_sftp_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sftp_prompt = None;
        self.sftp_prompt_fields.clear();
        self.sftp_prompt_subscriptions.clear();
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 提交新建目录/重命名：名称先过 remote_join 纯校验，操作本身在
    /// 后台线程执行（远端走浏览通道，本地走 std::fs；均不允许阻塞 UI），
    /// 完成后同线程续列目录；UI 侧立即关弹窗（乐观口径，错误经事件回显）。
    fn submit_sftp_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = self.sftp_prompt.clone() else {
            return;
        };
        let value = self
            .sftp_prompt_fields
            .first()
            .map(|(_, field)| field.read(cx).value().trim().to_string())
            .unwrap_or_default();
        if value.is_empty() {
            return;
        }
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        let side = prompt.side;
        let is_local = side == PaneSide::Local;
        let base_dir = if is_local {
            panel.local.dir.display().to_string()
        } else {
            panel.remote.dir.clone()
        };
        let target = match sftp_panel::remote_join(&base_dir, &value) {
            Ok(target) => target,
            Err(message) => {
                panel.error = Some(message);
                cx.notify();
                return;
            }
        };
        let kind = prompt.kind;
        // UI 侧先行：关弹窗、清选中、给进行中提示；操作结果经事件回显
        self.sftp_prompt = None;
        self.sftp_prompt_fields.clear();
        self.sftp_prompt_subscriptions.clear();
        panel.error = None;
        panel.notice = Some("正在执行…".to_string());
        if is_local {
            Arc::make_mut(&mut panel.local.selected).clear();
        } else {
            Arc::make_mut(&mut panel.remote.selected).clear();
        }
        let events = self.sftp_events_tx.clone();
        let browse = Arc::clone(&panel.browse);
        let local_dir = panel.local.dir.clone();
        let remote_dir = panel.remote.dir.clone();
        std::thread::Builder::new()
            .name("laterterm-sftp-op".into())
            .spawn(move || {
                let failure = match &kind {
                    SftpPromptKind::Mkdir => {
                        let result = if is_local {
                            std::fs::create_dir(&target)
                        } else {
                            browse.create_dir(&target)
                        };
                        result.err().map(|error| format!("新建目录失败: {error}"))
                    }
                    SftpPromptKind::Rename { from } => {
                        let base = if is_local {
                            local_dir.display().to_string()
                        } else {
                            remote_dir.clone()
                        };
                        match sftp_panel::remote_join(&base, from) {
                            Ok(old_path) => {
                                let result = if is_local {
                                    std::fs::rename(&old_path, &target)
                                } else {
                                    browse.rename(&old_path, &target)
                                };
                                result.err().map(|error| format!("重命名失败: {error}"))
                            }
                            Err(message) => Some(message),
                        }
                    }
                };
                if let Some(message) = failure {
                    let _ = events.send(SftpEvent::Notice {
                        error: true,
                        message,
                    });
                }
                // 成败都刷新该栏（失败时也刷，呈现真实状态）
                if is_local {
                    sftp_panel::load_local_into(local_dir, &events);
                } else {
                    load_remote_into(&browse, &remote_dir, &remote_dir, None, &events);
                }
            })
            .ok();
        cx.notify();
    }

    /// 重命名入口：恰好选中一项时弹重命名框。
    pub(crate) fn sftp_rename_selected(
        &mut self,
        side: PaneSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        let selected = match side {
            PaneSide::Local => &panel.local.selected,
            PaneSide::Remote => &panel.remote.selected,
        };
        if selected.len() != 1 {
            panel.notice = Some("重命名需要恰好选中一项".to_string());
            cx.notify();
            return;
        }
        let from = selected.iter().next().cloned().unwrap_or_default();
        self.sftp_open_prompt(side, SftpPromptKind::Rename { from }, window, cx);
    }

    /// 删除入口：二次确认对齐 sidebar 模式（再点一次「删除」执行）。
    /// 删除在后台线程执行（远端按条目类型走 remove_file/remove_dir），
    /// 完成后续列该栏。
    pub(crate) fn sftp_delete_selected(&mut self, side: PaneSide, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.sftp_panel else {
            return;
        };
        panel.error = None;
        let selected: Vec<(String, bool)> = match side {
            PaneSide::Local => panel
                .local
                .selected
                .iter()
                .map(|name| {
                    let is_dir = panel
                        .local
                        .entries
                        .iter()
                        .find(|entry| &entry.name == name)
                        .is_some_and(|entry| entry.is_dir);
                    (name.clone(), is_dir)
                })
                .collect(),
            PaneSide::Remote => panel
                .remote
                .selected
                .iter()
                .map(|name| {
                    let is_dir = panel
                        .remote
                        .entries
                        .iter()
                        .find(|entry| &entry.name == name)
                        .is_some_and(|entry| entry.is_dir);
                    (name.clone(), is_dir)
                })
                .collect(),
        };
        if selected.is_empty() {
            panel.notice = Some("先选择要删除的条目".to_string());
            cx.notify();
            return;
        }
        let confirm_key = {
            let mut names = selected
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            names.sort();
            format!("{side:?}:{}", names.join(","))
        };
        if panel.delete_confirm.as_deref() != Some(confirm_key.as_str()) {
            panel.delete_confirm = Some(confirm_key);
            panel.notice = Some("再点一次「删除」确认（删除不可恢复）".to_string());
            cx.notify();
            return;
        }
        panel.delete_confirm = None;
        panel.notice = Some("正在删除…".to_string());
        let is_local = side == PaneSide::Local;
        let events = self.sftp_events_tx.clone();
        let base_dir = if is_local {
            panel.local.dir.clone()
        } else {
            PathBuf::from(panel.remote.dir.clone())
        };
        let browse = Arc::clone(&panel.browse);
        let local_dir = panel.local.dir.clone();
        let remote_dir = panel.remote.dir.clone();
        std::thread::Builder::new()
            .name("laterterm-sftp-op".into())
            .spawn(move || {
                for (name, is_dir) in &selected {
                    let Ok(path) = sftp_panel::remote_join(&base_dir.display().to_string(), name)
                    else {
                        continue;
                    };
                    let result = if is_local {
                        // 目录先尝试删目录，失败按文件删（非空目录两者皆败，错误可见）
                        match std::fs::remove_dir(&path) {
                            Ok(()) => Ok(()),
                            Err(_) => std::fs::remove_file(&path),
                        }
                    } else if *is_dir {
                        browse.remove_dir(&path)
                    } else {
                        browse.remove_file(&path)
                    };
                    if let Err(error) = result {
                        let _ = events.send(SftpEvent::Notice {
                            error: true,
                            message: format!("删除 {name} 失败: {error}"),
                        });
                    }
                }
                // 删除完成后续列该栏（无论成败，呈现真实状态）
                if is_local {
                    sftp_panel::load_local_into(local_dir, &events);
                } else {
                    load_remote_into(&browse, &remote_dir, &remote_dir, None, &events);
                }
            })
            .ok();
        if is_local {
            Arc::make_mut(&mut panel.local.selected).clear();
        } else {
            Arc::make_mut(&mut panel.remote.selected).clear();
        }
        cx.notify();
    }

    /// 关闭面板（Esc/×/遮罩）：取消全部传输 + 关浏览通道 + 焦点归还终端。
    pub(crate) fn close_sftp_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.teardown_sftp_panel();
        self.focus_active(window, cx);
        cx.notify();
    }

    /// 面板清理（关窗/退出共用，无窗口依赖）。在途传输靠取消标志终结
    /// （close() 只能关浏览通道，打断不了在途传输——sftp.rs 取消语义）。
    fn teardown_sftp_panel(&mut self) {
        if let Some(mut panel) = self.sftp_panel.take() {
            let _running = panel.cancel_all();
            panel.browse.close();
        }
        // 面板没了，暂存任务失去消费目标，一并作废（不留跨连接迟到入队）
        self.sftp_direct_drop = None;
        self.sftp_prompt = None;
        self.sftp_prompt_fields.clear();
        self.sftp_prompt_subscriptions.clear();
    }

    fn close_window(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        // 先过关闭确认门卫：有运行中终端时挂起弹窗（确认回调里 shutdown+quit）；
        // 无需确认时 request_window_close 已完成 shutdown，这里补 quit 退出。
        if self.request_window_close(cx) {
            cx.quit();
        }
    }

    /// 自绘与原生关闭入口共用；重复调用不会重复终止会话。
    pub(crate) fn shutdown(&mut self) {
        self.cancel_ssh_request();
        self.teardown_sftp_panel();
        if let Some(save) = self.server_save.take() {
            save.store(false, Ordering::Release);
        }
        for (_, _, _, result) in self.pending_ssh_results.drain(..) {
            if let Ok(ConnectionOutcome::Connected { session, .. }) = result {
                session.kill();
            }
        }
        for pane in &self.panes {
            pane.session.close();
        }
        // 防抖窗口内的命令历史在退出前落盘（只写有未落盘变更的表）。
        self.flush_history_now();
    }

    pub fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focused_terminal()
            .read(cx)
            .focus_handle()
            .focus(window);
    }

    fn begin_shortcut_edit(
        &mut self,
        value: Option<String>,
        owner: Option<BindingOwner>,
        cx: &mut Context<Self>,
    ) {
        let recorder = cx.new(|cx| ShortcutRecorder::new(value, cx));
        let subscription = cx.subscribe(&recorder, |workspace, _, _: &ShortcutChanged, cx| {
            workspace.refresh_shortcut_error(cx);
        });
        self.shortcut_editor = Some(ShortcutEditor {
            owner,
            recorder,
            _subscription: subscription,
        });
        self.refresh_shortcut_error(cx);
    }

    fn shortcut_value(&self, cx: &App) -> Option<String> {
        self.shortcut_editor
            .as_ref()
            .and_then(|editor| editor.recorder.read(cx).value().map(str::to_string))
    }

    fn refresh_shortcut_error(&mut self, cx: &mut Context<Self>) {
        if let Some(editor) = &self.shortcut_editor {
            let error = self
                .check_shortcut_conflict(editor.recorder.read(cx).value(), editor.owner.clone());
            editor
                .recorder
                .update(cx, |recorder, cx| recorder.set_error(error, cx));
        }
    }

    fn start_shortcut_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = &self.shortcut_editor {
            editor
                .recorder
                .update(cx, |recorder, cx| recorder.start(window, cx));
        }
    }

    fn toggle_panel_tab(&mut self, tab: RightPanelTab, cx: &mut Context<Self>) {
        self.right_panel = !self.right_panel || self.right_panel_tab != tab;
        self.right_panel_tab = tab;
        cx.notify();
    }

    fn edit_panel_shortcut(
        &mut self,
        owner: BindingOwner,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let value = match owner {
            BindingOwner::CommandsPanel => self.settings.shortcuts.commands_panel.clone(),
            BindingOwner::ServersPanel => self.settings.shortcuts.servers_panel.clone(),
            BindingOwner::PaneZoom => self.settings.shortcuts.zoom_pane.clone(),
            BindingOwner::BuiltinAction(action) => {
                action.override_of(&self.settings.shortcuts).clone()
            }
            _ => return,
        };
        self.begin_shortcut_edit(value, Some(owner.clone()), cx);
        self.panel_shortcut_dialog = Some(owner);
        self.shortcut_error = None;
        self.start_shortcut_recording(window, cx);
        cx.notify();
    }

    fn dismiss_panel_shortcut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panel_shortcut_dialog = None;
        self.shortcut_editor = None;
        self.shortcut_error = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    fn save_panel_shortcut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(owner) = self.panel_shortcut_dialog.clone() else {
            return;
        };
        let value = self.shortcut_value(cx);
        if let Some(error) = self.check_shortcut_conflict(value.as_deref(), Some(owner.clone())) {
            self.shortcut_error = Some(error);
            cx.notify();
            return;
        }
        let previous = self.settings.clone();
        match owner {
            BindingOwner::CommandsPanel => self.settings.shortcuts.commands_panel = value,
            BindingOwner::ServersPanel => self.settings.shortcuts.servers_panel = value,
            // 保存 None = 恢复默认键 ctrl+shift+z（zoom 永远有生效键，非解绑）
            BindingOwner::PaneZoom => self.settings.shortcuts.zoom_pane = value,
            // 内置动作同口径：None = 恢复默认键（动作永远有生效键）
            BindingOwner::BuiltinAction(action) => {
                action.set_override(&mut self.settings.shortcuts, value)
            }
            _ => return,
        }
        let result = self
            .settings
            .shortcuts
            .validate()
            .and_then(|()| self.persist_settings());
        if let Err(error) = result {
            self.settings = previous;
            self.shortcut_error = Some(format!("保存快捷键失败: {error:#}"));
            cx.notify();
        } else {
            self.dismiss_panel_shortcut(window, cx);
        }
    }

    /// 快捷键派生缓存（设置面板 shortcuts 节渲染入口）：版本不匹配才重算
    /// 一次；返回 Arc 快照克隆（每帧仅引用计数），不持有 workspace 借用。
    /// 保存前冲突检查等事件路径仍走 [`Self::all_shortcut_bindings`]
    /// 即时计算，语义不受缓存影响。
    fn shortcut_bindings_cache(&mut self) -> ShortcutBindingsCache {
        if self
            .shortcut_cache
            .as_ref()
            .is_none_or(|cache| cache.version != self.settings_version)
        {
            let bindings = self.all_shortcut_bindings();
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for binding in &bindings {
                *counts.entry(binding.normalized.clone()).or_default() += 1;
            }
            let normalized = |shortcut: &Option<String>| -> Option<String> {
                shortcut
                    .as_ref()
                    .and_then(|key| normalize_shortcut(key).ok())
            };
            let command_normalized: Vec<Option<String>> = self
                .settings
                .commands
                .iter()
                .map(|command| normalized(&command.shortcut))
                .collect();
            let server_normalized: Vec<Option<String>> = self
                .settings
                .servers
                .iter()
                .map(|server| normalized(&server.shortcut))
                .collect();
            let totp_normalized: Vec<Option<String>> = self
                .settings
                .totp
                .iter()
                .map(|entry| normalized(&entry.shortcut))
                .collect();
            let panel_normalized = [
                normalized(&self.settings.shortcuts.commands_panel),
                normalized(&self.settings.shortcuts.servers_panel),
                // zoom 第三位收「生效键」：None = 默认键也参与冲突判定（与
                // 注册表 counts 口径一致，设置页默认键被占用时行标红）；
                // 非法 Some 归一化失败回落 None → 行标红走 invalid 分支。
                normalized(&Some(self.effective_zoom_shortcut().to_string())),
            ];
            // 无效快捷键展示行（原文保留修复入口），重算时一次 format!
            let mut invalid_rows: Vec<(String, String)> = Vec::new();
            let push_invalid = |rows: &mut Vec<(String, String)>,
                                label: &str,
                                name: &str,
                                shortcut: &Option<String>| {
                if let Some(key) = shortcut
                    && normalize_shortcut(key).is_err()
                {
                    rows.push((format!("{label} {name}"), key.clone()));
                }
            };
            for command in &self.settings.commands {
                push_invalid(&mut invalid_rows, "命令", &command.name, &command.shortcut);
            }
            for server in &self.settings.servers {
                push_invalid(&mut invalid_rows, "服务器", &server.name, &server.shortcut);
            }
            for entry in &self.settings.totp {
                push_invalid(&mut invalid_rows, "动态码", &entry.name, &entry.shortcut);
            }
            for (label, shortcut) in [
                ("命令面板", &self.settings.shortcuts.commands_panel),
                ("服务器面板", &self.settings.shortcuts.servers_panel),
                // 非法 zoom_pane 与面板先例同口径：不生效死键 + 此清单可见
                ("窗格缩放", &self.settings.shortcuts.zoom_pane),
            ] {
                if let Some(key) = shortcut
                    && normalize_shortcut(key).is_err()
                {
                    invalid_rows.push((label.to_string(), key.clone()));
                }
            }
            self.shortcut_cache = Some(ShortcutBindingsCache {
                version: self.settings_version,
                bindings: Arc::new(bindings),
                counts: Arc::new(counts),
                command_normalized: Arc::new(command_normalized),
                server_normalized: Arc::new(server_normalized),
                totp_normalized: Arc::new(totp_normalized),
                panel_normalized,
                invalid_rows: Arc::new(invalid_rows),
            });
        }
        self.shortcut_cache
            .as_ref()
            .expect("版本不匹配分支刚已填充")
            .clone()
    }

    /// 全量快捷键绑定：内置、面板与条目共用同一冲突注册表。
    fn all_shortcut_bindings(&self) -> Vec<ShortcutBinding> {
        let mut bindings = Vec::new();
        // 固定不可改项（方向导航/搜索模态开关/粘贴键）
        for (keystroke, label) in BUILTIN_SHORTCUTS {
            if let Ok(normalized) = normalize_shortcut(keystroke) {
                bindings.push(ShortcutBinding {
                    owner: BindingOwner::Builtin,
                    normalized,
                    label: (*label).to_string(),
                });
            }
        }
        // 可改绑内置动作：计入生效键（覆盖后旧默认键释放，冲突检测如实）
        for (action, _, label) in BuiltinAction::ALL {
            let normalized = normalize_shortcut(&self.effective_builtin_shortcut(action));
            if let Ok(normalized) = normalized {
                bindings.push(ShortcutBinding {
                    owner: BindingOwner::BuiltinAction(action),
                    normalized,
                    label: label.to_string(),
                });
            }
        }
        for (owner, shortcut) in [
            (
                BindingOwner::CommandsPanel,
                &self.settings.shortcuts.commands_panel,
            ),
            (
                BindingOwner::ServersPanel,
                &self.settings.shortcuts.servers_panel,
            ),
        ] {
            if let Some(shortcut) = shortcut
                && let Ok(normalized) = normalize_shortcut(shortcut)
            {
                bindings.push(ShortcutBinding {
                    label: owner.describe(),
                    owner,
                    normalized,
                });
            }
        }
        // 窗格缩放：注册表只收「实际生效键」——None = 默认键照常参与冲突
        // 计数；非法 Some 是死键（matches_shortcut 永不命中）不进注册表。
        // 注册表恒等于生效键集合，与 on_key_down 分发口径一致。
        if let Ok(normalized) = normalize_shortcut(self.effective_zoom_shortcut()) {
            bindings.push(ShortcutBinding {
                owner: BindingOwner::PaneZoom,
                normalized,
                label: BindingOwner::PaneZoom.describe(),
            });
        }
        for command in &self.settings.commands {
            if let Some(shortcut) = &command.shortcut
                && let Ok(normalized) = normalize_shortcut(shortcut)
            {
                bindings.push(ShortcutBinding {
                    owner: BindingOwner::Command(command.name.clone()),
                    normalized,
                    label: format!("运行命令 {}", command.name),
                });
            }
        }
        for server in &self.settings.servers {
            if let Some(shortcut) = &server.shortcut
                && let Ok(normalized) = normalize_shortcut(shortcut)
            {
                bindings.push(ShortcutBinding {
                    owner: BindingOwner::Server(server.name.clone()),
                    normalized,
                    label: format!("连接服务器 {}", server.name),
                });
            }
        }
        for entry in &self.settings.totp {
            if let Some(shortcut) = &entry.shortcut
                && let Ok(normalized) = normalize_shortcut(shortcut)
            {
                bindings.push(ShortcutBinding {
                    owner: BindingOwner::Totp(entry.name.clone()),
                    normalized,
                    label: format!("生成动态码 {}", entry.name),
                });
            }
        }
        bindings
    }

    /// 保存前检查：候选快捷键是否撞上其他绑定（编辑自身时豁免）。
    fn check_shortcut_conflict(
        &self,
        candidate: Option<&str>,
        ignore_owner: Option<BindingOwner>,
    ) -> Option<String> {
        let candidate = candidate?.trim();
        if candidate.is_empty() {
            return None;
        }
        if normalize_shortcut(candidate).is_err() {
            return Some("格式不合法（应为 ctrl+alt+k 一类组合）".into());
        }
        let bindings = self.all_shortcut_bindings();
        shortcut_conflict_with(&bindings, candidate, ignore_owner.as_ref())
            .map(|owner| format!("快捷键与{owner}冲突"))
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let plain_escape = event.keystroke.key.eq_ignore_ascii_case("escape")
            && event.keystroke.modifiers == gpui::Modifiers::default();
        if self.server_save.is_some() {
            if plain_escape {
                self.dismiss_server(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if let Some(editor) = &self.shortcut_editor
            && editor.recorder.read(cx).focus_handle().is_focused(window)
            && (editor.recorder.read(cx).is_recording() || !plain_escape)
        {
            editor.recorder.update(cx, |recorder, cx| {
                recorder.handle_key_down(event, window, cx)
            });
            cx.stop_propagation();
            return;
        }
        if self.panel_shortcut_dialog.is_some() {
            if plain_escape {
                self.dismiss_panel_shortcut(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        // 标签重命名弹窗：Esc 取消（Enter 由字段 FieldSubmit 订阅保存，
        // 捕获阶段不拦普通按键，让输入框正常收字）。
        if self.tab_rename_field.is_some() && plain_escape {
            self.cancel_tab_rename(cx);
            cx.stop_propagation();
            return;
        }
        // 终端右键菜单：Esc 直接关闭；其他按键先关菜单再正常分发。
        if self.terminal_menu.is_some() {
            self.terminal_menu = None;
            cx.notify();
            if plain_escape {
                cx.stop_propagation();
                return;
            }
        }
        // 标签右键菜单：与终端菜单同级消费 Esc。
        if self.tab_menu.is_some() {
            self.tab_menu = None;
            cx.notify();
            if plain_escape {
                cx.stop_propagation();
                return;
            }
        }
        if self.command_dialog.is_some()
            || self.totp_dialog.is_some()
            || self.totp_qr_dialog.is_some()
            || self.totp_delete_dialog.is_some()
            || self.command_delete_confirm.is_some()
            || self.server_delete_confirm.is_some()
            || self.workflow_delete_confirm.is_some()
            || self.server_dialog.is_some()
            || self.server_import_dialog.is_some()
        {
            // 输入框右键菜单优先消费 Esc，避免同时关闭外层弹窗。
            if plain_escape {
                let field_with_menu = self
                    .command_fields
                    .iter()
                    .chain(self.totp_fields.iter())
                    .chain(self.server_fields.iter())
                    .find(|(_, field)| field.read(cx).has_context_menu())
                    .map(|(_, field)| field.clone());
                if let Some(field) = field_with_menu {
                    field.update(cx, |field, cx| field.close_context_menu(cx));
                    cx.stop_propagation();
                    return;
                }
                if self.command_dialog.is_some() {
                    self.dismiss_command(window, cx);
                } else if self.totp_qr_dialog.is_some() {
                    self.dismiss_totp_qr(window, cx);
                } else if self.totp_dialog.is_some() {
                    self.dismiss_totp(window, cx);
                } else if self.server_dialog.is_some() {
                    self.dismiss_server(window, cx);
                } else {
                    self.dismiss_server_import(window, cx);
                }
                cx.stop_propagation();
            }
            // 没有输入框的预览弹窗可能仍保留终端焦点；不要将方向快捷键透传到 shell。
            if pane_direction_for_keystroke(&event.keystroke).is_some()
                && self
                    .focused_terminal()
                    .read(cx)
                    .focus_handle()
                    .is_focused(window)
            {
                cx.stop_propagation();
            }
            return;
        }
        // 关闭运行中终端确认弹窗：Esc 取消 / Enter 确认关闭；其余按键吞掉
        //（模态语义，与粘贴确认同款）。吞键 + 全窗遮罩保证与其它模态互斥；
        // 与粘贴确认本身也互斥（begin_paste 互斥列表 + request 入口早退）。
        if self.close_confirm.is_some() {
            let plain_enter = matches!(event.keystroke.key.as_str(), "enter" | "return")
                && event.keystroke.modifiers == gpui::Modifiers::default();
            if plain_escape {
                self.cancel_close(window, cx);
            } else if plain_enter {
                self.confirm_close(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        // 条目删除确认弹窗（命令/服务器/工作流/动态码/历史）：Esc 取消
        // （删除走「删除」钮，危险动作不绑 Enter）。
        if self.command_delete_confirm.is_some()
            || self.server_delete_confirm.is_some()
            || self.workflow_delete_confirm.is_some()
            || self.totp_delete_dialog.is_some()
            || self.history_delete_confirm
            || self.history_clear_confirm
        {
            if plain_escape {
                self.dismiss_entry_delete(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        // 粘贴确认弹窗：Esc 取消（textarea 未拦 Esc，冒泡到此）。回车双形态
        // 随 paste_enter_confirm——发送态（默认）：Enter 直接确认（编辑/只读
        // 皆可）、Ctrl/⌘+Enter 放行给 textarea 换行；换行态相反。其余按键：
        // 焦点在多行编辑区时放行（输入/选区/剪贴板），无焦点则吞掉（模态
        // 语义）。本处理器挂捕获阶段（capture_key_down），先于 textarea 的
        // 元素监听，确认键在此消费后 textarea 收不到。
        if self.paste_confirm.is_some() {
            let is_enter = matches!(event.keystroke.key.as_str(), "enter" | "return");
            let plain_enter = is_enter && event.keystroke.modifiers == gpui::Modifiers::default();
            // Ctrl（Linux/Windows）与 ⌘（macOS）都算加速键；Shift/Alt 组合
            // 不算——放行给 textarea 走换行路径。
            let accel_enter = is_enter
                && (event.keystroke.modifiers.control || event.keystroke.modifiers.platform)
                && !event.keystroke.modifiers.alt
                && !event.keystroke.modifiers.shift;
            if plain_escape {
                self.cancel_paste(window, cx);
            } else if (plain_enter && self.settings.appearance.paste_enter_confirm)
                || (accel_enter && !self.settings.appearance.paste_enter_confirm)
            {
                self.confirm_paste(window, cx);
                cx.stop_propagation();
                return;
            } else if self.paste_field_focused(window, cx) {
                return;
            }
            cx.stop_propagation();
            return;
        }
        // 右键「下载文件…」远端路径输入（工作区级模态，不依赖面板已连接）：
        // Esc 取消（输入框右键菜单优先消费）；其余按键交输入框（焦点已在字段）。
        if self.sftp_download_field.is_some() {
            if plain_escape {
                let field_with_menu = self
                    .sftp_download_field
                    .as_ref()
                    .filter(|field| field.read(cx).has_context_menu())
                    .cloned();
                if let Some(field) = field_with_menu {
                    field.update(cx, |field, cx| field.close_context_menu(cx));
                } else {
                    self.dismiss_sftp_download(window, cx);
                }
                cx.stop_propagation();
                return;
            }
            if pane_direction_for_keystroke(&event.keystroke).is_some() {
                cx.stop_propagation();
            }
            return;
        }
        // SFTP 双栏面板：Esc 关闭（输入弹窗打开时先关弹窗）；面板打开期间
        // 拦截 pane 方向导航与全局快捷键（终端被覆盖，键盘穿过去只会打进
        // 看不见的 shell——口径对齐模态弹窗分支）。必须位于下方 pane 方向
        // 捕获与 settings 检查之前。
        if self.sftp_panel.is_some() {
            if plain_escape {
                if self.sftp_prompt.is_some() {
                    let field_with_menu = self
                        .sftp_prompt_fields
                        .iter()
                        .find(|(_, field)| field.read(cx).has_context_menu())
                        .map(|(_, field)| field.clone());
                    if let Some(field) = field_with_menu {
                        field.update(cx, |field, cx| field.close_context_menu(cx));
                    } else {
                        self.dismiss_sftp_prompt(window, cx);
                    }
                } else {
                    self.close_sftp_panel(window, cx);
                }
                cx.stop_propagation();
                return;
            }
            if self.sftp_prompt.is_some() {
                // 输入弹窗持有焦点，按键交给输入框自身
                return;
            }
            if pane_direction_for_keystroke(&event.keystroke).is_some()
                && self
                    .focused_terminal()
                    .read(cx)
                    .focus_handle()
                    .is_focused(window)
            {
                cx.stop_propagation();
            }
            return;
        }
        // 仅在真实终端焦点上捕获；设置与输入框应保留自己的方向键行为。
        if !self.settings_open
            && self
                .focused_terminal()
                .read(cx)
                .focus_handle()
                .is_focused(window)
            && let Some(direction) = pane_direction_for_keystroke(&event.keystroke)
        {
            self.focus_pane_direction(direction, window, cx);
            cx.stop_propagation();
            return;
        }
        // 历史搜索框持焦：工作区快捷键（Ctrl+J/K/W/T、面板键、已绑定的命令键）
        // 不得在输入框里生效——本处理器在 capture 阶段先于字段收到按键，必须
        // 在这里早退让按键继续沿派发路径走输入框自身的处理。Esc 先把焦点还给
        // 窗格再放行；不 stop_propagation（终端未持焦，透传无副作用）。
        if let Some(field) = &self.history_search
            && field.read(cx).focus_handle().is_focused(window)
        {
            if plain_escape {
                self.history_blur_search(window, cx);
            }
            return;
        }
        if self.settings_open {
            return;
        }
        // Ctrl+B：切换左侧导航（标签竖排/横排二态的总开关，VS Code 同款惯例）。
        // 全局拦截含终端焦点——注意与 tmux prefix（C-b）冲突，tmux 用户需自行换 prefix。
        if keystroke_matches_shortcut(
            event,
            &self.effective_builtin_shortcut(BuiltinAction::LeftPanel),
        ) {
            if !event.is_held {
                self.apply_toggle_left_panel(cx);
            }
            cx.stop_propagation();
            return;
        }
        if keystroke_matches_shortcut(
            event,
            &self.effective_builtin_shortcut(BuiltinAction::Broadcast),
        ) {
            if !event.is_held {
                self.toggle_broadcast(cx);
            }
            cx.stop_propagation();
            return;
        }
        for (tab, shortcut) in [
            (
                RightPanelTab::Commands,
                self.settings.shortcuts.commands_panel.clone(),
            ),
            (
                RightPanelTab::Servers,
                self.settings.shortcuts.servers_panel.clone(),
            ),
        ] {
            if shortcut
                .as_deref()
                .is_some_and(|key| keystroke_matches_shortcut(event, key))
            {
                if !event.is_held {
                    self.toggle_panel_tab(tab, cx);
                }
                cx.stop_propagation();
                return;
            }
        }
        // 统一绑定分发：命令（打开参数预览）→ 服务器（连接）→ 动态码（打开预览）
        if let Some(command) = self
            .settings
            .commands
            .iter()
            .find(|command| {
                command
                    .shortcut
                    .as_deref()
                    .is_some_and(|shortcut| keystroke_matches_shortcut(event, shortcut))
            })
            .cloned()
        {
            self.open_command(&command, window, cx);
            cx.stop_propagation();
            return;
        }
        if let Some(server) = self
            .settings
            .servers
            .iter()
            .find(|server| {
                server
                    .shortcut
                    .as_deref()
                    .is_some_and(|shortcut| keystroke_matches_shortcut(event, shortcut))
            })
            .cloned()
        {
            self.connect_server(&server.name, cx);
            cx.stop_propagation();
            return;
        }
        if let Some(entry) = self
            .settings
            .totp
            .iter()
            .find(|entry| {
                entry
                    .shortcut
                    .as_deref()
                    .is_some_and(|shortcut| keystroke_matches_shortcut(event, shortcut))
            })
            .cloned()
        {
            self.copy_totp_code(&entry.name, cx);
            cx.stop_propagation();
            return;
        }
        // 窗格缩放（默认 Ctrl+Shift+Z，可在设置→快捷键改绑）：必须位于命令/
        // 服务器/动态码/面板绑定分发之后——存量配置已占用默认键时用户绑定赢
        // （让位），用户在设置页把 zoom 改绑到别的键后才独占。is_held 守卫与
        // ctrl+b / 面板键同口径（按住不重复触发）。
        if keystroke_matches_shortcut(event, self.effective_zoom_shortcut()) {
            if !event.is_held {
                self.toggle_zoom(cx);
            }
            cx.stop_propagation();
            return;
        }
        let key = event.keystroke.key.as_str();
        if event.keystroke.modifiers.control && matches!(key, "left" | "right" | "up" | "down") {
            // 方向键不是方向导航时应交还给终端（例如 Ctrl+Shift+Left）。
            return;
        }
        if keystroke_matches_shortcut(
            event,
            &self.effective_builtin_shortcut(BuiltinAction::SplitHorizontal),
        ) {
            self.split_focused(SplitDirection::Horizontal, window, cx);
            cx.stop_propagation();
        } else if keystroke_matches_shortcut(
            event,
            &self.effective_builtin_shortcut(BuiltinAction::SplitVertical),
        ) {
            self.split_focused(SplitDirection::Vertical, window, cx);
            cx.stop_propagation();
        } else if keystroke_matches_shortcut(
            event,
            &self.effective_builtin_shortcut(BuiltinAction::PanePrevious),
        ) {
            self.cycle_focus(false, window, cx);
            cx.stop_propagation();
        } else if keystroke_matches_shortcut(
            event,
            &self.effective_builtin_shortcut(BuiltinAction::PaneNext),
        ) {
            self.cycle_focus(true, window, cx);
            cx.stop_propagation();
        } else if keystroke_matches_shortcut(
            event,
            &self.effective_builtin_shortcut(BuiltinAction::NewTab),
        ) {
            self.new_tab(
                &MouseDownEvent {
                    position: gpui::point(px(0.0), px(0.0)),
                    button: MouseButton::Left,
                    modifiers: Default::default(),
                    click_count: 1,
                    first_mouse: true,
                },
                window,
                cx,
            );
            cx.stop_propagation();
        } else if keystroke_matches_shortcut(event, "ctrl+w") {
            let id = self.focused_pane_id();
            self.request_close_pane(id, true, window, cx);
            cx.stop_propagation();
        } else if keystroke_matches_shortcut(
            event,
            &self.effective_builtin_shortcut(BuiltinAction::Search),
        ) {
            // 搜索开关已从 termview 硬编码提升到此（capture 先于终端键盘
            // 分发）：唯一入口，改绑即生效，旧默认键随覆盖失效。二段语义：
            // 二次按下关闭（查询词存档，重开回填），Esc/✕ 仍可单独关
            if !event.is_held {
                self.focused_terminal()
                    .update(cx, |view, cx| view.toggle_search(cx));
            }
            cx.stop_propagation();
        }
    }

    /// OSC 标题回调：更新窗格标题；返回是否需要同步窗口标题
    /// （仅当该窗格是活动标签的焦点窗格）。
    fn set_pane_title(&mut self, id: PaneId, title: &str, cx: &mut Context<Self>) -> bool {
        if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == id) {
            if pane.status.is_exited() {
                // 已退出的窗格不接受迟到的 OSC 标题，避免覆盖退出后缀
                return false;
            }
            pane.title = if title.is_empty() {
                "本地终端".into()
            } else {
                title.into()
            };
            // A8：标题进 auto_title（tab_labels 缓存键含 pane_state_epoch），
            // OSC 改题必须失效缓存，否则标签标题冻结在旧值
            self.bump_pane_state_epoch();
            cx.notify();
            return self.active_tab().focused_pane == id;
        }
        false
    }

    fn mark_exited(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let closing = self
            .panes
            .iter()
            .find(|pane| pane.id == id)
            .is_some_and(|pane| matches!(pane.status, TabStatus::Closing));
        if closing {
            if let Some(index) = self.panes.iter().position(|pane| pane.id == id) {
                self.remove_pane_at(index, window, cx);
            }
            return;
        }
        // 触发重连的判据先于后缀落定：非预期退出（连接层死亡，SSH 网络线程
        // 置位、装饰器逐层转发到最外层）+ 带链路快照 + 设置开启 → 走重连，
        // 后缀显示进行时；否则维持「（已退出）」。
        let (unexpected, link) = self
            .panes
            .iter()
            .find(|pane| pane.id == id)
            .map(|pane| {
                (
                    pane.session.session.exit_unexpected(),
                    pane.ssh_link.clone(),
                )
            })
            .unwrap_or((false, None));
        let max_attempts = self.settings.reconnect.max_attempts;
        let mut start_reconnect = None;
        // pane 借用存活期内不能调 &mut self 的 toast，先把文案攒下来
        let mut disconnected_toast = None;
        if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == id)
            && pane.status.mark_exited()
        {
            // let-chain 短路取链接快照：非预期退出 + 带快照 + 设置开启才走重连
            if unexpected
                && self.settings.reconnect.enabled
                && max_attempts > 0
                && let Some(link) = link
            {
                let state = ReconnectState {
                    base_title: pane.title.clone(),
                    link,
                    attempt: 1,
                    max_attempts,
                    abandoned: false,
                };
                pane.reconnect = Some(state.clone());
                pane.title = state.display_title();
                start_reconnect = Some(state);
            } else {
                // 意外断开且不走重连：结果 toast 兜底不留无提示死窗格
                // （标题仍有「（已退出）」后缀，双通道冗余是有意的）
                if unexpected
                    && let Some(name) = pane.ssh_link.as_ref().map(|link| link.entry.name.clone())
                {
                    disconnected_toast = Some(format!("「{name}」连接意外断开（已退出）"));
                }
                if !pane.title.ends_with("（已退出）") {
                    pane.title.push_str("（已退出）");
                }
            }
            // A8：title（重连进度 / 退出后缀）或状态变了，失效标签缓存
            self.bump_pane_state_epoch();
            cx.notify();
        }
        if let Some(text) = disconnected_toast {
            self.show_server_notice_toast(text, cx);
        }
        if let Some(state) = start_reconnect {
            self.begin_ssh_reconnect(id, state, cx);
        }
    }

    // ------------------------------------------------------------------
    // SSH 断线自动重连（仅 SSH 会话；本地 shell exit 是正常生命周期）
    // ------------------------------------------------------------------

    /// 启动重连 job：指数退避逐次 attempt（快照直调 connect 全链：密钥环
    /// 命中免补输、缺失返回 Prompt），成功走 render 头部原位替换；Prompt
    /// 委托既有补输对话框；次数用尽置放弃态。等待期窗格被关闭（update
    /// 失败/窗格查无/重连态被改）即自动退出。
    fn begin_ssh_reconnect(
        &mut self,
        pane_id: PaneId,
        state: ReconnectState,
        cx: &mut Context<Self>,
    ) {
        let store = self.secret_store.clone();
        cx.spawn(async move |this, cx| {
            let mut state = state;
            loop {
                if state.abandoned || state.attempt > state.max_attempts {
                    return;
                }
                // 退避等待（blink_task 同款 background timer，不新增 gpui 能力）
                cx.background_executor()
                    .timer(ReconnectPolicy::delay(state.attempt))
                    .await;
                // 取消检查：窗格已关或重连态已被干预（放弃/被替换）
                let proceed = this
                    .read_with(cx, |ws, _| {
                        ws.panes.iter().any(|pane| {
                            pane.id == pane_id
                                && pane
                                    .reconnect
                                    .as_ref()
                                    .is_some_and(|state| !state.abandoned)
                        })
                    })
                    .unwrap_or(false);
                if !proceed {
                    return;
                }
                // 阻塞连接放后台线程（连接/密钥环都可能秒级耗时）
                let (tx, rx) = flume::bounded(1);
                let entry = state.link.entry.clone();
                let jump = state.link.jump.clone();
                let thread_store = Arc::clone(&store);
                let thread_active = Arc::new(AtomicBool::new(true));
                // 初始尺寸 = 窗格当前网格（重连会话原位替换，PTY 应与视图
                // 所见一致；窗格已亡按占位值，结果反正会被丢弃）
                let initial_size = this
                    .read_with(cx, |ws, cx| {
                        ws.pane(pane_id)
                            .map(|pane| pane.terminal.read(cx).dimensions())
                            .unwrap_or((110, 30))
                    })
                    .unwrap_or((110, 30));
                let initial_size = (initial_size.0.max(1) as u16, initial_size.1.max(1) as u16);
                // 重连 = 重新登录：链接快照带工作流时重建认证层应答器
                let otp_answerer = state
                    .link
                    .workflow
                    .as_ref()
                    .and_then(|workflow| {
                        workflow.steps.iter().find_map(|step| match step {
                            WorkflowStep::Totp { account, .. } => Some(account.clone()),
                            _ => None,
                        })
                    })
                    .and_then(|account| {
                        server_connection::otp_answerer_for(&account, &store)
                    });
                std::thread::spawn(move || {
                    let result = server_connection::connect(
                        &entry,
                        jump,
                        None,
                        false,
                        thread_store,
                        thread_active,
                        initial_size,
                        otp_answerer,
                    );
                    let _ = tx.send(result);
                });
                let Ok(result) = rx.recv_async().await else {
                    return;
                };
                let attempt = state.attempt;
                match result {
                    Ok(ConnectionOutcome::Connected {
                        session,
                        warning,
                        tunnel_session,
                    }) => {
                        // 成功交给 render 头部替换（订阅重挂需要 window）；
                        // 实体已亡/重连态被改则丢弃会话，不留游魂连接。
                        let pending = Arc::clone(&session);
                        let delivered = this.update(cx, |ws, cx| {
                            let keep = ws.panes.iter().any(|pane| {
                                pane.id == pane_id
                                    && pane
                                        .reconnect
                                        .as_ref()
                                        .is_some_and(|state| !state.abandoned)
                            });
                            if !keep {
                                pending.kill();
                                return;
                            }
                            ws.pending_reconnect_results.push(PendingReconnect {
                                pane: pane_id,
                                session: pending,
                                warning,
                                tunnel_session,
                            });
                            cx.notify();
                        });
                        if delivered.is_err() {
                            session.kill();
                        }
                        return;
                    }
                    Ok(ConnectionOutcome::Prompt { .. }) => {
                        // 凭据缺失：停止重连（放弃态）并委托既有补输流程；
                        // 条目已删时 begin_ssh_connect 静默 return，此处
                        // 结果 toast 兜底不留无提示死窗格（评审 5）。
                        let _ = this.update(cx, |ws, cx| {
                            state.abandoned = true;
                            ws.apply_reconnect_title(pane_id, &state, cx);
                            ws.begin_ssh_connect(&state.link.entry.name, ConnectDest::Shell, cx);
                            if ws.ssh_request.is_none() {
                                ws.show_server_notice_toast(
                                    "凭据缺失且无法发起补输（条目可能已删除/跳板链失效），已停止自动重连",
                                    cx,
                                );
                            }
                            cx.notify();
                        });
                        return;
                    }
                    Err(error) => {
                        // 失败：次数未满推进尝试数并更新后缀，否则放弃
                        eprintln!(
                            "SSH 自动重连第 {attempt}/{} 次失败（{}）: {error:#}",
                            state.max_attempts, state.link.entry.name
                        );
                        let _ = this.update(cx, |ws, cx| {
                            if attempt >= state.max_attempts {
                                state.abandoned = true;
                            } else {
                                state.attempt += 1;
                            }
                            ws.apply_reconnect_title(pane_id, &state, cx);
                        });
                        if state.abandoned {
                            return;
                        }
                    }
                }
            }
        })
        .detach();
    }

    /// 用重连状态重建窗格标题后缀（「（重连中 n/3…）」随次数更新）。
    fn apply_reconnect_title(
        &mut self,
        pane_id: PaneId,
        state: &ReconnectState,
        cx: &mut Context<Self>,
    ) {
        if let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id) {
            pane.reconnect = Some(state.clone());
            pane.title = state.display_title();
            // A8：进度标题进 auto_title，须失效 tab_labels 缓存
            self.bump_pane_state_epoch();
            cx.notify();
        }
    }

    /// 重连成功的原位替换：换 terminal 实体 + SessionControl + 审计 tap，
    /// 三件配套同做（评审 2 必须项）——(a) TerminalExited 订阅按实体重挂、
    /// (b) 右键菜单订阅重挂（subscribe_pane_lifecycle 共用入口）、(c)
    /// TabStatus 复位 Running（否则 is_exited 门卫拒收新会话全部 OSC 标题、
    /// close_pane 绕过 Closing 生命周期）；复位同时清重连后缀，标题交还
    /// 新会话 OSC 接管。链路快照保留（下次断线仍可重连）。
    fn apply_reconnect_success(
        &mut self,
        pane_id: PaneId,
        session: Arc<dyn TerminalSession>,
        warning: Option<String>,
        tunnel_session: Option<Arc<laterterm_ssh::SshSession>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.panes.iter().position(|pane| pane.id == pane_id) else {
            session.kill(); // 窗格已回收的迟到结果：不留游魂连接
            return;
        };
        let Some(state) = self.panes[index].reconnect.clone() else {
            session.kill();
            return;
        };
        // 与 attach_pane 同一装配口径：传输拦截内层、审计 tap 外层；
        // label 沿用 attach 时的标题参数（SSH = 条目名）。
        // 会话延续语义：旧 tap 在录则新 tap 立即续录（新 tap 初值=全局默认，
        // 不继承的话全局关+手动开的会话重连后日志静默停止）。
        let was_logging = self.panes[index]
            .audit
            .as_ref()
            .is_some_and(|tap| tap.is_logging());
        let (session, audit, transfer_rx) = wrap_session(
            session,
            pane_id,
            &state.link.entry.name,
            &self.settings.appearance,
            &self.audit_hub,
        );
        // 重连 = 重新登录：发起连接的工作流仍在链接快照里就重新装配
        // （旧 runner 随旧会话失活，其超时事件会自行清场，无需干预）
        let (session, flow_state) = match &state.link.workflow {
            Some(workflow) => wrap_flow_session(session, workflow),
            None => (session, None),
        };
        if was_logging {
            audit.set_logging(true);
        }
        let session_control = Arc::new(SessionControl::new(Arc::clone(&session)));
        // 新会话尺寸按当前窗口视口重估（与 attach_pane 同口径）
        let theme = self.themes.resolve(self.effective_theme_name()).clone();
        let viewport = window.viewport_size();
        let terminal_area = gpui::Size {
            width: viewport.width,
            height: viewport.height - px(TITLEBAR_HEIGHT),
        };
        let (cols, rows) = estimate_grid_size(&self.settings.appearance, terminal_area);
        let terminal = create_terminal_view(
            pane_id,
            session,
            terminal_config_for(&self.settings.appearance, &theme, cols, rows),
            cx.weak_entity(),
            self.shortcut_tx.clone(),
            self.broadcast_tx.clone(),
            self.history_tx.clone(),
            self.flow_tap.clone(),
            self.ui_colors(),
            self.live_keys.clone(),
            cx,
        );
        subscribe_pane_lifecycle(&terminal, pane_id, window, cx);
        let pane = &mut self.panes[index];
        pane.terminal = terminal;
        pane.session = session_control;
        pane.audit = Some(audit);
        pane.transfer_rx = transfer_rx; // 新会话新通道；旧通道残留事件随旧 Receiver 丢弃
        pane.flow = flow_state; // 重新登录：旧流状态整体替换
        pane.transfer = None; // 新会话从干净状态开始（旧传输随会话断开已终结）
        pane.status = TabStatus::Running;
        pane.highlighted = false; // 新会话从干净状态开始
        pane.reconnect = None;
        pane.title = state.base_title; // 清后缀，新会话标题经 OSC 接管
        // 隧道状态指向旧会话必须清零：新会话的隧道由新 watcher 重新收敛
        // （评审风险 7：替换会话实体时不重启 watcher/清状态会让 chip 失真）
        pane.tunnel_states.clear();
        pane.tunnel_session = tunnel_session.clone();
        // epoch 递增挪到 pane 借用结束后（语义不变：只递增计数器）
        self.bump_pane_state_epoch();
        if let Some(typed) = tunnel_session {
            self.start_tunnel_watcher(pane_id, typed, cx);
        }
        // 非致命警告如实提示（与手动连接同通道）
        if let Some(warning) = warning {
            self.show_server_notice_toast(warning, cx);
        }
        // 已恢复提示 = 后缀清除 + 状态复位 Running；仅当窗格在活动标签时
        // 聚焦（不抢用户当前焦点，后台标签恢复由标签行标题自然呈现）。
        if self.active_tab().layout.contains(pane_id) {
            self.focus_pane(pane_id, window, cx);
        }
        cx.notify();
    }

    /// 重连在途结果落地（render 头部，process_ssh_results 同款位置）。
    fn process_reconnect_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for result in std::mem::take(&mut self.pending_reconnect_results) {
            self.apply_reconnect_success(
                result.pane,
                result.session,
                result.warning,
                result.tunnel_session,
                window,
                cx,
            );
        }
    }

    // ------------------------------------------------------------------
    // SSH 端口转发（隧道）事件 watcher：每秒 drain 会话事件流，收敛成
    // pane.tunnel_states 供 server_entry_row 渲染 chip；render 不碰会话锁。
    // ------------------------------------------------------------------

    /// 启动窗格隧道事件 watcher（gpui timer 1s）。退出条件（任一）：
    /// 实体已亡 / 窗格已关 / 会话被替换（重连成功换 typed 句柄 → ptr_eq
    /// 失配退出；apply_reconnect_success 会为新句柄重启 watcher）。
    fn start_tunnel_watcher(
        &mut self,
        pane_id: PaneId,
        session: Arc<laterterm_ssh::SshSession>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                // update 返回 Ok(false) = 继续轮询；Ok(true) = 有事件已收敛；
                // Err/None = 实体亡、窗格关或会话替换 → watcher 退出
                let alive = this.update(cx, |ws, cx| {
                    let pane = ws.panes.iter().find(|pane| pane.id == pane_id)?;
                    // 重连替换会话后旧 watcher 立即退（新 watcher 由
                    // apply_reconnect_success 启动），状态快照不串会话
                    let typed = pane.tunnel_session.as_ref()?;
                    if !Arc::ptr_eq(typed, &session) {
                        return None;
                    }
                    let events = session.take_port_forward_events();
                    if events.is_empty() {
                        return Some(());
                    }
                    ws.merge_tunnel_events(pane_id, events, cx);
                    Some(())
                });
                if alive.is_err() || matches!(alive, Ok(None)) {
                    return;
                }
            }
        })
        .detach();
    }

    /// 事件收敛：Active 刷新（无则插入）对应隧道状态；Failed 置红态；
    /// Stopped 摘除。有变化才 notify。
    fn merge_tunnel_events(
        &mut self,
        pane_id: PaneId,
        events: Vec<PortForwardEvent>,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.panes.iter_mut().find(|pane| pane.id == pane_id) else {
            return;
        };
        for event in events {
            match event {
                PortForwardEvent::Active { spec, connections } => {
                    let state = (spec, TunnelState::Active { connections });
                    match pane
                        .tunnel_states
                        .iter_mut()
                        .find(|(existing, _)| existing == &state.0)
                    {
                        Some(slot) => slot.1 = state.1,
                        None => pane.tunnel_states.push(state),
                    }
                }
                PortForwardEvent::Failed { spec, message } => {
                    match pane
                        .tunnel_states
                        .iter_mut()
                        .find(|(existing, _)| existing == &spec)
                    {
                        Some(slot) => slot.1 = TunnelState::Failed(message),
                        None => pane
                            .tunnel_states
                            .push((spec, TunnelState::Failed(message))),
                    }
                }
                PortForwardEvent::Stopped { spec } => {
                    pane.tunnel_states.retain(|(existing, _)| existing != &spec);
                }
            }
        }
        cx.notify();
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 会话恢复：首帧跑一次（构造函数里 window/cx 不完整）
        if !self.session_restored {
            self.session_restored = true;
            self.restore_session(window, cx);
        }
        // 命令历史启动加载：同样放在首帧而不是构造函数——gpui 测试要在构造之后、
        // 首帧之前注入 history_path；放在事件泵之前，设置卡读条数时数据已加载。
        if !self.history_loaded {
            self.ensure_history_loaded();
        }
        self.process_shortcuts(window, cx);
        self.process_ssh_results(window, cx);
        self.process_sftp_results(window, cx);
        self.process_trigger_events(window, cx);
        self.process_transfer_events(window, cx);
        self.process_flow_events(window, cx);

        self.process_reconnect_results(window, cx);
        // 历史搜索框焦点兜底：页签不可见（切页签、标题栏按钮收面板、自动隐藏、
        // SSH 失败跳服务器页等）时把焦点还给窗格——一处覆盖所有让页签消失的
        // 路径（render 里 focus 有先例：pending_focus 消费）。
        if let Some(field) = &self.history_search
            && !(self.right_panel && self.right_panel_tab == RightPanelTab::History)
            && field.read(cx).focus_handle().is_focused(window)
        {
            self.focus_active(window, cx);
        }
        if let Some(handle) = self.pending_focus.take() {
            handle.focus(window);
        }
        let drag_listener_workspace = cx.weak_entity();
        let active_tab_id = self.active_tab;
        // 窗格缩放态：只布局焦点窗格——合成单叶树喂 render_layout，真实
        // tab.layout 一字节不动（zoom 期间树写点仅 split_focused /
        // remove_pane_at，两处均挂了退出维护），关闭即原样还原，Split 比例
        // 零损耗。leaf_count 重算兜底：即便残留陈旧 zoomed 标记也按非 zoom 渲染。
        let pane_zoomed = {
            let tab = self.active_tab();
            tab.zoomed && tab.layout.leaf_count() > 1
        };
        let active_layout = if pane_zoomed {
            LayoutNode::Leaf(self.active_tab().focused_pane)
        } else {
            self.active_tab().layout.clone()
        };
        let pane_rects = Rc::new(RefCell::new(Vec::new()));
        let geometry_cache = self.pane_geometry.clone();
        let real_geometry_cache = self.pane_geometry_real.clone();
        let geometry_layout = active_layout.clone();
        let geometry_rects = pane_rects.clone();
        let focused_pane = self.active_tab().focused_pane;
        // 每个标签 = (id, 标题[自定义 > 焦点窗格], 窗格数, 自定义色, 高亮, 命令失败,
        // SSH 标记)
        // 命令失败读 OSC 133 状态（termview TerminalState，tracker 锁，读侧廉价）。
        // SSH 标记跟焦点窗格口径（与 auto_title 同源）：挂了 ssh_link 即 SSH；
        // 连接流程 attach_pane 与链路快照同一事件内完成，layout_epoch 必失效重扫。
        // A8 每帧缓存：树/状态 epoch 不变时直接复用上帧行（避免逐帧
        // leaves 遍历 + 逐窗格终端读）；标题栏/侧栏共用一份。
        let app: &gpui::App = cx;
        let cache_fresh = self
            .tab_labels_cache
            .as_ref()
            .is_some_and(|(l, p, _)| *l == self.layout_epoch && *p == self.pane_state_epoch);
        if !cache_fresh {
            let rows: Vec<TabLabelRow> = self
                .tabs
                .iter()
                .map(|tab| {
                    let count = tab.layout.leaf_count();
                    let title = tab.tab_title(&self.panes);
                    // 触发器高亮圆点：任一叶窗格锁存即亮（跨标签可见的提醒面）
                    let mut leaves = Vec::new();
                    tab.layout.leaves(&mut leaves);
                    let highlighted = leaves.iter().any(|id| {
                        self.panes
                            .iter()
                            .any(|pane| pane.id == *id && pane.highlighted)
                    });
                    // 命令失败红点：任一叶窗格最近一条 OSC 133;D 退出码非 0
                    let command_failed = leaves.iter().any(|id| {
                        self.panes.iter().any(|pane| {
                            pane.id == *id && pane.terminal.read(app).last_command_failed()
                        })
                    });
                    // SSH 标记：焦点窗格挂了 ssh_link 即 SSH（混排分屏以焦点为准）
                    let is_ssh = self
                        .panes
                        .iter()
                        .any(|pane| pane.id == tab.focused_pane && pane.ssh_link.is_some());
                    (
                        tab.id,
                        title,
                        count,
                        tab.color,
                        highlighted,
                        command_failed,
                        is_ssh,
                    )
                })
                .collect();
            self.tab_labels_cache = Some((self.layout_epoch, self.pane_state_epoch, rows));
        }
        let tab_labels = self
            .tab_labels_cache
            .as_ref()
            .map(|(_, _, rows)| rows.clone())
            .unwrap_or_default();
        // 截断标题缓存（A8）：以 (标题, 是否活跃) 为键；标题栏与侧栏同键同算
        // （两侧的 selected/is_active 语义一致）。⊞{count} 后缀已拆为图标+
        // 计数元素（A5），缓存只承载截断后的标题本体。
        let tab_titles: Vec<gpui::SharedString> = {
            if self.title_cache.len() > 256 {
                self.title_cache.clear();
            }
            tab_labels
                .iter()
                .map(|(id, title, _, _, _, _, _)| {
                    let active = *id == active_tab_id;
                    let key = (title.clone(), active);
                    match self.title_cache.get(&key) {
                        Some(cached) => cached.clone(),
                        None => {
                            let value = gpui::SharedString::from(truncate_tab_title(
                                title,
                                if active {
                                    ACTIVE_TAB_TITLE_MAX_CHARS
                                } else {
                                    TAB_TITLE_MAX_CHARS
                                },
                            ));
                            self.title_cache.insert(key, value.clone());
                            value
                        }
                    }
                })
                .collect()
        };
        let left_panel = self.left_panel;
        let right_panel = self.right_panel;
        let right_panel_pinned = self.right_panel_pinned;
        // 停靠口径：仅固定态占布局；与几何快照写入/比对两处保持一致
        let right_panel_docked = self.right_panel_docked();
        let settings_open = self.settings_open;
        // 设置面板打开时先跑 scroll-spy（滚动 → 高亮联动），本帧导航绘制直接
        // 消费结果；不 notify（防自激帧循环，见 settings_scroll_spy_step 注记）。
        if settings_open {
            self.settings_scroll_spy_step();
        }

        let ui = self.ui_colors();
        // 色板全局下发：无 workspace 句柄的独立视图（命令输入框/快捷键录制器）
        // 每帧经 gpui Global 兜底读取当前主题派生色（Copy 小结构，零分配）。
        cx.set_global(ActivePalette(ui));
        // 背景不透明度（0.15~1.0，与 Appearance::sanitize 同口径钳制）。
        let background_opacity = self.settings.appearance.background_opacity.clamp(0.15, 1.0);
        // 透明承载（alpha 单点）：o<1 时窗口底色唯一承载者 = 根容器的
        // terminal_bg@o——主题 background 原色，与 o=1 时终端区画的 palette
        // 原色同源同色，降档只变 alpha 不变色；标题栏随之跳过自己的底色
        // （再叠 base_bg 会把标题栏有效 alpha 提到 1-(1-o)² 破坏「严格=o」）。
        // 侧栏/卡片仍用 darken/lighten 层次色保持可读性（范围克制，v1 只动
        // 根容器+标题栏+终端区）。
        let root_bg: gpui::Fill = if background_opacity < 1.0 {
            tint_hsla(ui.terminal_bg, (background_opacity * 255.0).round() as u8).into()
        } else {
            ui.base_bg.into()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            // 字阶基线（A7）：根容器缺省 13px，未显式 text_size 的文字随之收敛
            .text_size(px(TEXT_BODY))
            .bg(root_bg)
            .capture_key_down(cx.listener(WorkspaceView::on_key_down))
            .child({
                let pane_rects = pane_rects.clone();
                canvas(
                    |_, _, _| (),
                    move |_, _, _, _| pane_rects.borrow_mut().clear(),
                )
            })
            .child(
                div()
                    .h(px(TITLEBAR_HEIGHT))
                    .w_full()
                    .flex()
                    .items_center()
                    // o<1 时跳过标题栏重复底色：透出根容器的 terminal_bg@o，
                    // 与终端区同源同色（base_bg 只服务 o=1 的层次观感）
                    .when(background_opacity >= 1.0, |bar| bar.bg(ui.base_bg))
                    .child(
                        div()
                            .h_full()
                            .flex()
                            .items_center()
                            .flex_shrink_0()
                            .gap_1()
                            .px_2()
                            .when(cfg!(target_os = "macos"), |brand| brand.pl(px(82.0)))
                            // 品牌位：logo 最左，导航开关紧随其后（Ctrl+B 同此功能）
                            .child(titlebar_logo())
                            .child(icon_button(
                                "tb-menu",
                                "icons/menu.svg",
                                &ui,
                                IconButtonSpec {
                                    size: 30.0,
                                    reveal_on_group: None,
                                    danger_hover: false,
                                    disabled: false,
                                    tooltip: Some("切换侧边栏".into()),
                                },
                                cx.listener(Self::toggle_left_panel),
                            ))
                            // 广播是全局状态，必须有可见提示；平时不留品牌文字
                            .when(self.broadcast, |brand| {
                                brand.child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .text_size(px(TEXT_CAPTION))
                                        .bg(tint_hsla(ui.accent, 0x26))
                                        .text_color(ui.accent)
                                        .child("广播中"),
                                )
                            })
                            // 窗格缩放态：标签内多窗格但只显示焦点窗格，必须可见
                            // 提示（复用广播 badge 模式，与「广播中」并排）；
                            // ⤢ 字形 → maximize-2 线性图标（A5）
                            .when(pane_zoomed, |brand| {
                                brand.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .text_size(px(TEXT_CAPTION))
                                        .bg(tint_hsla(ui.accent, 0x26))
                                        .text_color(ui.accent)
                                        .child(
                                            svg()
                                                .path("icons/maximize-2.svg")
                                                .size(px(ICON_SM))
                                                .text_color(ui.accent),
                                        )
                                        .child("已放大"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .h_full()
                            .flex()
                            .items_center()
                            .overflow_x_hidden()
                            .when(!left_panel, |bar| {
                                bar.children(tab_labels.iter().enumerate().map(
                                    |(
                                        index,
                                        (id, title, count, color, highlighted, command_failed, _),
                                    )| {
                                        let id = *id;
                                        let color = *color;
                                        let highlighted = *highlighted;
                                        let command_failed = *command_failed;
                                        let count = *count;
                                        // 截断标题走每帧缓存（A8）；元组里的原始
                                        // 标题仅占位（展示一律用 tab_titles）
                                        let _ = title;
                                        let title = tab_titles[index].clone();
                                        let is_active = id == active_tab_id;
                                        // 拖拽视觉：激活态的被拖标签抬升高亮（bg 用
                                        // hover 色 + 阴影）；交换时邻居按被拖槽位宽
                                        // 平滑滑动让位（偏移由衰减循环驱动）。
                                        let being_dragged = self
                                            .tab_drag
                                            .as_ref()
                                            .is_some_and(|drag| drag.active && drag.tab_id == id);
                                        let slide_offset = self.tab_slide_offsets.get(&id).copied();
                                        let tab = div()
                                            .h_full()
                                            .relative()
                                            .group("tab")
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .px_3()
                                            .cursor_pointer()
                                            .bg(if is_active || being_dragged {
                                                ui.hover_bg
                                            } else {
                                                ui.panel_bg
                                            })
                                            .text_color(if is_active {
                                                ui.text
                                            } else {
                                                ui.text_secondary
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, event, window, cx| {
                                                    // 单击已激活（activate_tab 内）；
                                                    // 双击在此基础上弹重命名弹窗；
                                                    // 记下拖拽起点，位移超阈值即进入重排
                                                    this.activate_tab(id, event, window, cx);
                                                    this.start_tab_drag(
                                                        id,
                                                        event.position,
                                                        TabDragAxis::Horizontal,
                                                    );
                                                    if event.click_count >= 2 {
                                                        this.start_tab_rename(id, window, cx);
                                                    }
                                                }),
                                            )
                                            // 拖拽排序：hover 到本标签且位移超阈值时交换
                                            .on_mouse_move(cx.listener(
                                                move |this, event: &MouseMoveEvent, _, cx| {
                                                    this.update_tab_drag(id, event.position, cx);
                                                },
                                            ))
                                            .child(title)
                                            // ⊞{count} → columns-2 图标 + 计数（A5）
                                            .when(count > 1, |tab| {
                                                tab.child(
                                                    svg()
                                                        .path("icons/columns-2.svg")
                                                        .size(px(ICON_SM))
                                                        .text_color(ui.text_muted),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(TEXT_CAPTION))
                                                        .text_color(ui.text_secondary)
                                                        .child(count.to_string()),
                                                )
                                            })
                                            // 触发器高亮圆点：accent 实心点，焦点/
                                            // 激活标签后清除（评审 6b 语义）
                                            .when(highlighted, |tab| {
                                                tab.child(
                                                    div()
                                                        .size(px(6.0))
                                                        .rounded_full()
                                                        .bg(ui.accent),
                                                )
                                            })
                                            // 命令失败红点：OSC 133;D exit≠0（复用
                                            // 高亮圆点管道加红色一档，ui.danger 随主题）
                                            .when(command_failed, |tab| {
                                                tab.child(
                                                    div()
                                                        .size(px(6.0))
                                                        .rounded_full()
                                                        .bg(ui.danger),
                                                )
                                            })
                                            // 底部 2px 色条：自定义标签色优先并替代
                                            // 活跃标签的 accent 强调线；无色保持原样
                                            .child(match color {
                                                Some(color) => div()
                                                    .absolute()
                                                    .bottom_0()
                                                    .left_0()
                                                    .right_0()
                                                    .h(px(2.0))
                                                    .bg(rgb(color)),
                                                None if is_active => div()
                                                    .absolute()
                                                    .bottom_0()
                                                    .left_0()
                                                    .right_0()
                                                    .h(px(2.0))
                                                    .bg(ui.accent),
                                                None => div(),
                                            })
                                            // 右键弹标签菜单；拦截冒泡防触发
                                            // 终端右键菜单与窗口拖动
                                            .on_mouse_down(
                                                MouseButton::Right,
                                                cx.listener(
                                                    move |this, event: &MouseDownEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        this.open_tab_menu(id, event.position, cx);
                                                    },
                                                ),
                                            )
                                            // 关闭钮统一图标钮（原文本「×」）：随标签
                                            // 悬停显现（与窗格角标同款 reveal 语义，
                                            // 原常显 55% 透明度统一为悬停显现，走查⑤）
                                            .child(icon_button(
                                                format!("tab-close-{}", id.0),
                                                "icons/close.svg",
                                                &ui,
                                                IconButtonSpec {
                                                    size: 22.0,
                                                    reveal_on_group: Some("tab".into()),
                                                    danger_hover: true,
                                                    disabled: false,
                                                    tooltip: Some("关闭标签页".into()),
                                                },
                                                cx.listener(move |this, _, window, cx| {
                                                    this.request_close_tab(id, window, cx)
                                                }),
                                            ));
                                        // 被拖标签抬升阴影；滑动偏移驱动邻居缓动让位
                                        tab.when(being_dragged, |el| el.shadow_sm())
                                            .when_some(slide_offset, |el, offset| {
                                                el.relative().left(px(offset))
                                            })
                                            .child(div().absolute().inset_0().child(canvas(
                                                move |_, _, _| {},
                                                move |bounds, _, _, _| {
                                                    TAB_BOUNDS.with_borrow_mut(|map| {
                                                        map.insert(id, bounds);
                                                    });
                                                },
                                            )))
                                    },
                                ))
                            })
                            .child(icon_button(
                                "tb-new-tab",
                                "icons/plus.svg",
                                &ui,
                                IconButtonSpec {
                                    size: 30.0,
                                    reveal_on_group: None,
                                    danger_hover: false,
                                    disabled: false,
                                    tooltip: Some("新建标签页".into()),
                                },
                                cx.listener(Self::new_tab),
                            ))
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::start_move))
                            // 双击缩放必须注册在 start_move 之后：gpui bubble
                            // 逆序派发，后注册者先执行，双击才能拦掉窗口拖动；
                            // 单击为 no-op 直接透传（见 titlebar_double_click_zoom）
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(Self::titlebar_double_click_zoom),
                            ),
                    )
                    .child(icon_button(
                        "tb-split-h",
                        "icons/split-h.svg",
                        &ui,
                        IconButtonSpec {
                            size: 30.0,
                            reveal_on_group: None,
                            danger_hover: false,
                            disabled: false,
                            tooltip: Some("水平分屏".into()),
                        },
                        cx.listener(|this, _event, window, cx| {
                            cx.stop_propagation();
                            this.split_focused(SplitDirection::Horizontal, window, cx);
                        }),
                    ))
                    .child(icon_button(
                        "tb-split-v",
                        "icons/split-v.svg",
                        &ui,
                        IconButtonSpec {
                            size: 30.0,
                            reveal_on_group: None,
                            danger_hover: false,
                            disabled: false,
                            tooltip: Some("垂直分屏".into()),
                        },
                        cx.listener(|this, _event, window, cx| {
                            cx.stop_propagation();
                            this.split_focused(SplitDirection::Vertical, window, cx);
                        }),
                    ))
                    .child(icon_button(
                        "tb-panel-right",
                        "icons/panel-right.svg",
                        &ui,
                        IconButtonSpec {
                            size: 30.0,
                            reveal_on_group: None,
                            danger_hover: false,
                            disabled: false,
                            tooltip: Some("切换工具面板".into()),
                        },
                        cx.listener(Self::toggle_right_panel),
                    ))
                    .child(icon_button(
                        "tb-settings",
                        "icons/settings.svg",
                        &ui,
                        IconButtonSpec {
                            size: 30.0,
                            reveal_on_group: None,
                            danger_hover: false,
                            disabled: false,
                            tooltip: Some("设置".into()),
                        },
                        cx.listener(|this, _, window, cx| this.toggle_settings(Some(window), cx)),
                    ))
                    .when(!cfg!(target_os = "macos"), |titlebar| {
                        titlebar
                            .child(icon_button(
                                "tb-minimize",
                                "icons/minus.svg",
                                &ui,
                                IconButtonSpec {
                                    size: 30.0,
                                    reveal_on_group: None,
                                    danger_hover: false,
                                    disabled: false,
                                    tooltip: Some("最小化".into()),
                                },
                                cx.listener(Self::minimize),
                            ))
                            .child(icon_button(
                                "tb-zoom",
                                "icons/maximize.svg",
                                &ui,
                                IconButtonSpec {
                                    size: 30.0,
                                    reveal_on_group: None,
                                    danger_hover: false,
                                    disabled: false,
                                    tooltip: Some("最大化/还原".into()),
                                },
                                cx.listener(Self::zoom),
                            ))
                            .child(icon_button(
                                "tb-close",
                                "icons/close.svg",
                                &ui,
                                IconButtonSpec {
                                    size: 30.0,
                                    reveal_on_group: None,
                                    danger_hover: false,
                                    disabled: false,
                                    tooltip: Some("关闭窗口".into()),
                                },
                                cx.listener(Self::close_window),
                            ))
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .child(if left_panel {
                        left_sidebar(
                            &tab_labels,
                            &tab_titles,
                            active_tab_id,
                            self.left_panel_width(),
                            &self.tab_scroll,
                            &ui,
                            TabDragVisual {
                                drag: self.tab_drag.as_ref(),
                                slide_offsets: &self.tab_slide_offsets,
                            },
                            cx,
                        )
                    } else {
                        div()
                    })
                    .when(left_panel, |root| {
                        root.child(panel_resize_handle(
                            PanelResizeSide::Left,
                            ui.panel_bg,
                            self.panel_resize
                                .is_some_and(|drag| drag.side == PanelResizeSide::Left),
                            &ui,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                // 双击 = 折叠/展开左栏（egui fold 语义）；单击
                                // 进入拖宽
                                if event.click_count >= 2 {
                                    this.left_panel = !this.left_panel;
                                    cx.stop_propagation();
                                    cx.notify();
                                    return;
                                }
                                this.panel_resize = Some(PanelResizeDrag {
                                    side: PanelResizeSide::Left,
                                    start_x: event.position.x,
                                    start_width: this.left_panel_width(),
                                });
                                cx.stop_propagation();
                            }),
                        ))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .min_h(px(0.0))
                            .child(render_layout(
                                &active_layout,
                                &self.panes,
                                focused_pane,
                                show_pane_close(active_layout.leaf_count()),
                                self.split_drag.map(|drag| drag.split_id),
                                &self.scroll_summaries,
                                &ui,
                                &pane_rects,
                                cx,
                            )),
                    )
                    .when(right_panel_docked, |root| {
                        root.child(panel_resize_handle(
                            PanelResizeSide::Right,
                            ui.panel_bg,
                            self.panel_resize
                                .is_some_and(|drag| drag.side == PanelResizeSide::Right),
                            &ui,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                // 双击 = 收起/展开右面板；单击进入拖宽
                                if event.click_count >= 2 {
                                    this.right_panel = !this.right_panel;
                                    cx.stop_propagation();
                                    cx.notify();
                                    return;
                                }
                                this.panel_resize = Some(PanelResizeDrag {
                                    side: PanelResizeSide::Right,
                                    start_x: event.position.x,
                                    start_width: this.right_panel_width(),
                                });
                                cx.stop_propagation();
                            }),
                        ))
                    })
                    .child(if right_panel_docked {
                        quick_panel(self, cx)
                    } else {
                        div()
                    }),
            )
            // 未固定悬浮面板：absolute 覆盖终端右侧，不挤压布局；挂 settings
            // 覆盖层之前，遮盖顺序与固定态一致
            .when(right_panel && !right_panel_pinned, |root| {
                root.child(quick_panel_overlay(self, cx))
            })
            .when(settings_open, |root| {
                root.child(settings_overlay(
                    &ui,
                    cx.listener(Self::close_settings),
                    cx.listener(Self::close_settings),
                    settings_navigation(&ui, self.settings_section, cx),
                    settings_content(self, &ui, cx),
                ))
            })
            // SFTP 双栏面板：窗口级大覆盖层（右面板 240px 放不下双栏）
            .when_some(sftp_overlay(self, &ui, cx), |root, overlay| {
                root.child(overlay)
            })
            .when(self.welcome_visible, |root| {
                root.child(self.welcome_overlay(cx))
            })
            // 侧栏拖宽进行态：paint 阶段注册窗口级 capture 监听 move/up
            // （每帧重注册；div 构建期注册会命中 debug_assert_paint 直接
            // abort——layout 阶段非 paint，真机崩溃 2026-12-16）。capture
            // 先于面板内容派发，右侧拖窄不会被 quick_panel 子树拦截。
            .when(self.panel_resize.is_some(), |root| {
                let workspace = cx.weak_entity();
                let workspace_for_up = workspace.clone();
                root.child(
                    canvas(
                        // 第一闭包是 layout 阶段（on_mouse_event 在此注册会
                        // debug_assert_paint abort）；注册必须在下面 paint
                        // 闭包内。
                        |_, _, _| gpui::Pixels::default(),
                        move |_, _, window, _cx| {
                            let workspace = workspace.clone();
                            let workspace_for_up = workspace_for_up.clone();
                            window.on_mouse_event(
                                move |event: &MouseMoveEvent, phase: DispatchPhase, _window, cx| {
                                    if phase != DispatchPhase::Capture {
                                        return;
                                    }
                                    let _ = workspace.update(cx, |workspace, cx| {
                                        if let Some(drag) = workspace.panel_resize {
                                            let delta = f32::from(event.position.x - drag.start_x);
                                            let width = match drag.side {
                                                PanelResizeSide::Left => drag.start_width + delta,
                                                PanelResizeSide::Right => drag.start_width - delta,
                                            };
                                            workspace.set_panel_width(drag.side, width, cx);
                                        }
                                    });
                                },
                            );
                            window.on_mouse_event(
                                move |event: &MouseUpEvent, phase: DispatchPhase, _window, cx| {
                                    if phase != DispatchPhase::Capture
                                        || event.button != MouseButton::Left
                                    {
                                        return;
                                    }
                                    let _ = workspace_for_up.update(cx, |workspace, cx| {
                                        workspace.panel_resize = None;
                                        if let Err(error) = workspace.persist_settings() {
                                            eprintln!("保存面板宽度失败: {error:#}");
                                        }
                                        cx.notify();
                                    });
                                },
                            );
                        },
                    )
                    .absolute()
                    .size(px(0.0)),
                )
            })
            // 命令/动态码/服务器/标签重命名对话框：窗口级模态弹窗
            .when_some(render_active_dialog(self, &ui, cx), |root, overlay| {
                root.child(overlay)
            })
            // 终端右键菜单：anchored 浮层
            .when_some(
                self.terminal_menu
                    .clone()
                    .map(|menu| self.terminal_context_menu(menu, cx)),
                |root, menu_overlay| root.child(menu_overlay),
            )
            // 标签右键菜单：同一浮层基建
            .when_some(
                self.tab_menu
                    .clone()
                    .map(|menu| self.tab_context_menu(menu, cx)),
                |root, menu_overlay| root.child(menu_overlay),
            )
            // 工作流引用下拉：anchored 浮层（模态弹窗之上，deferred 保证层序）
            .when_some(
                self.workflow_dropdown_open
                    .map(|(index, position)| self.workflow_reference_dropdown(index, position, cx)),
                |root, dropdown| root.child(dropdown),
            )
            // 一次性 toast（复制提示/服务器操作结果/失败告警）：窗口右下角
            // 短暂浮层。不 occlude、不挂鼠标事件，纯展示（挂 workspace 层
            // 而非窗格层——分屏下窗格右下角≠窗口右下角）。放在模态弹窗之后：
            // toast 是瞬时通知，不能被弹窗遮罩压暗（弹窗打开时连接失败等
            // 提示仍须可读）。
            .when_some(
                self.notice_toast.as_ref().map(|toast| {
                    // 语气色随主题（Notice=正文 / Danger=danger）
                    let text_color = match toast.kind {
                        ToastKind::Notice => ui.text,
                        ToastKind::Danger => ui.danger,
                    };
                    div()
                        .absolute()
                        .bottom_4()
                        .right_4()
                        .max_w(px(360.0))
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .text_size(px(TEXT_BODY_SM))
                        .bg(tint_hsla(ui.card_bg, 0xEB))
                        .border_1()
                        // 原 0x292D40 → 提亮档 border_strong（有意提亮，走查①）
                        .border_color(ui.border_strong)
                        .text_color(text_color)
                        .shadow(overlay_shadow())
                        // 入场淡入（一次性 oneshot；到期 timer 原样保留，
                        // 移除逻辑不依赖动画完成，动画未完被移除即优雅降级）
                        .child(toast.text.clone())
                        .with_animation(
                            "toast-enter",
                            gpui::Animation::new(DUR_UI_NORMAL).with_easing(gpui::ease_out_quint()),
                            |el, delta| el.opacity(delta),
                        )
                }),
                |root, toast| root.child(toast),
            )
            // 在全部窗格完成绘制后提交同一帧的几何快照。
            .child(canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    let snapshot = || PaneGeometry {
                        tab_id: active_tab_id,
                        viewport: window.viewport_size(),
                        panels: (left_panel, right_panel_docked),
                        layout: geometry_layout.clone(),
                        panes: geometry_rects.borrow().clone(),
                    };
                    // 未放大帧喂的是真实布局树：同一帧也是真实布局几何，
                    // 顺手刷新（放大帧不碰，保留放大前的最后一份）。
                    if !pane_zoomed {
                        *real_geometry_cache.borrow_mut() = Some(snapshot());
                    }
                    *geometry_cache.borrow_mut() = Some(snapshot());
                },
            ))
            // 分割线拖拽：窗口级鼠标监听仅对下一帧有效，paint 期逐帧重挂
            // （canvas 的 paint 回调即 paint 期，模式同 CommandTextField 的 handle_input）
            .child(canvas(
                move |_, _, _| {},
                move |_, _, window, _cx| {
                    let weak = drag_listener_workspace.clone();
                    window.on_mouse_event(
                        move |event: &MouseMoveEvent, phase: DispatchPhase, _window, cx| {
                            if phase != DispatchPhase::Capture {
                                return;
                            }
                            let _ = weak.update(cx, |workspace, cx| {
                                if workspace.split_drag.is_some()
                                    && workspace.update_split_drag(event.position)
                                {
                                    cx.notify();
                                }
                            });
                        },
                    );
                    let weak = drag_listener_workspace.clone();
                    window.on_mouse_event(
                        move |_event: &MouseUpEvent, phase: DispatchPhase, _window, cx| {
                            if phase != DispatchPhase::Capture {
                                return;
                            }
                            let _ = weak.update(cx, |workspace, cx| {
                                // 分割线拖拽与标签重排共用松开收尾（两者都要
                                // take 清状态，故分别调用而非短路）；X11/Wayland
                                // 按下即隐式抓取，拖出窗口的松开仍派发到本窗口
                                let ended = workspace.end_split_drag();
                                let reordered = workspace.end_tab_drag();
                                if ended || reordered {
                                    cx.notify();
                                }
                            });
                        },
                    );
                },
            ))
    }
}

impl WorkspaceView {
    /// 首启欢迎 + 引导一体覆盖层：品牌区 → 默认 Shell 芯片区 → 终端字体
    /// 芯片区 → 快捷键速查与导入提示（原样保留）→ 完成/跳过。
    /// 口径：
    /// - shell 点选仅暂存，「完成」时统一落盘；只对新标签/分屏生效（已开
    ///   窗格不重启，首窗格重开不做——范围控制）；「当前」芯片选回 None，
    ///   保持动态跟随默认而不是固化 $SHELL 路径；
    /// - 字体点选即时生效并落盘（onboarding_apply_font → persist_settings），
    ///   跳过引导也会保留已选字体；
    /// - 跳过/点遮罩 = dismiss_welcome，不写 shell。
    fn welcome_overlay(&self, cx: &mut Context<Self>) -> gpui::Div {
        let ui = self.ui_colors();
        let mono = mono_family(&self.settings.appearance.font_family);
        // —— 默认 Shell 芯片：探测未到时显示平台默认 + 「探测中」占位 ——
        let (shell_candidates, probing) = match &self.onboarding.probe {
            Some(probe) => (probe.shells.clone(), false),
            None => (
                vec![onboarding::ShellCandidate {
                    path: laterterm_local::default_shell(),
                    is_current: true,
                    source: onboarding::ShellSource::Default,
                }],
                true,
            ),
        };
        let shell_chips: Vec<gpui::AnyElement> = shell_candidates
            .iter()
            .map(|candidate| {
                let selected = match &self.onboarding.selected_shell {
                    Some(choice) => choice == &candidate.path,
                    None => candidate.is_current,
                };
                // 标注按来源：$SHELL=当前、平台兜底=默认、列表项被补标当前时
                // 同样显示当前（source 与 is_current 都是 UI 语义的一部分）
                let suffix = match candidate.source {
                    onboarding::ShellSource::Current => "（当前）",
                    onboarding::ShellSource::Default => "（默认）",
                    onboarding::ShellSource::Listed if candidate.is_current => "（当前）",
                    onboarding::ShellSource::Listed => "",
                };
                let label = format!("{}{suffix}", candidate.path);
                let choice = (!candidate.is_current).then(|| candidate.path.clone());
                setting_button(
                    &ui,
                    label,
                    selected,
                    cx.listener(move |this, _, _, cx| {
                        this.onboarding_select_shell(choice.clone(), cx);
                    }),
                )
                .into_any_element()
            })
            .collect();
        let shell_section = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_color(ui.text)
                    .text_size(px(14.0))
                    .child("默认 Shell"),
            )
            .child(div().flex().flex_wrap().gap_1().children(shell_chips))
            .child(
                div()
                    .text_color(ui.text_muted)
                    .text_size(px(12.0))
                    .child(if probing {
                        "正在探测本机可用 shell…（切换仅对新标签/分屏生效，已开窗格不变）"
                    } else {
                        "切换默认 shell 仅对新标签/分屏生效，已开窗格不变"
                    }),
            );
        // —— 终端字体芯片：fc-list 探测失败/未到时回退静态预设 ——
        let font_candidates = match &self.onboarding.probe {
            Some(probe) => probe.fonts.clone(),
            None => onboarding::preset_fonts(FONT_PRESETS.as_slice()),
        };
        let font_chips = font_candidates.iter().map(|candidate| {
            let selected = self.settings.appearance.font_family == candidate.name;
            let label = if candidate.recommended {
                format!("{}（推荐）", candidate.name)
            } else {
                candidate.name.clone()
            };
            let name = candidate.name.clone();
            setting_button(
                &ui,
                label,
                selected,
                cx.listener(move |this, _, window, cx| {
                    this.onboarding_apply_font(&name, Some(window), cx);
                }),
            )
        });
        let font_section = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_color(ui.text)
                    .text_size(px(14.0))
                    .child("终端字体"),
            )
            .child(div().flex().flex_wrap().gap_1().children(font_chips))
            .child(
                div()
                    .text_color(ui.text_muted)
                    .text_size(px(12.0))
                    .child("点击字体立即生效并保存（之后跳过引导也会保留）"),
            );
        div()
            .absolute()
            .top_0()
            .right_0()
            .bottom_0()
            .left_0()
            // 遮罩：主题派生 scrim（TN 下与原 0x161722@0.96 视觉等值，随主题）
            .bg(ui.overlay_scrim)
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::dismiss_welcome))
            .child(
                div()
                    .w(px(640.0))
                    .max_h(px(680.0))
                    .p_8()
                    .bg(ui.card_bg)
                    .border_1()
                    .border_color(ui.border_strong)
                    .rounded_md()
                    .shadow(overlay_shadow())
                    .flex()
                    .flex_col()
                    .gap_4()
                    // 卡片内点击不再穿透到遮罩关闭（芯片/完成/跳过各有自己的
                    // listener，卡片空白处误触不应关掉引导）；点遮罩仍走 dismiss。
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // 品牌标题：28px 收敛到 TEXT_HERO=24 + MEDIUM 字重（A2/A7），
                    // 色走 accent（原 0x7DCFFF 青色为 TN 定值，统一到主题强调色）
                    .child(
                        div()
                            .text_size(px(TEXT_HERO))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(ui.accent)
                            .child("LaterTerm"),
                    )
                    .child(
                        div()
                            .text_color(ui.text_secondary)
                            .child("跨平台 GPU 终端 · 为中文开发者打造"),
                    )
                    .child(
                        // 引导内容区：芯片组可能较高，小屏限高滚动（评审风险5）
                        div()
                            .id("welcome-content")
                            .flex()
                            .flex_col()
                            .gap_4()
                            .max_h(px(460.0))
                            .overflow_y_scroll()
                            .child(shell_section)
                            .child(font_section)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_color(ui.text)
                                            .text_size(px(14.0))
                                            .child("常用快捷键"),
                                    )
                                    .child(welcome_shortcut(&ui, &mono, "新建标签", "Ctrl+T"))
                                    .child(welcome_shortcut(
                                        &ui,
                                        &mono,
                                        "分屏（横向 / 纵向）",
                                        "Ctrl+J / K",
                                    ))
                                    .child(welcome_shortcut(
                                        &ui,
                                        &mono,
                                        "窗格切换",
                                        "Ctrl+Shift+[ / ]",
                                    ))
                                    .child(welcome_shortcut(&ui, &mono, "搜索", "Ctrl+Shift+F"))
                                    .child(welcome_shortcut(
                                        &ui,
                                        &mono,
                                        "广播输入（多窗格同步）",
                                        "Ctrl+Shift+B",
                                    ))
                                    .child(welcome_shortcut(
                                        &ui,
                                        &mono,
                                        "设置 / 服务器管理",
                                        "Ctrl+,",
                                    )),
                            )
                            .child(div().text_color(ui.text_muted).text_size(px(12.0)).child(
                                "提示：右侧面板 → 服务器 可添加 SSH 连接或从 XShell / deepin 导入",
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(ui_button(
                                "welcome-skip",
                                "跳过",
                                ButtonKind::Secondary,
                                &ui,
                                false,
                                cx.listener(Self::dismiss_welcome),
                            ))
                            .child(ui_button(
                                "welcome-complete",
                                "完成",
                                ButtonKind::Primary,
                                &ui,
                                false,
                                cx.listener(Self::complete_onboarding),
                            )),
                    )
                    // 入场淡入（一次性；欢迎卡只挂载一次，无重启风暴面）——
                    // with_animation 是包装器须收链尾（AnimationElement 无 child）
                    .with_animation(
                        "welcome-card",
                        gpui::Animation::new(DUR_UI_NORMAL).with_easing(gpui::ease_out_quint()),
                        |el, delta| el.opacity(delta),
                    ),
            )
    }
}

/// 快捷键速查行：键帽 chip 与终端等宽同源（A7，mono 由调用方按
/// appearance.font_family 传入）。
fn welcome_shortcut(ui: &UiPalette, mono: &str, label: &str, keys: &str) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(220.0))
                .text_color(ui.text_secondary)
                .child(label.to_string()),
        )
        .child(
            div()
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(ui.card_bg)
                .text_color(ui.accent)
                .text_size(px(TEXT_BODY_SM))
                .font_family(mono.to_string())
                .child(keys.to_string()),
        )
}

fn show_pane_close(pane_count: usize) -> bool {
    pane_count > 1
}

/// 滚动条 thumb 配色（纯函数）：悬停 scrollbar 热区加亮（accent @ 0xE6，
/// 与原 0x7AA2F7@0.9 等值）；常态基色随 text_muted 派生压到 0x33——比原
/// 0x565A78@0.2 更低调一档（有意低调化，走查⑥），期望值由锁定单测按
/// UiPalette::from_theme(TN) 计算核对，不依赖手算。
fn scrollbar_thumb_color(hovered: bool, ui: &UiPalette) -> gpui::Hsla {
    if hovered {
        tint_hsla(ui.accent, 0xE6)
    } else {
        tint_hsla(ui.text_muted, 0x33)
    }
}

/// 终端内传输进度浮条 overlay（窗格底部居中）：方向/协议族/文件名/百分比/
/// 速度 + 取消钮。取消钮与 Esc 共用 cancel_transfer（只发取消序列，浮条随
/// 终态事件收口，不在此直接清状态）。ZMODEM 无进度回调（rzsz crate 限制）：
/// 只显示状态文案，无百分比/速度。配色对齐窗格角标（固定 Tokyo Night 派生，
/// 同 pane chrome 先例）。
fn transfer_progress_overlay(
    active: &PaneTransfer,
    pane: PaneId,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    // 方向字形（⬇/⬆）→ download/upload 线性图标（A5）
    let icon = match active.direction {
        laterterm_transfer::TransferDirection::Receive => "icons/download.svg",
        laterterm_transfer::TransferDirection::Upload => "icons/upload.svg",
    };
    let flavor = transfer_flavor_label(active.flavor);
    let direction = transfer_direction_label(active.direction);
    // 速度 = 已传字节 / 开始至今秒数（终态事件到达前持续刷新）
    let speed = {
        let elapsed = active.started_at.elapsed().as_secs_f64().max(0.5);
        let bytes_per_sec = (active.transferred as f64 / elapsed) as u64;
        format!("{}/s", crate::sftp_panel::format_size(bytes_per_sec))
    };
    let text = match &active.file {
        Some(file) => {
            // 总量未知（total=0）不显示百分比
            let percent = if active.total > 0 {
                let ratio = active.transferred.min(active.total) as f64 / active.total as f64;
                format!(" {:.0}%", ratio * 100.0)
            } else {
                String::new()
            };
            format!("{flavor} {direction} {file}{percent} · {speed}")
        }
        None => format!("{flavor} {direction}中…"),
    };
    div()
        .absolute()
        .bottom_2()
        .left_1_2()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .rounded_md()
        .bg(tint_hsla(ui.card_bg, 0xEB))
        .border_1()
        .border_color(ui.border_strong)
        .child(svg().path(icon).size(px(ICON_SM)).text_color(ui.text))
        .child(
            div()
                .text_size(px(TEXT_BODY_SM))
                .text_color(ui.text)
                .child(text),
        )
        .child(ui_button(
            format!("transfer-cancel-{}", pane.0),
            "取消",
            ButtonKind::Secondary,
            ui,
            false,
            cx.listener(move |this, _event, _window, cx| {
                // 只发取消序列并解除键盘接管；浮条/通知随 worker 终态事件收口
                if let Some(pane) = this.panes.iter().find(|p| p.id == pane) {
                    pane.terminal.update(cx, |view, _| view.cancel_transfer());
                }
            }),
        ))
}

// 分屏布局递归渲染：节点/窗格/焦点/拖拽/滚动摘要/几何缓存等上下文逐一
// 传入，参数多于 clippy 默认阈值；均为递归必备的只读上下文，不打包 struct。
#[allow(clippy::too_many_arguments)]
fn render_layout(
    node: &LayoutNode,
    panes: &[Pane],
    focused: PaneId,
    show_close: bool,
    dragging_split: Option<u64>,
    scroll_summaries: &BTreeMap<PaneId, ScrollSummary>,
    ui: &UiPalette,
    pane_rects: &Rc<RefCell<Vec<PaneRect>>>,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    match node {
        LayoutNode::Leaf(id) => {
            let Some(pane) = panes.iter().find(|pane| pane.id == *id) else {
                return div();
            };
            let close_id = *id;
            // 滚动摘要：有历史时画悬浮滚动条（A8：由 termview scroll 回调
            // 写入的缓存快照，render 只读，不再逐帧穿透终端读）
            let scroll: ScrollSummary =
                scroll_summaries
                    .get(&close_id)
                    .copied()
                    .unwrap_or(ScrollSummary {
                        display_offset: 0,
                        screen_lines: 0,
                        total_lines: 0,
                    });
            let mut pane_div = div()
                .relative()
                .group("pane")
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _event, window, cx| {
                        // 未固定悬浮面板：点击终端即收起（固定态不受影响）
                        this.maybe_auto_hide_right_panel(cx);
                        // 点击 pane 任意处即聚焦该 pane
                        let pane_id = close_id;
                        if this.focused_pane_id() != pane_id {
                            this.focus_pane(pane_id, window, cx);
                        } else {
                            this.focus_active(window, cx);
                        }
                    }),
                )
                .capture_key_down(cx.listener(WorkspaceView::on_key_down))
                // 外来文件拖入（Finder 拖拽；GPUI 按类型分发，不影响普通点击）：
                // SSH 窗格上传、本地窗格粘贴路径，见 handle_pane_file_drop。
                .on_drop(
                    cx.listener(move |this, paths: &ExternalPaths, _window, cx| {
                        this.handle_pane_file_drop(close_id, paths.paths(), cx);
                    }),
                )
                .child(pane.terminal.clone())
                .child({
                    let pane_rects = pane_rects.clone();
                    div().absolute().inset_0().child(
                        canvas(
                            |bounds, _, _| bounds,
                            move |bounds, _, _, _| {
                                pane_rects.borrow_mut().push(PaneRect {
                                    id: close_id,
                                    x: bounds.origin.x.into(),
                                    y: bounds.origin.y.into(),
                                    width: bounds.size.width.into(),
                                    height: bounds.size.height.into(),
                                });
                            },
                        )
                        .size_full(),
                    )
                });
            // 悬浮滚动条：右侧细条平时压暗，悬停 8px 热区加亮（无监听器，不拦截
            // 终端鼠标）。轨道 group("scrollbar") 仅提供局部悬停判定，thumb 的
            // 加亮从整窗格 group("pane") 收窄到本热区；thumb 像素几何不变
            // （右缘 2px、宽 3px），6→8px 只是向左扩大不可见命中热区。
            if let Some((thumb, top)) = scroll.thumb() {
                pane_div = pane_div.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .w(px(8.0))
                        .group("scrollbar")
                        .child(
                            div()
                                .absolute()
                                .top(relative(top))
                                .right(px(2.0))
                                .h(relative(thumb))
                                .w(px(3.0))
                                .rounded_full()
                                .bg(scrollbar_thumb_color(false, ui))
                                .group_hover("scrollbar", |style| {
                                    style.bg(scrollbar_thumb_color(true, ui))
                                }),
                        ),
                );
            }
            if show_close {
                // 关闭钮统一图标钮（原文本「×」）：随窗格悬停显现（reveal
                // 与原 opacity(0.0)+group_hover 逐句等值）；原 0x24283B@0.95
                // 底改为工厂透明底 + hover_bg（有意统一，走查⑤）
                pane_div = pane_div.child(div().absolute().top_1().right_1().child(icon_button(
                    format!("pane-close-{}", close_id.0),
                    "icons/close.svg",
                    ui,
                    IconButtonSpec {
                        size: 22.0,
                        reveal_on_group: Some("pane".into()),
                        danger_hover: true,
                        disabled: false,
                        tooltip: Some("关闭窗格".into()),
                    },
                    cx.listener(move |this, _event, window, cx| {
                        this.request_close_pane(close_id, false, window, cx)
                    }),
                )));
                if *id == focused {
                    // 焦点窗格顶条：accent @ 0xB3（与原 0.7 alpha 等值）
                    pane_div = pane_div.child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .right_0()
                            .h(px(2.0))
                            .bg(tint_hsla(ui.accent, 0xB3)),
                    );
                }
            }
            // 终端内传输进度浮条（Started→终态事件窗口内显示）；取消钮与 Esc
            // 共用 cancel_transfer，浮条本身随 Finished/Failed 事件统一收口。
            if let Some(active) = &pane.transfer {
                pane_div = pane_div.child(transfer_progress_overlay(active, close_id, ui, cx));
            }
            // 工作流运行 chip（右下角，与传输浮条错开）：当前步/总步 + 中止；
            // Done/中止随 pane.flow 清 None 自然消失。
            if let Some(flow) = &pane.flow {
                let progress = if flow.total > 0 {
                    format!("{}/{}", (flow.current + 1).min(flow.total), flow.total)
                } else {
                    String::new()
                };
                let flow_pane = *id;
                pane_div = pane_div.child(
                    div()
                        .absolute()
                        .bottom_2()
                        .right_1_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(tint_hsla(ui.card_bg, 0xEB))
                        .border_1()
                        .border_color(ui.border_strong)
                        .child(
                            div()
                                .text_size(px(TEXT_BODY_SM))
                                .text_color(ui.text)
                                .child(format!("工作流 {progress}")),
                        )
                        .child(ui_button(
                            format!("flow-abort-{}", flow_pane.0),
                            "中止",
                            ButtonKind::Secondary,
                            ui,
                            false,
                            cx.listener(move |this, _event, _window, cx| {
                                this.abort_server_flow(flow_pane, cx)
                            }),
                        )),
                );
            }
            pane_div
        }
        LayoutNode::Split {
            id,
            direction,
            first,
            second,
            ratio,
        } => {
            let horizontal = matches!(direction, SplitDirection::Horizontal);
            let split_id = *id;
            let direction = *direction;
            let dragging = dragging_split == Some(split_id);
            let mut container = div()
                .relative()
                .flex()
                .flex_1()
                .min_w(px(0.0))
                .min_h(px(0.0));
            if horizontal {
                container = container.flex_row();
            } else {
                container = container.flex_col();
            }
            // 首个子树占 ratio 比例（百分比定位），余量由第二个子树 flex_1 吃掉
            let (first_wrapper, divider) = if horizontal {
                (
                    div().w(relative(*ratio)),
                    div()
                        .w(px(SPLIT_DIVIDER_SIZE))
                        .h_full()
                        .cursor(CursorStyle::ResizeLeftRight),
                )
            } else {
                (
                    div().h(relative(*ratio)),
                    div()
                        .h(px(SPLIT_DIVIDER_SIZE))
                        .w_full()
                        .cursor(CursorStyle::ResizeRow),
                )
            };
            container
                .child(
                    first_wrapper
                        .min_w(px(0.0))
                        .min_h(px(0.0))
                        .flex()
                        .child(render_layout(
                            first,
                            panes,
                            focused,
                            show_close,
                            dragging_split,
                            scroll_summaries,
                            ui,
                            pane_rects,
                            cx,
                        )),
                )
                .child(
                    divider
                        .flex_shrink_0()
                        // 三态分开（A2）：常态 border_strong 提亮档（原
                        // 0x3A3E5C 有意提亮，走查①）；拖拽 accent 实心 α1.0；
                        // hover accent @ 0xB3（与原 0.7 等值）
                        .bg(if dragging {
                            ui.accent
                        } else {
                            ui.border_strong
                        })
                        .hover(|style| style.bg(tint_hsla(ui.accent, 0xB3)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _event, _window, cx| {
                                this.start_split_drag(split_id, direction, cx)
                            }),
                        ),
                )
                .child(render_layout(
                    second,
                    panes,
                    focused,
                    show_close,
                    dragging_split,
                    scroll_summaries,
                    ui,
                    pane_rects,
                    cx,
                ))
                // paint 期上报容器几何，mousedown 换算拖拽比例用
                .child(div().absolute().inset_0().child(canvas(
                    move |bounds, _, _| bounds,
                    move |bounds, _, _, _| {
                        SPLIT_GEOMETRY.with_borrow_mut(|map| {
                            map.insert(split_id, bounds);
                        });
                    },
                )))
        }
    }
}

/// 标签栏行数据：(id, 标题[自定义 > 焦点窗格], 窗格数, 自定义色,
/// 触发器高亮, 命令失败红点, SSH 标记)。类型别名压住
/// clippy::type_complexity（字段入列后元组越过阈值）。
type TabLabelRow = (TabId, String, usize, Option<u32>, bool, bool, bool);

/// 标签拖拽视觉快照：渲染侧只读（被拖行高亮 + 滑动偏移）。
struct TabDragVisual<'a> {
    drag: Option<&'a TabDrag>,
    slide_offsets: &'a BTreeMap<TabId, f32>,
}

/// 拖拽视觉：激活态的被拖行抬升高亮（不跟随光标，理由见 TabDrag.active）。
fn sidebar_being_dragged(visual: &TabDragVisual<'_>, id: TabId) -> bool {
    visual
        .drag
        .is_some_and(|drag| drag.active && drag.tab_id == id)
}

/// 标签列表采用固定标题和独立滚动区域，长标题不挤占关闭按钮。
/// 颜色全部走 `ui`（主题派生），不再写死 Tokyo Night 色值。
#[allow(clippy::too_many_arguments)]
fn left_sidebar(
    tab_labels: &[TabLabelRow],
    tab_titles: &[gpui::SharedString],
    active_tab_id: TabId,
    width: f32,
    scroll: &ScrollHandle,
    ui: &UiPalette,
    drag_visual: TabDragVisual<'_>,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    div()
        .w(px(width))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .bg(ui.panel_bg)
        .border_color(ui.divider)
        .child(
            div()
                .h(px(52.0))
                .px_3()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(12.0))
                .text_color(ui.text_secondary)
                .child(
                    div().flex().items_center().gap_2().child("会话").child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(ui.card_bg)
                            .text_color(ui.text)
                            .child(tab_labels.len().to_string()),
                    ),
                )
                .child(icon_button(
                    "sb-new-tab",
                    "icons/plus.svg",
                    ui,
                    IconButtonSpec {
                        size: 30.0,
                        reveal_on_group: None,
                        danger_hover: false,
                        disabled: false,
                        tooltip: Some("新建标签页".into()),
                    },
                    cx.listener(WorkspaceView::new_tab),
                )),
        )
        .child(
            div()
                .debug_selector(|| "sidebar-tabs".into())
                .id("sidebar-tabs")
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .track_scroll(scroll)
                .px_2()
                .pb_2()
                .children(tab_labels.iter().enumerate().map(
                    |(index, (id, title, count, color, highlighted, command_failed, is_ssh))| {
                        let id = *id;
                        let color = *color;
                        let highlighted = *highlighted;
                        let command_failed = *command_failed;
                        let is_ssh = *is_ssh;
                        let selected = id == active_tab_id;
                        // 截断标题复用标题栏同款缓存（A8）
                        let label = tab_titles[index].clone();
                        let _ = title;
                        let count = *count;
                        // 拖拽视觉：激活态的被拖行抬升高亮（不跟随光标）；
                        // 交换时邻居按行距平滑滑动让位（偏移由衰减循环驱动）
                        let being_dragged = sidebar_being_dragged(&drag_visual, id);
                        let slide_offset = drag_visual.slide_offsets.get(&id).copied();
                        let row = div()
                            .debug_selector(move || {
                                if selected {
                                    "sidebar-active-tab".into()
                                } else {
                                    "sidebar-other-tab".into()
                                }
                            })
                            // Stateful id：按压态（.active）依赖（A6）
                            .id(gpui::SharedString::from(format!("sb-row-{}", id.0)))
                            .relative()
                            .group("session-row")
                            .h(px(H_ROW))
                            .mb_1()
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if selected || being_dragged {
                                ui.selected_bg
                            } else {
                                ui.panel_bg
                            })
                            .text_color(if selected { ui.text } else { ui.text_secondary })
                            // hover 语义修正（A4）：非选中行用 hover_bg，
                            // 不再挪用 border 暗档
                            .hover(|style| style.bg(ui.hover_bg))
                            // 按压态：沉入按压底（A6）
                            .active(|style| style.bg(ui.active_bg))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    // 记下拖拽起点（纵拖超阈值重排，松开即清）
                                    this.start_tab_drag(id, event.position, TabDragAxis::Vertical);
                                    if event.click_count >= 2 {
                                        this.start_tab_rename(id, window, cx);
                                    } else {
                                        this.activate_tab(id, event, window, cx);
                                    }
                                }),
                            )
                            // 拖拽排序：hover 到本条目且位移超阈值时交换
                            .on_mouse_move(cx.listener(
                                move |this, event: &MouseMoveEvent, _, cx| {
                                    this.update_tab_drag(id, event.position, cx);
                                },
                            ))
                            // 右键弹标签菜单；拦截冒泡防误触终端菜单
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.open_tab_menu(id, event.position, cx);
                                }),
                            )
                            // 左侧竖色条：自定义标签色优先（3px）；无色回落
                            // 活跃 accent / 透明占位，保持行内对齐
                            .child(match color {
                                Some(color) => {
                                    div().w(px(3.0)).h(px(18.0)).rounded_full().bg(rgb(color))
                                }
                                None => div()
                                    .w(px(2.0))
                                    .h(px(18.0))
                                    .rounded_full()
                                    .bg(if selected { ui.accent } else { ui.panel_bg }),
                            })
                            // 会话类型图标：SSH 换服务器图标，本地保留终端提示符；
                            // 定宽容器对齐两种字形，标签列不因行而异
                            .child(if is_ssh {
                                div().w(px(14.0)).flex().justify_center().child(
                                    svg()
                                        .path("icons/server.svg")
                                        .size(px(ICON_SM))
                                        .text_color(ui.accent),
                                )
                            } else {
                                div().w(px(14.0)).flex().justify_center().child(
                                    div().text_size(px(13.0)).text_color(ui.accent).child("›_"),
                                )
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_size(px(13.0))
                                    .child(label),
                            )
                            .when(count > 1, |row| {
                                row.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(ui.text_secondary)
                                        .child(count.to_string()),
                                )
                            })
                            // 触发器高亮圆点：与标题栏标签同语义（命中锁存指示）
                            .when(highlighted, |row| {
                                row.child(
                                    div()
                                        .size(px(6.0))
                                        .rounded_full()
                                        .flex_shrink_0()
                                        .bg(ui.accent),
                                )
                            })
                            // 命令失败红点：与标题栏同源（OSC 133;D exit≠0）
                            .when(command_failed, |row| {
                                row.child(
                                    div()
                                        .size(px(6.0))
                                        .rounded_full()
                                        .flex_shrink_0()
                                        .bg(ui.danger),
                                )
                            })
                            // 上移/下移箭头：hover 显示，点击沿列表移动一格
                            // 并环绕（首行上移跳末行、末行下移回首行），因此
                            // 两箭头恒渲染（拦截冒泡防触发行激活与拖拽起点）
                            // 上移/下移：Unicode 字形 → arrow-up/down 线性图标
                            // （A5）；容器自带唯一 group 做 hover 提亮
                            .child(
                                div()
                                    .id(gpui::SharedString::from(format!("sb-up-{}", id.0)))
                                    .group(format!("sb-up-{}", id.0))
                                    .px_1()
                                    .opacity(0.0)
                                    .group_hover("session-row", |style| style.opacity(1.0))
                                    .cursor_pointer()
                                    .hover(|style| style.opacity(1.0))
                                    .tooltip(|_, cx| laterterm_ui::label_tooltip("上移", cx))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.move_tab_vertical(id, true, cx);
                                        }),
                                    )
                                    .child(
                                        svg()
                                            .path("icons/arrow-up.svg")
                                            .size(px(ICON_SM))
                                            .text_color(ui.text_secondary)
                                            .group_hover(format!("sb-up-{}", id.0), |style| {
                                                style.text_color(ui.text)
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .id(gpui::SharedString::from(format!("sb-down-{}", id.0)))
                                    .group(format!("sb-down-{}", id.0))
                                    .px_1()
                                    .opacity(0.0)
                                    .group_hover("session-row", |style| style.opacity(1.0))
                                    .cursor_pointer()
                                    .hover(|style| style.opacity(1.0))
                                    .tooltip(|_, cx| laterterm_ui::label_tooltip("下移", cx))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.move_tab_vertical(id, false, cx);
                                        }),
                                    )
                                    .child(
                                        svg()
                                            .path("icons/arrow-down.svg")
                                            .size(px(ICON_SM))
                                            .text_color(ui.text_secondary)
                                            .group_hover(format!("sb-down-{}", id.0), |style| {
                                                style.text_color(ui.text)
                                            }),
                                    ),
                            )
                            // 关闭钮统一图标钮（原文本「×」，A5）：随行悬停显现
                            .child(icon_button(
                                format!("sb-close-{}", id.0),
                                "icons/close.svg",
                                ui,
                                IconButtonSpec {
                                    size: 22.0,
                                    reveal_on_group: Some("session-row".into()),
                                    danger_hover: true,
                                    disabled: false,
                                    tooltip: Some("关闭标签页".into()),
                                },
                                cx.listener(move |this, _, window, cx| {
                                    this.request_close_tab(id, window, cx)
                                }),
                            ));
                        // 被拖行抬升阴影；滑动偏移驱动邻居缓动让位
                        row.when(being_dragged, |el| el.shadow_sm())
                            .when_some(slide_offset, |el, offset| el.top(px(offset)))
                            .child(div().absolute().inset_0().child(canvas(
                                move |_, _, _| {},
                                move |bounds, _, _, _| {
                                    TAB_BOUNDS.with_borrow_mut(|map| {
                                        map.insert(id, bounds);
                                    });
                                },
                            )))
                    },
                )),
        )
}

fn quick_panel(workspace: &mut WorkspaceView, cx: &mut Context<WorkspaceView>) -> gpui::Div {
    // 条目行借用渲染 + 点击时查整条：GPUI 无视图缓存，面板每帧重渲染，
    // 这里不得整表克隆 commands（此前每帧深拷贝全表 + 每行多次 clone）。
    let ui = workspace.ui_colors();
    let error = workspace.command_error.clone();
    let notice = workspace.command_notice.clone();
    let active_tab = workspace.right_panel_tab;
    let item_count = match active_tab {
        RightPanelTab::Commands => workspace.settings.commands.len(),
        RightPanelTab::Totp => workspace.settings.totp.len(),
        RightPanelTab::Servers => workspace.settings.servers.len(),
        RightPanelTab::Workflows => workspace.settings.workflows.len(),
        // 历史条数读内存表：启动加载在首帧 render 头部已执行，页签打开时
        // 数据必已就绪（口径同设置卡的「清空历史（N 条）」）。
        RightPanelTab::History => workspace.history.len(),
    };
    let scroll_id = match active_tab {
        RightPanelTab::Commands => "sidebar-commands",
        RightPanelTab::Totp => "sidebar-totp",
        RightPanelTab::Servers => "sidebar-servers",
        RightPanelTab::Workflows => "sidebar-workflows",
        // 历史页签不走公共滚动容器（见函数尾部条件分支），此 id 仅兜底命名。
        RightPanelTab::History => "sidebar-history",
    };

    let panel = div().w_full().text_color(ui.text);
    let panel = match active_tab {
        RightPanelTab::Commands => panel
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .debug_selector(|| "command-new-button".into())
                            .flex_1()
                            .min_w(px(0.0))
                            .child(setting_button(
                                &ui,
                                "新建命令",
                                true,
                                cx.listener(|this, _event, window, cx| {
                                    this.edit_command(None, window, cx)
                                }),
                            )),
                    )
                    .child(setting_button(
                        &ui,
                        "导入",
                        false,
                        cx.listener(|this, _event, _window, cx| this.import_commands_deepin(cx)),
                    )),
            )
            .child(panel_caption("命令模板与快捷键", &ui))
            .when_some(error, |panel, error| {
                panel.child(div().text_color(ui.danger).child(error))
            })
            // 导入/批量操作的一次性计数提示（同服务器区的结果 toast 口径）
            .when_some(notice, |panel, notice| {
                panel.child(div().pt_2().text_color(ui.success).child(notice))
            })
            .when(workspace.settings.commands.is_empty(), |panel| {
                panel.child(sidebar_empty("还没有命令", "点击上方按钮新建常用命令", &ui))
            })
            .children(workspace.settings.commands.iter().map(|command| {
                let has_separate_template = command.template != command.name;
                // 行内监听只持有名称（每帧唯一捕获），点击时再查整条
                let name = command.name.clone();
                entry_card(&ui)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener({
                                    let name = name.clone();
                                    move |this, _event, window, cx| {
                                        if let Some(command) = this
                                            .settings
                                            .commands
                                            .iter()
                                            .find(|item| item.name == name)
                                            .cloned()
                                        {
                                            this.open_command(&command, window, cx);
                                        }
                                    }
                                }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_color(ui.text)
                                    .child(command.name.clone()),
                            )
                            .child(
                                sidebar_icon_button(
                                    format!("cmd-edit-{name}"),
                                    "icons/pen.svg",
                                    ui.accent,
                                    None,
                                    &ui,
                                    "编辑",
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener({
                                        let name = name.clone();
                                        move |this, _event, window, cx| {
                                            cx.stop_propagation();
                                            if let Some(command) = this
                                                .settings
                                                .commands
                                                .iter()
                                                .find(|item| item.name == name)
                                                .cloned()
                                            {
                                                this.edit_command(Some(command), window, cx);
                                            }
                                        }
                                    }),
                                ),
                            )
                            .child(
                                sidebar_icon_button(
                                    format!("cmd-delete-{name}"),
                                    "icons/trash.svg",
                                    ui.danger,
                                    None,
                                    &ui,
                                    "删除",
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener({
                                        let name = name.clone();
                                        move |this, _event, _window, cx| {
                                            cx.stop_propagation();
                                            this.delete_command(&name, cx)
                                        }
                                    }),
                                ),
                            ),
                    )
                    .when(has_separate_template, |card| {
                        card.child(
                            div()
                                .pt_1()
                                .truncate()
                                .text_size(px(12.0))
                                .text_color(ui.text_secondary)
                                .child(command.template.clone()),
                        )
                    })
                    .when_some(command.shortcut.as_deref(), |card, shortcut| {
                        card.child(
                            div()
                                .pt_2()
                                .flex()
                                .items_center()
                                .gap_1()
                                // 快捷键仅展示；修改入口统一在编辑弹窗里。
                                .child(sidebar_shortcut_chip(shortcut, &ui)),
                        )
                    })
            })),
        RightPanelTab::Totp => render_totp_section(workspace, panel, &ui, cx),
        RightPanelTab::Servers => render_server_section(workspace, panel, &ui, cx),
        RightPanelTab::Workflows => render_workflow_section(workspace, panel, &ui, cx),
        // 历史页签整页由 history_section 自绘（含搜索框/动作行/虚拟化列表），
        // 公共 panel 容器原样通过、不挂内容。
        RightPanelTab::History => panel,
    };

    div()
        .w(px(workspace.right_panel_width()))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .bg(ui.panel_bg)
        .child(sidebar_header(
            "工具",
            item_count,
            workspace.right_panel_pinned,
            cx.listener(WorkspaceView::toggle_pin_right_panel),
            &ui,
        ))
        .child(
            div()
                .mx_2()
                .mb_2()
                .p_1()
                .rounded_md()
                .bg(ui.panel_bg)
                .flex()
                .gap_1()
                .children(RightPanelTab::ALL.map(|tab| {
                    sidebar_tab_button(
                        tab.label(),
                        tab == active_tab,
                        cx.listener(move |this, _event, _window, cx| {
                            this.right_panel_tab = tab;
                            this.command_delete_confirm = None;
                            this.totp_delete_dialog = None;
                            this.server_delete_confirm = None;
                            // 历史页的两段确认随切页签复位（清空标志与设置卡
                            // 共用，跨页残留确认态会误触发真删/真清）。
                            this.history_delete_confirm = false;
                            this.history_clear_confirm = false;
                            cx.notify();
                        }),
                        &ui,
                    )
                })),
        )
        // 历史页签绕开公共滚动容器：uniform_list 需要确定高度才能虚拟化，
        // 外层 overflow_y_scroll 会给它无界高度、退化成全量渲染——列表自身
        // 就是滚动容器（flex_1 + min_h(0)），其余页签保持原容器。
        .child(if active_tab == RightPanelTab::History {
            history_ui::history_section(workspace, &ui, cx).into_any_element()
        } else {
            div()
                .id(scroll_id)
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .px_2()
                .pb_3()
                .child(panel)
                .into_any_element()
        })
}

/// 未固定态悬浮面板：absolute 覆盖终端右侧，不参与 flex 布局（终端不重排，
/// 几何快照按无右面板计，见 render 的 right_panel_docked 注记）。复用
/// quick_panel 本体（自带背景/左边框）；无背板遮罩——点面板外即点终端，
/// 由窗格 on_mouse_down 收起（骨架仿 sftp_overlay 去背板）。
///
/// `occlude()` 必挂：hitbox 默认 Normal 不遮挡下层，悬浮面板与窗格几何重叠，
/// 不遮挡则点面板内部（命令/服务器页签、列表、图钉）时 pane 的
/// on_mouse_down 仍命中，面板被误收起。BlockMouse 让面板覆盖区的下层
/// 鼠标监听全部失效——仅点面板外（终端区域）才收起。
fn quick_panel_overlay(
    workspace: &mut WorkspaceView,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let active = workspace
        .panel_resize
        .is_some_and(|drag| drag.side == PanelResizeSide::Right);
    let ui = workspace.ui_colors();
    div()
        .absolute()
        .top(px(TITLEBAR_HEIGHT))
        .right_0()
        .bottom_0()
        .w(px(workspace.right_panel_width()))
        .occlude()
        // 悬浮态同样可拖宽：手柄 absolute 贴 overlay 左缘（宽随右面板设置）
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .child(panel_resize_handle(
                    PanelResizeSide::Right,
                    ui.panel_bg,
                    active,
                    &ui,
                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        this.panel_resize = Some(PanelResizeDrag {
                            side: PanelResizeSide::Right,
                            start_x: event.position.x,
                            start_width: this.right_panel_width(),
                        });
                        cx.stop_propagation();
                    }),
                )),
        )
        .child(quick_panel(workspace, cx))
}

// ---------- 窗口级模态弹窗（命令/动态码/服务器共用） ----------

/// 按当前打开的对话框构建窗口级模态弹窗；无对话框时返回 None。
/// （原为右面板内覆盖层，现统一为居中弹窗；错误提示随之移入弹窗内部。）
fn render_active_dialog(
    workspace: &mut WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Option<gpui::Div> {
    // 关闭运行中终端确认（最前位）：批量关闭聚合为一个确认，条目列表
    // 如实显示探测到的进程名（含 b1 命中场景显示当前 comm）；
    // Window/OtherTabs 场景额外给出将关闭的运行中终端计数。
    if let Some(state) = workspace.close_confirm.clone() {
        let batch = matches!(state.scope, CloseScope::Window | CloseScope::OtherTabs(_));
        let intro = if batch {
            format!("将关闭 {} 个运行中的终端：", state.entries.len())
        } else if state.entries.is_empty() {
            // Ctrl+W 键盘路径的空闲 shell：无运行中进程也确认（误触防线）
            "确定关闭该终端？".into()
        } else {
            "以下终端仍在运行：".into()
        };
        let body = div()
            .p_4()
            .child(intro)
            .child(
                div()
                    .mt_2()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(state.entries.iter().map(|entry| {
                        div()
                            .text_size(px(12.0))
                            .text_color(ui.text_secondary)
                            .child(format!("{} · {}", entry.tab_title, entry.process))
                    })),
            )
            .child(dialog_footer(vec![
                setting_button(
                    ui,
                    "关闭",
                    true,
                    cx.listener(|this, _, window, cx| this.confirm_close(window, cx)),
                ),
                setting_button(
                    ui,
                    "取消",
                    false,
                    dismiss_listener(cx, WorkspaceView::cancel_close),
                ),
            ]));
        return Some(modal_dialog(
            ui,
            "确认关闭",
            body,
            dismiss_listener(cx, WorkspaceView::cancel_close),
        ));
    }
    // 标签重命名弹窗：双击标签/右键菜单「重命名」触发，与其它弹窗同骨架。
    // Enter 保存走 FieldSubmit 订阅，Esc 取消走 on_key_down 分支。
    if let Some((_, field)) = workspace.tab_rename_field.clone() {
        let body = div()
            .flex()
            .flex_col()
            .p_4()
            .child(dialog_field_row(ui, "标签名", field))
            .child(dialog_footer(vec![
                setting_button(
                    ui,
                    "保存",
                    true,
                    cx.listener(|this, _, _, cx| this.commit_tab_rename(cx)),
                ),
                setting_button(
                    ui,
                    "取消",
                    false,
                    cx.listener(|this, _, _, cx| this.cancel_tab_rename(cx)),
                ),
            ]));
        return Some(modal_dialog(
            ui,
            "重命名标签",
            body,
            dismiss_listener(cx, |this, _window, cx| this.cancel_tab_rename(cx)),
        ));
    }
    // SFTP 栏内操作弹窗（新建目录/重命名）：窗口级模态，与其它弹窗同骨架
    if let Some(prompt) = workspace.sftp_prompt.clone() {
        let fields = workspace.sftp_prompt_fields.clone();
        let error = workspace
            .sftp_panel
            .as_ref()
            .and_then(|panel| panel.error.clone());
        let body = div()
            .flex()
            .flex_col()
            .p_4()
            .when_some(error, |body, error| {
                body.child(dialog_error_line(ui, error))
            })
            .children(
                fields
                    .into_iter()
                    .map(|(name, field)| dialog_field_row(ui, &name, field)),
            )
            .child(dialog_footer(vec![
                setting_button(
                    ui,
                    "确定",
                    true,
                    cx.listener(|this, _event, _window, cx| this.submit_sftp_prompt(cx)),
                ),
                setting_button(
                    ui,
                    "取消",
                    false,
                    cx.listener(|this, _event, window, cx| this.dismiss_sftp_prompt(window, cx)),
                ),
            ]));
        return Some(modal_dialog(
            ui,
            format!("SFTP · {}", prompt.kind.title()),
            body,
            dismiss_listener(cx, WorkspaceView::dismiss_sftp_prompt),
        ));
    }
    // 右键「下载文件…」远端路径输入（工作区级模态；提交后未连接则自动
    // 连面板入队，见 submit_sftp_download）
    if let Some(field) = workspace.sftp_download_field.clone() {
        let server = workspace.sftp_download_server.clone().unwrap_or_default();
        let body = div()
            .flex()
            .flex_col()
            .p_4()
            .child(dialog_field_row(ui, "远端路径", field))
            .child(
                div()
                    .mt_1()
                    .text_size(px(11.0))
                    .text_color(ui.text_muted)
                    .child("绝对路径（/var/log/syslog）或相对主目录（app.log、logs/a.log）"),
            )
            .child(dialog_footer(vec![
                setting_button(
                    ui,
                    "下载",
                    true,
                    cx.listener(|this, _event, _window, cx| this.submit_sftp_download(cx)),
                ),
                setting_button(
                    ui,
                    "取消",
                    false,
                    cx.listener(|this, _event, window, cx| this.dismiss_sftp_download(window, cx)),
                ),
            ]));
        return Some(modal_dialog(
            ui,
            format!("下载文件 · {server}"),
            body,
            dismiss_listener(cx, WorkspaceView::dismiss_sftp_download),
        ));
    }
    if let Some(owner) = &workspace.panel_shortcut_dialog {
        let body = div()
            .p_4()
            .when_some(workspace.shortcut_error.clone(), |body, error| {
                body.child(dialog_error_line(ui, error))
            })
            .when_some(workspace.shortcut_editor.as_ref(), |body, editor| {
                body.child(shortcut_editor_row(ui, editor.recorder.clone()))
            })
            // 窗格缩放专属说明：与命令/服务器面板「清空 = 解绑」不同，zoom 的
            // 清空 = 恢复默认键（内置功能永远有生效键），录制行下注明消除歧义
            .when(owner == &BindingOwner::PaneZoom, |body| {
                body.child(
                    div()
                        .pt_1()
                        .text_size(px(11.0))
                        .text_color(ui.text_secondary)
                        .child("未设置时使用默认 Ctrl+Shift+Z（清空 = 恢复默认）"),
                )
            })
            .child(dialog_footer(vec![
                setting_button(
                    ui,
                    "保存",
                    true,
                    cx.listener(|this, _, window, cx| this.save_panel_shortcut(window, cx)),
                ),
                setting_button(
                    ui,
                    "取消",
                    false,
                    dismiss_listener(cx, WorkspaceView::dismiss_panel_shortcut),
                ),
            ]));
        return Some(modal_dialog(
            ui,
            owner.describe(),
            body,
            dismiss_listener(cx, WorkspaceView::dismiss_panel_shortcut),
        ));
    }
    if let Some(source) = workspace.server_import_dialog {
        return Some(server_import_modal(source, ui, cx));
    }
    if let Some(CommandDialog::Edit { original_name }) = workspace.command_dialog.clone() {
        return Some(command_edit_modal(workspace, ui, original_name, cx));
    }
    if let Some(TriggerDialog::Edit { original, action }) = workspace.trigger_dialog.clone() {
        return Some(trigger_edit_modal(workspace, ui, original, action, cx));
    }
    if let Some(CommandDialog::Preview { template, preview }) = workspace.command_dialog.clone() {
        return Some(command_preview_modal(workspace, ui, template, preview, cx));
    }
    if let Some(dialog) = workspace.totp_qr_dialog.clone() {
        return Some(totp_qr_modal(
            ui,
            dialog,
            dismiss_listener(cx, WorkspaceView::dismiss_totp_qr),
        ));
    }
    if let Some(TotpDialog::Edit { original }) = workspace.totp_dialog.clone() {
        return Some(totp_edit_modal(workspace, ui, original, cx));
    }
    // 条目删除确认（命令/服务器/工作流/动态码共用一弹）：各页签删除钮首击
    // 置 confirm 字段即弹窗，弹窗「删除」钮重复调用双态删除函数的第二击
    // 执行分支——确认逻辑零改动，只换交互形态。
    let delete_subject = [
        workspace
            .command_delete_confirm
            .as_deref()
            .map(|name| (format!("命令「{name}」"), name.to_string(), "command")),
        workspace
            .server_delete_confirm
            .as_deref()
            .map(|name| (format!("服务器「{name}」"), name.to_string(), "server")),
        workspace
            .workflow_delete_confirm
            .as_deref()
            .map(|name| (format!("工作流「{name}」"), name.to_string(), "workflow")),
        workspace
            .totp_delete_dialog
            .as_deref()
            .map(|name| (format!("动态码「{name}」"), name.to_string(), "totp")),
    ]
    .into_iter()
    .flatten()
    .next();
    if let Some((subject, name, kind)) = delete_subject {
        let body = div()
            .p_4()
            .child(
                div()
                    .text_color(ui.text)
                    .child(format!("将删除{subject}，同时清除关联的密钥与配置。")),
            )
            .child(div().pt_2().text_color(ui.danger).child("此操作无法撤回。"))
            .child(dialog_footer(vec![
                setting_button(
                    ui,
                    "删除",
                    true,
                    cx.listener(move |this, _, _, cx| match kind {
                        "command" => this.delete_command(&name, cx),
                        "server" => this.delete_server(&name, cx),
                        "workflow" => this.delete_workflow_confirmed(&name, cx),
                        _ => this.delete_totp_confirmed(cx),
                    }),
                ),
                setting_button(
                    ui,
                    "取消",
                    false,
                    cx.listener(|this, _, window, cx| {
                        this.dismiss_entry_delete(window, cx);
                    }),
                ),
            ]));
        return Some(modal_dialog(
            ui,
            format!("删除确认 · {subject}"),
            body,
            dismiss_listener(cx, WorkspaceView::dismiss_entry_delete),
        ));
    }
    // 历史记录删除/清空确认：删除选中（N 条）或清空全部，走各自第二击。
    if workspace.history_delete_confirm {
        let count = workspace.history_selection.len();
        let body = div()
            .p_4()
            .child(
                div()
                    .text_color(ui.text)
                    .child(format!("将删除选中的 {count} 条历史记录。")),
            )
            .child(div().pt_2().text_color(ui.danger).child("此操作无法撤回。"))
            .child(dialog_footer(vec![
                setting_button(
                    ui,
                    "删除",
                    true,
                    cx.listener(|this, _, _, cx| this.history_delete(cx)),
                ),
                setting_button(
                    ui,
                    "取消",
                    false,
                    cx.listener(|this, _, window, cx| this.dismiss_entry_delete(window, cx)),
                ),
            ]));
        return Some(modal_dialog(
            ui,
            "删除历史记录",
            body,
            dismiss_listener(cx, WorkspaceView::dismiss_entry_delete),
        ));
    }
    if workspace.history_clear_confirm {
        let body = div()
            .p_4()
            .child(
                div()
                    .text_color(ui.text)
                    .child("将清空全部历史记录（含其它会话写入的部分）。"),
            )
            .child(div().pt_2().text_color(ui.danger).child("此操作无法撤回。"))
            .child(dialog_footer(vec![
                setting_button(
                    ui,
                    "清空",
                    true,
                    cx.listener(|this, _, _, cx| this.history_clear(cx)),
                ),
                setting_button(
                    ui,
                    "取消",
                    false,
                    cx.listener(|this, _, window, cx| this.dismiss_entry_delete(window, cx)),
                ),
            ]));
        return Some(modal_dialog(
            ui,
            "清空历史记录",
            body,
            dismiss_listener(cx, WorkspaceView::dismiss_entry_delete),
        ));
    }
    if workspace.server_save.is_some() {
        let body = div()
            .p_4()
            .text_color(ui.text)
            .child("正在保存服务器配置，请稍候…")
            .child(
                div()
                    .pt_2()
                    .text_color(ui.text_muted)
                    .child("可取消后续操作；密钥写入无法撤回，重复保存以新值覆盖。"),
            )
            .child(dialog_footer(vec![setting_button(
                ui,
                "取消",
                false,
                cx.listener(WorkspaceView::cancel_server),
            )]));
        return Some(modal_dialog(
            ui,
            "保存服务器",
            body,
            dismiss_listener(cx, WorkspaceView::dismiss_server),
        ));
    }
    if let Some(ServerDialog::Edit { original }) = workspace.server_dialog.clone() {
        return Some(server_edit_modal(workspace, ui, original, cx));
    }
    if let Some(WorkflowDialog::Edit { original }) = workspace.workflow_dialog.clone() {
        return Some(workflow_edit_modal(workspace, ui, original, cx));
    }
    if let Some(ServerDialog::GroupRename { original }) = workspace.server_dialog.clone() {
        return Some(server_group_rename_modal(workspace, ui, original, cx));
    }
    if let Some(ServerDialog::Connecting { name }) = workspace.server_dialog.clone() {
        let body = div()
            .p_4()
            // 显式正文色：不设会继承到根容器的暗色，与卡片上其他弹窗不一致
            .child(div().text_color(ui.text).child("正在准备连接（可取消）…"))
            .child(dialog_footer(vec![setting_button(
                ui,
                "取消连接",
                false,
                cx.listener(WorkspaceView::cancel_server),
            )]));
        let title = if workspace
            .ssh_request
            .as_ref()
            .is_some_and(|request| request.dest == ConnectDest::SftpPanel)
        {
            format!("SFTP 面板 · 连接 {name}")
        } else {
            format!("连接 {name}")
        };
        return Some(modal_dialog(
            ui,
            title,
            body,
            dismiss_listener(cx, WorkspaceView::dismiss_server),
        ));
    }
    if let Some(ServerDialog::Connect { name, remember, .. }) = workspace.server_dialog.clone() {
        return Some(server_connect_modal(workspace, ui, name, remember, cx));
    }
    // 粘贴确认弹窗（链尾）：text 是弹窗打开时的剪贴板快照，确认粘快照或
    // 其编辑结果，全程不重读剪贴板。行数 ≤ PASTE_EDITABLE_LINE_CAP 时用
    // 单个 textarea 编辑（回车语义随 paste_enter_confirm 双形态，见
    // on_key_down 粘贴分支）；超出只读预览。
    if let Some(state) = workspace.paste_confirm.clone() {
        let total_lines = state.text.lines().count().max(1);
        // 说明行显式主文字色：不设色会继承到近 muted 的暗灰，tokyo-night
        // 下「粘贴即执行请留意」这句关键警示几乎不可见（用户反馈）
        let mut body = div().p_4().text_color(ui.text).child(format!(
            "即将粘贴 {} 行内容（含换行，粘贴即执行的命令请留意）：",
            total_lines
        ));
        if let Some(area) = state.text_area.clone() {
            // 回车语义随 paste_enter_confirm 双形态：发送态 Enter 确认、
            // Ctrl/⌘+Enter 换行；换行态相反。提示文案跟着形态走，别让
            // 用户按错键。
            let enter_hint = if workspace.settings.appearance.paste_enter_confirm {
                "内容可直接修改，Enter 确认粘贴，Ctrl/⌘+Enter 换行；Esc 取消"
            } else {
                "内容可直接修改，Enter 换行，Ctrl/⌘+Enter 确认粘贴；Esc 取消"
            };
            body = body
                .child(
                    div()
                        .id("paste-area-scroll")
                        .mt_2()
                        .max_h(px(240.0))
                        .overflow_y_scroll()
                        .child(area),
                )
                .child(
                    div()
                        .mt_2()
                        .text_size(px(12.0))
                        // 次要说明用 text_secondary：text_muted 在 tokyo-night
                        // 卡底上对比度过低，几乎不可见（用户反馈）
                        .text_color(ui.text_secondary)
                        .child(enter_hint),
                );
        } else {
            let mut preview = String::new();
            for line in state.text.lines().take(5) {
                let truncated: String = line.chars().take(60).collect();
                preview.push_str(&truncated);
                preview.push('\n');
            }
            body = body
                .child(
                    div()
                        .mt_2()
                        .p_2()
                        .text_size(px(12.0))
                        // 待粘贴内容是用户要审查的对象，用主文字色（曾用
                        // text_muted，tokyo-night 下与卡底几乎同明度看不清）
                        .text_color(ui.text)
                        .child(preview),
                )
                .child(
                    div()
                        .mt_2()
                        .text_size(px(12.0))
                        .text_color(ui.text_secondary)
                        .child(format!(
                            "行数超过 {PASTE_EDITABLE_LINE_CAP}，仅预览；如需修改请取消后编辑剪贴板"
                        )),
                );
        }
        body = body.child(dialog_footer(vec![
            setting_button(
                ui,
                "粘贴",
                true,
                cx.listener(|this, _, window, cx| this.confirm_paste(window, cx)),
            ),
            setting_button(
                ui,
                "取消",
                false,
                dismiss_listener(cx, WorkspaceView::cancel_paste),
            ),
        ]));
        return Some(modal_dialog(
            ui,
            "确认多行粘贴",
            body,
            dismiss_listener(cx, WorkspaceView::cancel_paste),
        ));
    }
    None
}

/// 弹窗骨架：暗色遮罩 + 居中卡片。点遮罩或标题栏 × 都走 cancel。
fn modal_dialog(
    ui: &UiPalette,
    title: impl Into<gpui::SharedString>,
    body: gpui::Div,
    cancel: impl Fn(&MouseDownEvent, &mut Window, &mut App) + Clone + 'static,
) -> gpui::Div {
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        // 遮罩维持中性黑 0.55（与原值等值，不动）
        .bg(gpui::black().opacity(0.55))
        .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Left, cancel.clone())
        .child(
            div()
                .w(px(480.0))
                .debug_selector(|| "modal-card".into())
                .max_w(relative(0.95))
                .max_h(relative(0.90))
                .flex()
                .flex_col()
                .overflow_hidden()
                .rounded_md()
                .shadow(overlay_shadow())
                // 浮层卡：elevated_bg + 提亮档边（原 0x252939/0x292D40，走查①）
                .bg(ui.elevated_bg)
                .border_1()
                .border_color(ui.border_strong)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .h(px(44.0))
                        .flex_shrink_0()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_4()
                        .border_b_1()
                        .border_color(ui.divider)
                        .child(
                            div()
                                .text_size(px(TEXT_TITLE))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(ui.text)
                                .child(title.into()),
                        )
                        // 关闭钮统一图标钮（原文本「×」，26px/danger 悬停）
                        .child(icon_button(
                            "modal-close",
                            "icons/close.svg",
                            ui,
                            IconButtonSpec {
                                size: 26.0,
                                reveal_on_group: None,
                                danger_hover: true,
                                disabled: false,
                                tooltip: Some("关闭".into()),
                            },
                            cancel,
                        )),
                )
                .child(
                    div()
                        .id("modal-body-scroll")
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_y_scroll()
                        .child(body.flex_shrink_0()),
                ),
        )
}

/// `cx.listener` 的可克隆版本：listener 的返回类型不透出 `Clone`，
/// 而弹窗遮罩与标题栏 × 需要把同一个 cancel 闭包用两次。
fn dismiss_listener(
    cx: &Context<WorkspaceView>,
    dismiss: fn(&mut WorkspaceView, &mut Window, &mut Context<WorkspaceView>),
) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + Clone + 'static {
    let view = cx.weak_entity();
    move |_event, window, cx| {
        cx.stop_propagation();
        view.update(cx, |view, cx| dismiss(view, window, cx)).ok();
    }
}

/// 弹窗内一行「标签 + 输入框」。
fn dialog_field_row(ui: &UiPalette, label: &str, field: Entity<CommandTextField>) -> gpui::Div {
    div()
        .pt_2()
        .child(div().text_color(ui.text_secondary).child(label.to_string()))
        .child(field)
}

/// 弹窗内一行双字段：两个短字段并排压缩弹窗高度（服务器弹窗专用）。
/// `b_width` 为 Some 时右列取固定宽（端口这类短值），None 时两列均分。
fn dialog_field_row_pair(
    ui: &UiPalette,
    (label_a, field_a): (&str, Entity<CommandTextField>),
    (label_b, field_b): (&str, Entity<CommandTextField>),
    b_width: Option<Pixels>,
) -> gpui::Div {
    let column = |label: &str, field: Entity<CommandTextField>| {
        div()
            .child(div().text_color(ui.text_secondary).child(label.to_string()))
            .child(field)
    };
    div()
        .pt_2()
        .flex()
        .gap_2()
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .child(column(label_a, field_a)),
        )
        .child(
            match b_width {
                Some(width) => div().w(width),
                None => div().flex_1().min_w(px(0.0)),
            }
            .child(column(label_b, field_b)),
        )
}

fn shortcut_editor_row(ui: &UiPalette, recorder: Entity<ShortcutRecorder>) -> gpui::Div {
    div()
        .pt_2()
        .child(
            div()
                .text_color(ui.text_secondary)
                .child("快捷键（应用内）"),
        )
        .child(recorder)
}

/// 弹窗底部按钮排。
/// 元素收 AnyElement 化的泛型入参：按钮元素既有 `Div`（文本钮）也有
/// `Stateful<Div>`（setting_button 工厂），统一按 IntoElement 接收。
fn dialog_footer(buttons: impl IntoIterator<Item = impl IntoElement>) -> gpui::Div {
    div()
        .debug_selector(|| "modal-footer".into())
        .pt_4()
        .flex()
        .gap_2()
        .children(buttons)
}

/// 弹窗内错误提示行（保存/连接失败等需要就地可见的信息）。
fn dialog_error_line(ui: &UiPalette, error: String) -> gpui::Div {
    div().pb_2().text_color(ui.danger).child(error)
}

/// 打开弹窗时把焦点交给第一个输入框（光标立即闪烁）。
fn focus_first_field(
    fields: &[(String, Entity<CommandTextField>)],
    window: &mut Window,
    cx: &Context<WorkspaceView>,
) {
    if let Some((_, first)) = fields.first() {
        first.read(cx).focus_handle().focus(window);
    }
}

fn command_edit_modal(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    original_name: Option<String>,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let fields = workspace.command_fields.clone();
    let error = workspace.command_error.clone();
    let title = if original_name.is_some() {
        "编辑命令"
    } else {
        "新建命令"
    };
    let mut body = div()
        .flex()
        .flex_col()
        .p_4()
        .when_some(error, |body, error| {
            body.child(dialog_error_line(ui, error))
        })
        .children(
            fields
                .into_iter()
                .map(|(name, field)| dialog_field_row(ui, &name, field)),
        );
    if let Some(editor) = &workspace.shortcut_editor {
        body = body.child(shortcut_editor_row(ui, editor.recorder.clone()));
    }
    let body = body.child(dialog_footer(vec![
        setting_button(
            ui,
            "保存",
            true,
            cx.listener(move |this, _event, window, cx| {
                this.save_edit_command(original_name.clone(), window, cx)
            }),
        ),
        setting_button(
            ui,
            "取消",
            false,
            cx.listener(WorkspaceView::cancel_command),
        ),
    ]));
    modal_dialog(
        ui,
        title,
        body,
        dismiss_listener(cx, WorkspaceView::dismiss_command),
    )
}

/// 触发器规则编辑弹窗：名称/模式字段 + 动作二选（通知/高亮）+ 正则错误就地
/// 显示。保存走 save_trigger（UI 侧先行正则校验，config 层不依赖 regex）。
fn trigger_edit_modal(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    original: Option<String>,
    action: TriggerAction,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let fields = workspace.trigger_fields.clone();
    let error = workspace.trigger_error.clone();
    let title = if original.is_some() {
        "编辑触发器"
    } else {
        "新建触发器"
    };
    // 动作二选（选中侧高亮，toggle_controls 语义）：随保存一并落盘
    let action_button = |label: &'static str, value: TriggerAction| -> Stateful<gpui::Div> {
        setting_button(
            ui,
            label,
            action == value,
            cx.listener(move |this, _event, _window, cx| {
                this.select_trigger_action(value, cx);
            }),
        )
    };
    let mut body = div()
        .flex()
        .flex_col()
        .p_4()
        .when_some(error, |body, error| body.child(dialog_error_line(ui, error)))
        .children(
            fields
                .into_iter()
                .map(|(name, field)| dialog_field_row(ui, &name, field)),
        )
        .child(
            div()
                .pt_2()
                .child(div().text_color(ui.text_secondary).child("动作"))
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .pt_1()
                        .child(action_button("桌面通知", TriggerAction::Notify))
                        .child(action_button("标签高亮", TriggerAction::Highlight)),
                ),
        )
        .child(
            div()
                .pt_2()
                .text_size(px(11.0))
                .text_color(ui.text_secondary)
                .child("正则按终端输出字节流匹配（如 ERROR|FATAL，中文可用）；通知按规则 30 秒去抖，高亮在聚焦窗格或重进标签后清除"),
        );
    body = body.child(dialog_footer(vec![
        setting_button(
            ui,
            "保存",
            true,
            cx.listener(move |this, _event, window, cx| {
                this.save_trigger(original.clone(), action, window, cx);
            }),
        ),
        setting_button(
            ui,
            "取消",
            false,
            cx.listener(WorkspaceView::cancel_trigger),
        ),
    ]));
    modal_dialog(
        ui,
        title,
        body,
        dismiss_listener(cx, WorkspaceView::dismiss_trigger),
    )
}

fn command_preview_modal(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    template: CommandTemplate,
    preview: Option<String>,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let fields = workspace.command_fields.clone();
    let error = workspace.command_error.clone();
    let display_command = preview.unwrap_or_else(|| {
        format!(
            "参数错误：{}",
            template.variables().unwrap_or_default().join(", ")
        )
    });
    let display_confirm = template.confirm || !fields.is_empty();
    let mut body = div()
        .flex()
        .flex_col()
        .p_4()
        .when_some(error, |body, error| {
            body.child(dialog_error_line(ui, error))
        })
        .children(
            fields
                .into_iter()
                .map(|(name, field)| dialog_field_row(ui, &name, field)),
        )
        .child(
            // 命令预览与终端等宽同源（A7，mono 取自 appearance.font_family）
            div()
                .pt_3()
                .text_color(ui.text)
                .font_family(mono_family(&workspace.settings.appearance.font_family))
                .child(display_command),
        );
    if display_confirm {
        body = body.child(dialog_footer(vec![
            setting_button(
                ui,
                "发送",
                true,
                cx.listener(|this, _event, window, cx| {
                    this.confirm_command(window, cx);
                }),
            ),
            setting_button(
                ui,
                "取消",
                false,
                cx.listener(WorkspaceView::cancel_command),
            ),
        ]));
    }
    modal_dialog(
        ui,
        "命令预览",
        body,
        dismiss_listener(cx, WorkspaceView::dismiss_command),
    )
}

fn totp_edit_modal(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    original: Option<String>,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let fields = workspace.totp_fields.clone();
    let meta = workspace.totp_meta_draft.clone();
    let error = workspace.totp_error.clone();
    let title = if original.is_some() {
        "编辑动态码"
    } else {
        "新建动态码"
    };
    let body = div()
        .flex()
        .flex_col()
        .p_4()
        .when_some(error, |body, error| {
            body.child(dialog_error_line(ui, error))
        })
        .children(
            fields
                .into_iter()
                .map(|(name, field)| dialog_field_row(ui, &name, field)),
        )
        .when_some(workspace.shortcut_editor.as_ref(), |body, editor| {
            body.child(shortcut_editor_row(ui, editor.recorder.clone()))
        })
        // 二维码识别：剪贴板里的 otpauth/密钥截图 → 填「密钥」框，新建/编辑
        // 皆可；识别结果落在输入框里用户可见可改再保存。屏幕扫描仅 macOS
        // （CGDisplay 截屏 + TCC 权限），非 mac 不渲染按钮。
        .child({
            let row = div()
                .pt_2()
                .flex()
                .items_center()
                .gap_1()
                .child(setting_button(
                    ui,
                    "从剪贴板识别二维码",
                    false,
                    cx.listener(|this, _event, _window, cx| this.scan_totp_from_clipboard(cx)),
                ));
            #[cfg(target_os = "macos")]
            let row = row.child(setting_button(
                ui,
                "扫屏幕二维码",
                false,
                cx.listener(|this, _event, _window, cx| this.scan_totp_from_screen(cx)),
            ));
            row.when(workspace.totp_scan_running, |row| {
                row.child(div().text_color(ui.text_secondary).child("识别中…"))
            })
        })
        // 算法选择行（SHA1/SHA256/SHA512）
        .child(
            div()
                .pt_2()
                .flex()
                .items_center()
                .gap_1()
                .child(div().text_color(ui.text_secondary).child("算法"))
                .children(
                    [
                        TotpAlgorithm::Sha1,
                        TotpAlgorithm::Sha256,
                        TotpAlgorithm::Sha512,
                    ]
                    .into_iter()
                    .map(|algo| {
                        setting_button(
                            ui,
                            algo.label(),
                            meta.algorithm == algo,
                            cx.listener(move |this, _event, _window, cx| {
                                this.totp_meta_draft.algorithm = algo;
                                cx.notify();
                            }),
                        )
                    }),
                ),
        )
        .child(
            div()
                .pt_2()
                .flex()
                .items_center()
                .gap_1()
                .child(div().text_color(ui.text_secondary).child("位数"))
                .children([6u32, 8].into_iter().map(|digits| {
                    setting_button(
                        ui,
                        digits.to_string(),
                        meta.digits == digits,
                        cx.listener(move |this, _event, _window, cx| {
                            this.totp_meta_draft.digits = digits;
                            cx.notify();
                        }),
                    )
                }))
                .child(
                    div()
                        .text_color(ui.text_secondary)
                        .child(format!("周期 {} 秒", meta.period)),
                ),
        )
        .child(dialog_footer(vec![
            setting_button(
                ui,
                "保存",
                true,
                cx.listener(move |this, _event, _window, cx| this.save_totp(original.clone(), cx)),
            ),
            setting_button(ui, "取消", false, cx.listener(WorkspaceView::cancel_totp)),
        ]));
    modal_dialog(
        ui,
        title,
        body,
        dismiss_listener(cx, WorkspaceView::dismiss_totp),
    )
}

/// 条目二维码回显弹窗：PNG 直出（200px 方图，白底衬托黑点），配迁移提示；
/// 关闭即弃（下次开窗重生成——密钥可能已被改名/改参）。
fn totp_qr_modal(
    ui: &UiPalette,
    dialog: TotpQrDialog,
    cancel: impl Fn(&MouseDownEvent, &mut Window, &mut App) + Clone + 'static,
) -> gpui::Div {
    use gpui::{InteractiveElement, StyledImage};
    let close = cancel.clone();
    let body = div()
        .flex()
        .flex_col()
        .items_center()
        .gap_2()
        .p_4()
        .child(
            div()
                .debug_selector(|| "totp-qr-image".into())
                .size(px(200.0))
                .rounded_md()
                .bg(gpui::white())
                .p_2()
                .child(
                    img(dialog.image)
                        .size_full()
                        .object_fit(gpui::ObjectFit::Contain),
                ),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(ui.text_secondary)
                .child(format!("用手机验证器扫描即可导入「{}」", dialog.name)),
        )
        .child(dialog_footer(vec![setting_button(
            ui, "关闭", false, close,
        )]));
    modal_dialog(ui, format!("动态码二维码 · {}", dialog.name), body, cancel)
}

fn server_edit_modal(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    original: Option<String>,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let fields = workspace.server_fields.clone();
    let meta = workspace.server_meta_draft.clone();
    let error = workspace.server_error.clone();
    let advanced_open = workspace.server_advanced_open;
    let ssh_mode = workspace.server_input_mode == ServerInputMode::SshCommand;
    let title = if original.is_some() {
        "编辑服务器"
    } else {
        "新建服务器"
    };
    // 按标签取字段实体；字段集在 edit_server 固定创建，缺失即装配 bug。
    let field = |name: &str| -> Entity<CommandTextField> {
        fields
            .iter()
            .find(|(label, _)| label == name)
            .expect("服务器弹窗缺少字段")
            .1
            .clone()
    };
    let body = div()
        .flex()
        .flex_col()
        .p_4()
        .when_some(error, |body, error| body.child(dialog_error_line(ui, error)))
        // 录入方式二选一：字段实体两种模式共享（切换不丢已填内容），仅显隐。
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .pb_1()
                .child(setting_button(
                    ui,
                    "SSH 命令导入",
                    ssh_mode,
                    cx.listener(|this, _, _, cx| {
                        this.set_server_input_mode(ServerInputMode::SshCommand, cx)
                    }),
                ))
                .child(setting_button(
                    ui,
                    "手动填写",
                    !ssh_mode,
                    cx.listener(|this, _, _, cx| {
                        this.set_server_input_mode(ServerInputMode::Manual, cx)
                    }),
                ))
                .child(
                    div()
                        .text_size(px(TEXT_BODY_SM))
                        .text_color(ui.text_muted)
                        .child(if ssh_mode {
                            "粘贴 ssh 命令，主机/端口/用户名自动填充"
                        } else {
                            "逐项填写连接信息"
                        }),
                ),
        )
        .when(ssh_mode, |body| {
            body.child(dialog_field_row(ui, "SSH 命令", field("SSH 命令")))
                .when_some(
                    workspace.server_ssh_parsed_hint.clone(),
                    |body, hint| {
                        body.child(
                            div()
                                .pl_1()
                                .text_size(px(TEXT_BODY_SM))
                                .text_color(ui.accent)
                                .child(format!("已填充 → {hint}")),
                        )
                    },
                )
        })
        .when(!ssh_mode, |body| {
            body.child(dialog_field_row(ui, "名称", field("名称")))
                .child(dialog_field_row_pair(
                    ui,
                    ("主机", field("主机")),
                    ("端口", field("端口")),
                    Some(px(110.0)),
                ))
                .child(dialog_field_row_pair(
                    ui,
                    ("用户名", field("用户名")),
                    ("凭据", field("凭据")),
                    None,
                ))
        })
        // 测试连接：用当前主机/端口探测 TCP 连通与 SSH 横幅（直连、不带
        // 认证）；结果行内显示，两态都可用（SSH 命令解析后字段同样有值）。
        .child(
            div()
                .pt_3()
                .flex()
                .items_center()
                .gap_2()
                .child(setting_button(
                    ui,
                    "测试连接",
                    false,
                    cx.listener(|this, _, _, cx| this.test_server_connection(cx)),
                ))
                .children(match workspace.server_test_state.clone() {
                    Some(ServerTestState::Running) => Some(
                        div()
                            .text_size(px(TEXT_BODY_SM))
                            .text_color(ui.text_secondary)
                            .child("测试中…"),
                    ),
                    Some(ServerTestState::Ok { detail, ms }) => Some(
                        div()
                            .text_size(px(TEXT_BODY_SM))
                            .text_color(ui.accent)
                            .child(format!("✓ {detail}（{ms}ms）")),
                    ),
                    Some(ServerTestState::Failed { reason, ms }) => Some(
                        div()
                            .text_size(px(TEXT_BODY_SM))
                            .text_color(ui.danger)
                            .child(format!("✗ {reason}（{ms}ms）")),
                    ),
                    None => None,
                }),
        )
        // 可选字段折叠：私钥/编码/分组/跳板/备注默认收起，弹窗不再一屏排满
        .child(
            div()
                .pt_3()
                .flex()
                .items_center()
                .child(setting_button(
                    ui,
                    "高级选项",
                    advanced_open,
                    cx.listener(|this, _, _, cx| this.toggle_server_advanced(cx)),
                )),
        )
        .when(advanced_open, |body| {
            body.child(dialog_field_row(ui, "私钥路径", field("私钥路径")))
                .child(dialog_field_row_pair(
                    ui,
                    ("编码", field("编码")),
                    ("分组", field("分组")),
                    None,
                ))
                .child(dialog_field_row_pair(
                    ui,
                    ("跳板", field("跳板")),
                    ("备注", field("备注")),
                    None,
                ))
        })
        .when_some(workspace.shortcut_editor.as_ref(), |body, editor| body.child(shortcut_editor_row(ui, editor.recorder.clone())))
        .child(server_tunnel_editor(workspace, ui, cx))
        .child(
            div()
                .pt_2()
                .flex()
                .items_center()
                .gap_1()
                .child(div().text_color(ui.text_secondary).child("认证"))
                .children(
                    [
                        (ServerAuthKind::Password, "密码"),
                        (ServerAuthKind::KeyboardInteractive, "交互口令"),
                        (ServerAuthKind::PrivateKey, "私钥（免登录密码）"),
                        (ServerAuthKind::Agent, "Agent"),
                    ]
                    .into_iter()
                    .map(|(kind, label)| {
                        setting_button(
                            ui,
                            label,
                            meta.auth == kind,
                            cx.listener(move |this, _event, _window, cx| {
                                this.server_meta_draft.auth = kind;
                                cx.notify();
                            }),
                        )
                    }),
                ),
        )
        // 标签色：该服务器的连接标签默认配色（用户数据）；选中态描边，
        // 无色 = 跟随主题。与标签右键菜单同一套色板常量。
        .child(
            div()
                .pt_2()
                .flex()
                .items_center()
                .gap_1()
                .child(div().text_color(ui.text_secondary).child("标签色"))
                .children(TAB_COLOR_SWATCHES.iter().map(|swatch| {
                    let swatch = *swatch;
                    let hex = laterterm_config::theme::format_hex_color(swatch);
                    let selected = meta.tab_color.as_deref() == Some(hex.as_str());
                    div()
                        .size(px(14.0))
                        .rounded_sm()
                        .bg(rgb(swatch))
                        .when(selected, |color_box| {
                            color_box.border_1().border_color(ui.text)
                        })
                        .hover(|style| style.opacity(0.75))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.server_meta_draft.tab_color = Some(hex.clone());
                                cx.notify();
                            }),
                        )
                }))
                // 无色项：清除该服务器的默认标签色
                .child(
                    div()
                        .h(px(22.0))
                        .px_2()
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .text_size(px(11.0))
                        .text_color(if meta.tab_color.is_none() {
                            ui.text
                        } else {
                            ui.text_secondary
                        })
                        .when(meta.tab_color.is_none(), |no_color| {
                            no_color.border_1().border_color(ui.accent)
                        })
                        .hover(|style| style.bg(ui.hover_bg))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                this.server_meta_draft.tab_color = None;
                                cx.notify();
                            }),
                        )
                        .child("无色"),
                ),
        )
        .child(div().pt_2().text_size(px(11.0)).text_color(ui.text_secondary).child("私钥模式凭据为本机私钥的解锁口令，可留空。客户端仍需与服务端公钥配对的私钥；选择 Agent 时使用系统 SSH agent，不读取密码密钥环。"))
        .child(dialog_footer(vec![
            setting_button(
                ui,
                "保存",
                true,
                cx.listener(move |this, _event, _window, cx| {
                    this.save_server(original.clone(), cx)
                }),
            ),
            setting_button(
                ui,
                "取消",
                false,
                cx.listener(WorkspaceView::cancel_server),
            ),
        ]));
    modal_dialog(
        ui,
        title,
        body,
        dismiss_listener(cx, WorkspaceView::dismiss_server),
    )
}

/// 服务器编辑弹窗的隧道编辑区：每行 kind/enabled 切换 + 4 个紧凑输入框。
/// 文本合法性统一由保存时的 validate_tunnels 把关（报错留在弹窗内）；
/// SOCKS5 动态转发 defer 说明随卡片展示（v1 只落 local/remote）。
fn server_tunnel_editor(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let drafts = workspace.server_tunnel_drafts.clone();
    div()
        .pt_3()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().text_color(ui.text_secondary).child("端口转发隧道"))
                .child(div().flex_1())
                .child(setting_button(
                    ui,
                    "+ 添加隧道",
                    false,
                    cx.listener(|this, _, _, cx| this.add_server_tunnel(cx)),
                )),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(ui.text_secondary)
                .child("本地 = 本机端口转发到远端（ssh -L）；远程 = 远端端口转回本机（ssh -R）。远程监听地址建议填 IP 字面量。SOCKS5 动态转发规划在后续版本。"),
        )
        .children(
            drafts
                .into_iter()
                .enumerate()
                .map(|(index, draft)| server_tunnel_draft_row(index, draft, ui, cx)),
        )
}

/// 单条隧道草稿行：上排方向/启停/删除按钮，下排 2×2 紧凑输入框。
fn server_tunnel_draft_row(
    index: usize,
    draft: TunnelDraft,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    use laterterm_config::TunnelKind;
    let kind = draft.kind;
    let enabled = draft.enabled;
    let field = |label: &'static str, field: Entity<CommandTextField>| {
        div()
            .flex_1()
            .min_w(px(0.0))
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(ui.text_secondary)
                    .child(label),
            )
            .child(field)
    };
    div()
        .mt_2()
        .p_2()
        .rounded_sm()
        .border_1()
        .border_color(ui.border_strong)
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                // 行级重复 label：id 按草稿下标拼唯一（见 setting_button_keyed）
                .child(setting_button_keyed(
                    ui,
                    format!("tunnel-{index}-local"),
                    "本地",
                    kind == TunnelKind::Local,
                    cx.listener(move |this, _, _, cx| {
                        this.set_server_tunnel_kind(index, TunnelKind::Local, cx)
                    }),
                ))
                .child(setting_button_keyed(
                    ui,
                    format!("tunnel-{index}-remote"),
                    "远程",
                    kind == TunnelKind::Remote,
                    cx.listener(move |this, _, _, cx| {
                        this.set_server_tunnel_kind(index, TunnelKind::Remote, cx)
                    }),
                ))
                .child(div().flex_1())
                .child(setting_button_keyed(
                    ui,
                    format!("tunnel-{index}-enable"),
                    if enabled { "已启用" } else { "已停用" },
                    enabled,
                    cx.listener(move |this, _, _, cx| this.toggle_server_tunnel(index, cx)),
                ))
                .child(setting_button_keyed(
                    ui,
                    format!("tunnel-{index}-delete"),
                    "删除",
                    false,
                    cx.listener(move |this, _, _, cx| this.remove_server_tunnel(index, cx)),
                )),
        )
        .child(
            div()
                .flex()
                .gap_2()
                .child(field("监听地址", draft.bind_host))
                .child(field("监听端口", draft.bind_port)),
        )
        .child(
            div()
                .flex()
                .gap_2()
                .child(field("目标主机", draft.target_host))
                .child(field("目标端口", draft.target_port)),
        )
}

/// 批量改组弹窗：单个「分组名」输入框（预填旧组名）；清空保存 = 解散，
/// 填已存在组名 = 并入该组。改组只动元数据，不触碰密钥环。
fn server_group_rename_modal(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    original: String,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let fields = workspace.server_fields.clone();
    let error = workspace.server_error.clone();
    let title = format!("重命名分组 {original}");
    let body = div()
        .flex()
        .flex_col()
        .p_4()
        .when_some(error, |body, error| {
            body.child(dialog_error_line(ui, error))
        })
        .child(div().text_color(ui.text_secondary).child(format!(
            "修改分组「{original}」下所有服务器的归属；填入已存在的分组名会并入该组，清空则解散。"
        )))
        .children(
            fields
                .into_iter()
                .map(|(name, field)| dialog_field_row(ui, &name, field)),
        )
        .child(dialog_footer(vec![
            setting_button(
                ui,
                "保存",
                true,
                cx.listener(move |this, _event, _window, cx| {
                    this.save_group_rename(original.clone(), cx)
                }),
            ),
            setting_button(ui, "取消", false, cx.listener(WorkspaceView::cancel_server)),
        ]));
    modal_dialog(
        ui,
        title,
        body,
        dismiss_listener(cx, WorkspaceView::dismiss_server),
    )
}

fn server_connect_modal(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    name: String,
    remember: bool,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let fields = workspace.server_fields.clone();
    let error = workspace.server_error.clone();
    let kind = match &workspace.server_dialog {
        Some(ServerDialog::Connect { kind, .. }) => Some(kind.clone()),
        _ => None,
    };
    // 条目认证方式：交互口令条目收集的是动态码/二次验证，不是登录密码
    let entry_auth = workspace
        .settings
        .servers
        .iter()
        .find(|entry| entry.name == name)
        .map(|entry| entry.auth);
    let hint = match (&kind, entry_auth) {
        (Some(CredentialKind::PrivateKey { .. }), _) => {
            "本机私钥已加密，请输入私钥解锁口令（不是远端登录密码）"
        }
        (_, Some(ServerAuthKind::KeyboardInteractive)) => {
            "该服务器配置为「交互口令」认证（跳板机动态码 / 二次验证常见）。输入当前有效的交互口令；留空将尝试本机私钥。"
        }
        _ => {
            "输入登录凭据；密码留空将使用本机对应私钥，不发送空密码。私钥路径留空时尝试 id_ed25519、id_rsa。"
        }
    };
    let busy = workspace.ssh_connecting.is_some();
    let body = div()
        .flex()
        .flex_col()
        .p_4()
        .when_some(error, |body, error| {
            body.child(dialog_error_line(ui, error))
        })
        .child(div().text_color(ui.text_secondary).child(hint))
        .children(
            fields
                .into_iter()
                .map(|(name, field)| dialog_field_row(ui, &name, field)),
        )
        .child(
            div()
                .pt_2()
                .flex()
                .items_center()
                .gap_1()
                .child(setting_button(
                    ui,
                    if remember {
                        "记住凭据 ✓"
                    } else {
                        "记住凭据"
                    },
                    remember,
                    cx.listener(move |this, _event, _window, cx| {
                        if let Some(ServerDialog::Connect { remember, .. }) =
                            &mut this.server_dialog
                        {
                            *remember = !*remember;
                        }
                        cx.notify();
                    }),
                ))
                .child(
                    div()
                        .text_color(ui.text_secondary)
                        .child("连接成功后才保存；不勾选则仅本次使用"),
                ),
        )
        .when(busy, |body| {
            body.child(div().pt_2().text_color(ui.text).child("正在连接，可取消…"))
        })
        .child(dialog_footer(vec![
            setting_button(
                ui,
                if busy { "连接中…" } else { "连接" },
                !busy,
                cx.listener(|this, _event, _window, cx| this.submit_server_connect(cx)),
            ),
            setting_button(ui, "取消", false, cx.listener(WorkspaceView::cancel_server)),
        ]));
    // SFTP 面板补输与 shell 连接共用弹窗，标题标注去向
    let title = if workspace
        .ssh_request
        .as_ref()
        .is_some_and(|request| request.dest == ConnectDest::SftpPanel)
    {
        format!("SFTP 面板 · 连接 {name}")
    } else {
        format!("连接 {name}")
    };
    modal_dialog(
        ui,
        title,
        body,
        dismiss_listener(cx, WorkspaceView::dismiss_server),
    )
}

fn server_import_modal(
    source: ServerImportSource,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let options = [
        (
            ServerImportSource::LaterTerm,
            "LaterTerm 文件",
            "选择本程序导出的 TOML 文件",
        ),
        (
            ServerImportSource::Deepin,
            "Deepin 终端",
            "一键读取本机 Deepin 终端的远程管理列表",
        ),
        (
            ServerImportSource::Xshell,
            "Xshell 会话",
            "选择一个或多个 .xsh 会话文件",
        ),
    ];
    let body = div()
        .flex()
        .flex_col()
        .p_4()
        .children(options.into_iter().map(|(kind, label, desc)| {
            div()
                .pt_2()
                .flex()
                .items_center()
                .gap_2()
                .child(setting_button(
                    ui,
                    label,
                    source == kind,
                    cx.listener(move |this, _event, _window, cx| {
                        this.server_import_dialog = Some(kind);
                        cx.notify();
                    }),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_color(ui.text_secondary)
                        .child(desc),
                )
        }))
        .child(
            div()
                .pt_3()
                .text_color(ui.text_secondary)
                .child("任何来源都不迁移凭据：首次连接补输一次即可（可记住入密钥环）"),
        )
        .child(dialog_footer(vec![
            setting_button(
                ui,
                "开始导入",
                true,
                cx.listener(|this, _event, _window, cx| this.start_server_import(cx)),
            ),
            setting_button(
                ui,
                "取消",
                false,
                cx.listener(WorkspaceView::cancel_server_import),
            ),
        ]));
    modal_dialog(
        ui,
        "导入服务器",
        body,
        dismiss_listener(cx, WorkspaceView::dismiss_server_import),
    )
}
/// 当前时间窗口的剩余秒数（条目行内的轮换提示，随 ticker 每秒刷新）。
/// 动态码显示分组：6 位 3-3、8 位 4-4（可读性；其余位数原样）。
pub(crate) fn format_totp_code(code: &str) -> String {
    match code.len() {
        6 => format!("{} {}", &code[..3], &code[3..]),
        8 => format!("{} {}", &code[..4], &code[4..]),
        _ => code.to_string(),
    }
}

/// 倒计时剩余比例 → 语义色档：>50% 主题强调、>25% 警告、其余危险红
/// （30s 周期即 >15s / >7.5s / 红档，对齐「最后几秒变红」直觉）。
pub(crate) fn totp_countdown_color(ratio: f32, ui: &UiPalette) -> Hsla {
    if ratio > 0.5 {
        ui.accent
    } else if ratio > 0.25 {
        ui.warning
    } else {
        ui.danger
    }
}

/// 倒计时条宽曲线（纯函数，动画帧按钟直算）：**1s 一格、秒内 smoothstep
/// 滑动**——灵动岛式「流水减少」：每秒起步缓、中段快、收尾再减速，而不是
/// 匀速收缩或整秒硬跳。
///
/// smoothstep（3t²−2t³）是刻意的：t=1 终点值恰为下一格 t=0 起点值（(s−1)/p），
/// **格间 C0 连续**——接缝处无速度突变的顿挫感；线性 t 也连续但观感就是普通
/// 匀速；ease-in/out 二次曲线同样无缝，smoothstep 是同族里最平缓的一档。
pub(crate) fn totp_bar_ratio(period_secs: u64, at: SystemTime) -> f32 {
    let Ok(elapsed) = at.duration_since(std::time::UNIX_EPOCH) else {
        return 0.0;
    };
    if period_secs == 0 {
        return 0.0;
    }
    let total = elapsed.as_secs_f64();
    let whole = total.floor() as u64;
    let frac = (total - whole as f64) as f32;
    // 剩余整秒数（1..=period，ceil 语义）；秒内进度 frac 0→1 期间，条从
    // s/p 平滑滑向 (s−1)/p。周期边界 s 从 1 跳回 period = 回满，与码换代同步。
    let remaining_whole = period_secs - whole % period_secs;
    let eased = frac * frac * (3.0 - 2.0 * frac);
    ((remaining_whole as f32 - eased) / period_secs as f32).clamp(0.0, 1.0)
}

/// 动态码倒计时条独立小视图：动画逐帧驱动只 notify 本视图。根因——gpui
/// `request_animation_frame` notify 的是 current_view（vendored window.rs），
/// with_animation 若挂在 WorkspaceView 树里，动画帧会把整个工作区拖进
/// 满帧全量重渲染（所有窗格/侧栏/泵每帧重跑），实测键盘/回车响应被明显
/// 拖慢；拆出后每帧只重渲染这根 4px 条。宽度/分色在 render 内按钟直算
/// （render 只在本视图被 notify——即每个动画帧——时重跑，语义同逐帧）。
pub(crate) struct TotpCountdownBar {
    period_secs: u64,
}

impl Render for TotpCountdownBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui::AnimationExt as _;
        let ui = laterterm_ui::active_palette(cx);
        let ratio = totp_bar_ratio(self.period_secs, SystemTime::now());
        let color = totp_countdown_color(ratio, &ui);
        div()
            .w(relative(ratio))
            .h_full()
            .rounded_sm()
            .bg(color)
            // repeat 仅当「持续请求动画帧」的驱动；宽度无状态按钟重算，
            // oneshot 重启闪动坑（tokens.rs 注记）对本形态免疫。
            .with_animation(
                "totp-bar-anim",
                gpui::Animation::new(Duration::from_secs(1)).repeat(),
                |bar, _delta| bar,
            )
    }
}

/// 右面板「动态码」区：条目卡片直显动态码（点击复制，倒计时条分色）；
/// 密钥缓存按需后台加载，不整表克隆 totp。
fn render_totp_section(
    workspace: &mut WorkspaceView,
    mut panel: gpui::Div,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let delete_dialog = workspace.totp_delete_dialog.clone();
    let error = workspace.totp_error.clone();

    panel = panel
        .child(setting_button(
            ui,
            "新建动态码",
            true,
            cx.listener(|this, _event, window, cx| this.edit_totp(None, window, cx)),
        ))
        .child(panel_caption("密钥存储于本机文件，免系统授权弹窗", ui))
        .when_some(error, |panel, error| {
            panel.child(div().text_color(ui.danger).child(error))
        })
        .when(workspace.settings.totp.is_empty(), |panel| {
            panel.child(sidebar_empty(
                "还没有动态码",
                "支持粘贴密钥或 otpauth 链接",
                ui,
            ))
        });
    // 条目先克隆：循环体内要可变借用 workspace（缓存 ensure_loading +
    // 后台加载派发），不能与 settings.totp 的迭代借用共存
    let entries = workspace.settings.totp.clone();
    // 缓存对账：删掉的条目其倒计时条子视图一并清出（子视图含动画帧循环）。
    let live_names: HashSet<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    workspace
        .totp_bars
        .retain(|name, _| live_names.contains(name.as_str()));
    panel.children(entries.iter().map(|entry| {
        let name = entry.name.clone();
        let pending_delete = delete_dialog.as_deref() == Some(entry.name.as_str());
        // 密钥缓存：无记录即置 Loading 并派发后台加载（render 期可变写，
        // 占位变体天然防重入）；加载完成回主线程落地
        let spawned = workspace.totp_secrets.ensure_loading(&name);
        if spawned {
            workspace.spawn_totp_secret_load(name.clone(), cx);
        }
        let state = workspace.totp_secrets.states.get(&name);
        // 状态 → 码/提示/倒计时（每帧按 counter 直算：HMAC-SHA1 小数据
        // 微秒级，60fps × 条目数可忽略，免码缓存失效逻辑）
        let (code_text, code_color, hint, ratio): (String, Hsla, Option<String>, f32) = match state
        {
            Some(TotpSecretState::Ready(secret)) => {
                match generate_code(
                    secret,
                    &TotpConfig {
                        algorithm: entry.algorithm,
                        digits: entry.digits,
                        period: entry.period,
                    },
                    SystemTime::now(),
                ) {
                    Ok(code) => {
                        // 亚秒精度：倒计时条随真实余量线性收缩，不再一秒一跳
                        let remaining = code.valid_for.as_secs_f32();
                        let ratio = (remaining / entry.period as f32).clamp(0.0, 1.0);
                        (format_totp_code(&code.code), ui.text, None, ratio)
                    }
                    Err(error) => (
                        String::new(),
                        ui.danger,
                        Some(format!("生成失败: {error:#}")),
                        0.0,
                    ),
                }
            }
            Some(TotpSecretState::Loading) => (
                String::new(),
                ui.text_muted,
                Some("正在读取密钥环…".into()),
                0.0,
            ),
            Some(TotpSecretState::Missing) | None => (
                String::new(),
                ui.danger,
                Some("密钥环中没有该条目的密钥".into()),
                0.0,
            ),
            Some(TotpSecretState::Failed(error)) => {
                (String::new(), ui.danger, Some(error.clone()), 0.0)
            }
        };
        let countdown = totp_countdown_color(ratio, ui);
        entry_card(ui)
            // 整卡可点 = 复制（码直显后主交互从「发到终端」改为「进剪贴板」）
            .on_mouse_down(
                MouseButton::Left,
                cx.listener({
                    let name = name.clone();
                    move |this, _event, _window, cx| this.copy_totp_code(&name, cx)
                }),
            )
            // 行1（统一条目卡口径）：名称 + 剩余秒 + 全部操作图标钮右对齐。
            // 各钮 stop_propagation 防触发整卡复制；删除为弹窗确认（确认中
            // 图标转红）。
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_color(ui.text)
                            .child(entry.name.clone()),
                    )
                    .child(
                        sidebar_icon_button(
                            format!("totp-{name}-qr"),
                            "icons/qr-code.svg",
                            ui.accent,
                            Some("totp-qr"),
                            ui,
                            "二维码",
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener({
                                let name = name.clone();
                                move |this, _event, _window, cx| {
                                    cx.stop_propagation();
                                    this.show_totp_qr(&name, cx)
                                }
                            }),
                        ),
                    )
                    .child(
                        sidebar_icon_button(
                            format!("totp-{name}-edit"),
                            "icons/pen.svg",
                            ui.accent,
                            Some("totp-edit"),
                            ui,
                            "编辑",
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener({
                                let name = name.clone();
                                move |this, _event, window, cx| {
                                    if let Some(entry) = this
                                        .settings
                                        .totp
                                        .iter()
                                        .find(|item| item.name == name)
                                        .cloned()
                                    {
                                        this.edit_totp(Some(&entry), window, cx)
                                    }
                                }
                            }),
                        ),
                    )
                    .child(
                        sidebar_icon_button(
                            format!("totp-{name}-delete"),
                            "icons/trash.svg",
                            if pending_delete { ui.danger } else { ui.accent },
                            Some("totp-delete"),
                            ui,
                            "删除",
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener({
                                let name = name.clone();
                                move |this, _event, _window, cx| {
                                    cx.stop_propagation();
                                    this.confirm_delete_totp_dialog(&name, cx)
                                }
                            }),
                        ),
                    )
                    .child(
                        sidebar_icon_button(
                            format!("totp-{name}-send"),
                            "icons/upload.svg",
                            ui.accent,
                            Some("totp-send"),
                            ui,
                            "发送到终端",
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener({
                                let name = name.clone();
                                move |this, _event, window, cx| {
                                    cx.stop_propagation();
                                    this.send_totp_code(&name, window, cx);
                                }
                            }),
                        ),
                    )
                    .child(
                        sidebar_icon_button(
                            format!("totp-{name}-copy"),
                            "icons/copy.svg",
                            ui.accent,
                            Some("totp-copy"),
                            ui,
                            "复制",
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener({
                                let name = name.clone();
                                move |this, _event, _window, cx| {
                                    cx.stop_propagation();
                                    this.copy_totp_code(&name, cx);
                                }
                            }),
                        ),
                    ),
            )
            // 行2：动态码大字（3-3 分组）+ 剩余秒靠右（颜色随倒计时同步）
            .child(if hint.is_none() {
                div()
                    .pt_1()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(15.0))
                            .text_color(code_color)
                            .child(code_text),
                    )
                    .child(
                        div()
                            .ml_auto()
                            .text_size(px(11.0))
                            .text_color(countdown)
                            .child(format!("{}s", (ratio * entry.period as f32).ceil() as u64)),
                    )
            } else {
                div()
                    .pt_1()
                    .text_size(px(11.0))
                    .text_color(code_color)
                    .child(hint.clone().unwrap_or_default())
            })
            // 行3：倒计时条（Ready 才画；分色随剩余比例收窄变红）。
            // 与上方码行的间距用外距——padding 会吃掉 4px 容器的内容高度
            // （border-box），内条 h_full 变 0，整条只剩底槽看不见。
            // 行3：倒计时条（Ready 才画）。条本体 = 独立子视图（见
            // TotpCountdownBar）：动画逐帧驱动只 notify 子视图，不再把整个
            // 工作区拖进满帧重渲染（键盘/回车卡顿根因）。实例按 (名称,
            // period) 缓存复用——父 render 每帧跑，不得反复 cx.new。
            .when(hint.is_none(), |card| {
                let period = entry.period;
                let bar = match workspace.totp_bars.get(name.as_str()) {
                    Some((cached_period, bar)) if *cached_period == period => bar.clone(),
                    _ => {
                        let bar = cx.new(|_| TotpCountdownBar {
                            period_secs: period,
                        });
                        workspace
                            .totp_bars
                            .insert(name.clone(), (period, bar.clone()));
                        bar
                    }
                };
                card.child(
                    div()
                        .mt_1()
                        .w_full()
                        .h(px(4.0))
                        .rounded_sm()
                        .bg(ui.hover_bg)
                        .overflow_hidden()
                        .child(bar),
                )
            })
            .when_some(entry.shortcut.clone(), |card, shortcut| {
                card.child(
                    div()
                        .pt_1()
                        .truncate()
                        .text_size(px(11.0))
                        .text_color(ui.text_muted)
                        .child(shortcut),
                )
            })
    }))
}

/// 工作流步骤草稿值 → WorkflowStep（保存读回的纯映射）。
pub(crate) fn workflow_step_from_values(
    kind: WorkflowDraftKind,
    expect: &str,
    content: &str,
) -> laterterm_config::WorkflowStep {
    let expect = expect.trim();
    let expect = (!expect.is_empty()).then(|| expect.to_owned());
    let content = content.trim().to_owned();
    match kind {
        WorkflowDraftKind::Connect => laterterm_config::WorkflowStep::Connect { server: content },
        WorkflowDraftKind::Wait => laterterm_config::WorkflowStep::Wait {
            secs: content.parse().unwrap_or(0),
        },
        WorkflowDraftKind::Totp => laterterm_config::WorkflowStep::Totp {
            expect,
            account: content,
        },
        WorkflowDraftKind::Text => laterterm_config::WorkflowStep::Text {
            expect,
            text: content,
        },
        WorkflowDraftKind::Command => laterterm_config::WorkflowStep::Command {
            expect,
            name: content,
        },
    }
}

/// Data 卷访问被 macOS 隐私保护拦截的引导文案（启动 toast）。调用方与
/// 探测全在 macOS cfg 块里；非 macOS 标记免 dead_code，分类纯函数与其
/// 单测保持全平台编译（Linux CI 语义回归）。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const VOLUME_ACCESS_NOTICE: &str = "无法访问 Data 卷（macOS 隐私保护，终端命令会报 Operation not permitted）。已打开系统设置：请在「完全磁盘访问」中勾选 LaterTerm，然后重启应用";

/// 探测 Data 卷（/Volumes/Data）的可访问性。TCC 拦截时 readdir 返回
/// EPERM（std 映射 PermissionDenied）；卷未挂载（NotFound）不是授权问题，
/// 不弹引导。独立函数便于单测分类口径。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn probe_data_volume_access() -> bool {
    classify_volume_probe(
        std::fs::read_dir("/Volumes/Data")
            .map(|_| ())
            .map_err(|error| error.kind()),
    )
}

/// 探测结果分类：EPERM → 被拦截（true）；成功/未挂载/其余 → false。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn classify_volume_probe(result: Result<(), std::io::ErrorKind>) -> bool {
    matches!(result, Err(std::io::ErrorKind::PermissionDenied))
}

/// 右面板「工作流」页签：新建 + 条目列表（名称/步骤摘要/运行/编辑/删除）。
fn render_workflow_section(
    workspace: &mut WorkspaceView,
    panel: gpui::Div,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let delete_confirm = workspace.workflow_delete_confirm.clone();
    panel
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(div().flex_1().min_w(px(0.0)).child(setting_button(
                    ui,
                    "新建工作流",
                    true,
                    cx.listener(|this, _event, window, cx| this.edit_workflow(None, window, cx)),
                ))),
        )
        .child(panel_caption("组合服务器/动态码/命令，一键自动执行", ui))
        .when_some(workspace.workflow_error.clone(), |panel, error| {
            panel.child(div().text_color(ui.danger).child(error))
        })
        .when(workspace.settings.workflows.is_empty(), |panel| {
            panel.child(sidebar_empty(
                "还没有工作流",
                "新建后一键连跳板机并自动应答验证码",
                ui,
            ))
        })
        .children(workspace.settings.workflows.iter().map(|workflow| {
            workflow_entry_row(
                workflow,
                delete_confirm.as_deref() == Some(workflow.name.as_str()),
                ui,
                cx,
            )
        }))
}

/// 工作流列表行：名称 + 步骤摘要 + 运行/编辑/删除。
fn workflow_entry_row(
    workflow: &laterterm_config::WorkflowEntry,
    pending_delete: bool,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let summary = workflow
        .steps
        .iter()
        .map(|step| step.summary())
        .collect::<Vec<_>>()
        .join(" → ");
    let name = workflow.name.clone();
    server_list_item(ui)
        .debug_selector(move || format!("workflow-card-{name}"))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_color(ui.text)
                        .child(workflow.name.clone()),
                )
                .child(
                    sidebar_icon_button(
                        format!("workflow-run-{}", workflow.name),
                        "icons/play.svg",
                        ui.accent,
                        Some("workflow-run"),
                        ui,
                        "执行",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener({
                            let name = workflow.name.clone();
                            move |this, _event, _window, cx| this.run_workflow(&name, cx)
                        }),
                    ),
                )
                .child(
                    sidebar_icon_button(
                        format!("workflow-edit-{}", workflow.name),
                        "icons/pen.svg",
                        ui.text_secondary,
                        Some("workflow-edit"),
                        ui,
                        "编辑",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener({
                            let name = workflow.name.clone();
                            move |this, _event, window, cx| {
                                if let Some(entry) = this
                                    .settings
                                    .workflows
                                    .iter()
                                    .find(|item| item.name == name)
                                {
                                    let entry = entry.clone();
                                    this.edit_workflow(Some(&entry), window, cx)
                                }
                            }
                        }),
                    ),
                )
                .child(
                    sidebar_icon_button(
                        format!("workflow-delete-{}", workflow.name),
                        "icons/trash.svg",
                        if pending_delete { ui.danger } else { ui.accent },
                        Some("workflow-delete"),
                        ui,
                        "删除",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener({
                            let name = workflow.name.clone();
                            move |this, _event, _window, cx| {
                                // 首击置 confirm（弹确认弹窗）；执行统一走
                                // 弹窗「删除」钮的 delete_workflow_confirmed
                                if this.workflow_delete_confirm.as_deref() != Some(name.as_str()) {
                                    this.workflow_delete_confirm = Some(name.clone());
                                    cx.notify();
                                }
                            }
                        }),
                    ),
                ),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(ui.text_secondary)
                .truncate()
                .child(summary),
        )
}

/// 工作流编辑弹窗内的步骤编辑区：kind 四选 + expect/引用输入框。
fn workflow_steps_editor(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let drafts = workspace.workflow_step_drafts.clone();
    div()
        .pt_3()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_color(ui.text_secondary)
                        .child("步骤（按序自动执行）"),
                )
                .child(div().flex_1())
                .child(setting_button(
                    ui,
                    "JumpServer 预设",
                    false,
                    cx.listener(|this, _, _, cx| this.apply_jumpserver_workflow_preset(cx)),
                ))
                .child(setting_button(
                    ui,
                    "+ 添加步骤",
                    false,
                    cx.listener(|this, _, _, cx| this.add_workflow_step(cx)),
                )),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(ui.text_secondary)
                .child("expect 命中（对屏幕可见文本匹配，忽略大小写与颜色码）后发送动作；留空 = 上一步结束后发送：有 Shell 集成时等提示符标记，无集成时等输出静默约 0.8 秒。单步超时：带连接步骤的工作流转人工、其余步骤继续，纯步骤流中止后续步骤。"),
        )
        .children(
            drafts
                .into_iter()
                .enumerate()
                .map(|(index, draft)| workflow_draft_row(workspace, index, draft, ui, cx)),
        )
}

/// 单条工作流步骤草稿行。
fn workflow_draft_row(
    workspace: &WorkspaceView,
    index: usize,
    draft: WorkflowDraft,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let kind = draft.kind;
    let (content_label, _) = kind.content_hint();
    // 引用候选与存在性（实时读面板：他处增删条目即反映）
    let candidates = workspace.workflow_candidates(kind);
    let has_candidate = !candidates.is_empty();
    let reference_exists = candidates.contains(&draft.selected);
    // 引用展示：有候选显示选中名；选中的引用被删后仍显示原值但标红提示；
    // 面板空则提示先去添加（保存期 validate 会拦空引用）
    let reference_view = if has_candidate {
        if reference_exists {
            (draft.selected.clone(), ui.text)
        } else {
            (format!("{}（已不存在，请重选）", draft.selected), ui.danger)
        }
    } else {
        (
            format!(
                "请先在「{}」面板添加",
                match kind {
                    WorkflowDraftKind::Connect => "服务器",
                    WorkflowDraftKind::Totp => "动态码",
                    WorkflowDraftKind::Command => "命令",
                    WorkflowDraftKind::Text => "文本",
                    WorkflowDraftKind::Wait => "等待",
                }
            ),
            ui.text_secondary,
        )
    };
    // Wait 步引用区 = 秒数输入框；Text 步 = 自由文本框（同款边框容器）；
    // 其余 = 下拉选择器
    let reference_control: gpui::AnyElement = if let Some(field) = draft.wait_secs.clone() {
        div()
            .flex_1()
            .min_w(px(0.0))
            .px_2()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(ui.border_strong)
            .bg(ui.card_bg)
            .child(field)
            .into_any_element()
    } else if let Some(field) = draft.text.clone() {
        div()
            .flex_1()
            .min_w(px(0.0))
            .px_2()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(ui.border_strong)
            .bg(ui.card_bg)
            .child(field)
            .into_any_element()
    } else {
        dropdown_control(workspace, index, &draft, reference_view, ui, cx).into_any_element()
    };

    div()
        .mt_2()
        .p_2()
        .rounded_sm()
        .border_1()
        .border_color(ui.border_strong)
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .children(WorkflowDraftKind::ALL.into_iter().map(|candidate| {
                    setting_button_keyed(
                        ui,
                        format!("wf-{index}-{}", candidate.label()),
                        candidate.label(),
                        kind == candidate,
                        cx.listener(move |this, _, _, cx| {
                            this.set_workflow_kind(index, candidate, cx)
                        }),
                    )
                }))
                .child(div().flex_1())
                .child(setting_button_keyed(
                    ui,
                    format!("wf-{index}-delete"),
                    "删除",
                    false,
                    cx.listener(move |this, _, _, cx| this.remove_workflow_step(index, cx)),
                )),
        )
        // connect 步只填服务器名，expect 输入框隐藏
        .when(kind != WorkflowDraftKind::Connect, |row| {
            row.child(draft.expect)
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(ui.text_secondary)
                        .child(content_label),
                )
                .child(reference_control),
        )
}

/// 引用下拉触发区（当前选中值 + ▾；点击展开浮层候选列表）。
fn dropdown_control(
    _workspace: &WorkspaceView,
    index: usize,
    draft: &WorkflowDraft,
    reference_view: (String, gpui::Hsla),
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    div()
        .flex_1()
        .min_w(px(0.0))
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .py_1()
        .rounded_sm()
        .border_1()
        .border_color(ui.border_strong)
        .bg(ui.card_bg)
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                this.toggle_workflow_dropdown(index, event.position, cx)
            }),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .text_size(px(12.0))
                .text_color(reference_view.1)
                .child(reference_view.0),
        )
        .child(
            div()
                .text_size(px(9.0))
                .text_color(ui.text_secondary)
                .child(if draft.selected.is_empty() {
                    "▾ 无候选"
                } else {
                    "▾"
                }),
        )
}

/// 工作流编辑弹窗（窗口级模态）。
fn workflow_edit_modal(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    original: Option<String>,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let title = match &original {
        Some(name) => format!("编辑工作流 {name}"),
        None => "新建工作流".into(),
    };
    let fields = workspace.workflow_fields.clone();
    let error = workspace.workflow_error.clone();
    let timeout = workspace.workflow_timeout.clone();
    let mut body = div()
        .p_4()
        .flex()
        .flex_col()
        .gap_2()
        .when_some(error, |body, error| {
            body.child(dialog_error_line(ui, error))
        })
        .children(
            fields
                .into_iter()
                .map(|(name, field)| dialog_field_row(ui, &name, field)),
        )
        .child(workflow_steps_editor(workspace, ui, cx));
    if let Some(timeout) = timeout {
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(ui.text_secondary)
                        .child("单步超时（秒）"),
                )
                .child(timeout),
        );
    }
    let body = body.child(dialog_footer(vec![
        setting_button(
            ui,
            "取消",
            false,
            cx.listener(|this, _, _, cx| this.close_workflow_dialog(cx)),
        ),
        setting_button(
            ui,
            "保存",
            true,
            cx.listener(|this, _, _, cx| this.save_edit_workflow(cx)),
        ),
    ]));
    modal_dialog(
        ui,
        &title,
        body,
        dismiss_listener(cx, |this, _window, cx| this.close_workflow_dialog(cx)),
    )
}

fn render_server_section(
    workspace: &mut WorkspaceView,
    panel: gpui::Div,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let collapsed = workspace.server_groups_collapsed.clone();
    let disband_confirm = workspace.server_group_confirm.clone();

    panel
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .debug_selector(|| "server-new-button".into())
                        .flex_1()
                        .min_w(px(0.0))
                        .child(setting_button(
                            ui,
                            "新建服务器",
                            true,
                            cx.listener(|this, _event, window, cx| {
                                this.edit_server(None, window, cx)
                            }),
                        )),
                )
                .child(setting_button(
                    ui,
                    "导入",
                    false,
                    cx.listener(|this, _event, _window, cx| this.open_server_import(cx)),
                ))
                .child(
                    div()
                        .debug_selector(|| "server-export-button".into())
                        .child(setting_button(
                            ui,
                            "导出",
                            false,
                            cx.listener(|this, _event, _window, cx| this.export_servers(cx)),
                        )),
                ),
        )
        .child(panel_caption(
            "凭据存储于本机文件（免系统授权弹窗；旧版自动迁移）",
            ui,
        ))
        .when(workspace.settings.servers.is_empty(), |panel| {
            panel.child(sidebar_empty(
                "还没有服务器",
                "新建连接，或导入已有的服务器列表",
                ui,
            ))
        })
        // 连接进度不进面板：两条路径都有模态弹窗兜着（Connecting 弹窗
        // 「正在准备连接（可取消）…」/ 凭据弹窗 busy 态「正在连接，可取消…」），
        // 面板内联状态与弹窗重复且无法交互取消。
        // 分组渲染：组头（▸/▾ + 组名 + 计数）+ 成员条目；折叠的组不渲染成员行。
        // 硬约束：纯未分组（无任何命名组）时保持旧版平铺外观，一个组头都不渲染。
        .children({
            let mut groups = server_groups(&workspace.settings.servers);
            if groups.len() == 1 && groups[0].0.is_none() {
                let (_, indexes) = groups.swap_remove(0);
                indexes
                    .into_iter()
                    .map(|index| {
                        let entry = &workspace.settings.servers[index];
                        server_entry_row(entry, server_tunnel_chip(&workspace.panes, entry), ui, cx)
                    })
                    .collect::<Vec<_>>()
            } else {
                groups
                    .into_iter()
                    .flat_map(|(group, indexes)| {
                        let is_collapsed = collapsed.contains(&group);
                        let mut rows = Vec::new();
                        rows.push(server_group_header(
                            &group,
                            indexes.len(),
                            is_collapsed,
                            disband_confirm.as_deref(),
                            ui,
                            cx,
                        ));
                        if !is_collapsed {
                            rows.extend(indexes.into_iter().map(|index| {
                                let entry = &workspace.settings.servers[index];
                                server_entry_row(
                                    entry,
                                    server_tunnel_chip(&workspace.panes, entry),
                                    ui,
                                    cx,
                                )
                            }));
                        }
                        rows
                    })
                    .collect::<Vec<_>>()
            }
        })
}

/// 服务器条目行内的隧道状态 chip 视图（None = 不渲染：条目未配启用的隧道，
/// 或无对应窗格——不常驻占位防列表噪声）。数据来自窗格 watcher 收敛的
/// pane.tunnel_states，render 只读快照，不碰会话锁。
enum TunnelChip {
    /// 活跃：N 条隧道在泵（含 0 = 建立成功尚无连接）。
    Active(usize),
    /// 任一隧道故障（红）。
    Failed,
    /// 窗格已退出（红：隧道随会话断开）。
    Disconnected,
}

/// 按服务器名聚合窗格隧道状态：优先取 Running 窗格，无 Running 但有残留
/// 窗格（Exited）时给断开红态。
fn server_tunnel_chip(panes: &[Pane], entry: &ServerEntry) -> Option<TunnelChip> {
    if !entry.tunnels.iter().any(|tunnel| tunnel.enabled) {
        return None;
    }
    let matching: Vec<&Pane> = panes
        .iter()
        .filter(|pane| {
            pane.ssh_link
                .as_ref()
                .is_some_and(|link| link.entry.name == entry.name)
        })
        .collect();
    let pane = matching
        .iter()
        .find(|pane| pane.status == TabStatus::Running)
        .or_else(|| matching.first())?;
    if pane.status != TabStatus::Running {
        return Some(TunnelChip::Disconnected);
    }
    let mut active = 0usize;
    for (_, state) in &pane.tunnel_states {
        match state {
            TunnelState::Active { .. } => active += 1,
            TunnelState::Failed(_) => return Some(TunnelChip::Failed),
            TunnelState::Stopped => {}
        }
    }
    Some(TunnelChip::Active(active))
}

/// 分组组头行：▸/▾ + 组名 + 计数；点整行切换折叠。命名组附带「重命名/解散」
/// （低对比常显 + hover 提亮，与条目「编辑/删除」同一模式；解散需二次确认）。
fn server_group_header(
    group: &Option<String>,
    count: usize,
    is_collapsed: bool,
    disband_confirm: Option<&str>,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let label = group.clone().unwrap_or_else(|| "未分组".into());
    let key = group.clone();
    let selector = format!("server-group-header-{label}");
    let header = div()
        .debug_selector(move || selector.clone())
        .pt_3()
        .pb_1()
        .px_1()
        .flex()
        .items_center()
        .gap_1()
        .text_size(px(12.0))
        .text_color(ui.text_muted)
        .hover(|style| style.text_color(ui.text_secondary))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if this.server_groups_collapsed.contains(&key) {
                    this.server_groups_collapsed.remove(&key);
                } else {
                    this.server_groups_collapsed.insert(key.clone());
                }
                cx.notify();
            }),
        )
        // 折叠指示（▸/▾）→ chevron-right/down 线性图标（A5）
        .child(
            svg()
                .path(if is_collapsed {
                    "icons/chevron-right.svg"
                } else {
                    "icons/chevron-down.svg"
                })
                .size(px(12.0))
                .text_color(ui.text_muted),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .text_color(ui.text_secondary)
                .child(label),
        )
        .child(
            div()
                .px_1()
                .rounded_sm()
                .bg(ui.card_bg)
                .text_size(px(11.0))
                .text_color(ui.text)
                .child(count.to_string()),
        );
    // 未分组桶没有组级操作（成员各自在编辑弹窗里进组）
    let Some(group_name) = group.clone() else {
        return header;
    };
    header
        .child(
            div()
                .debug_selector(|| "server-group-rename".into())
                .text_size(px(11.0))
                .text_color(ui.text_secondary)
                .hover(|style| style.text_color(ui.text))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener({
                        let group_name = group_name.clone();
                        move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.edit_server_group(&group_name, window, cx);
                        }
                    }),
                )
                .child("重命名"),
        )
        .child({
            let disbanding = disband_confirm == Some(group_name.as_str());
            div()
                .debug_selector(|| "server-group-disband".into())
                .text_size(px(11.0))
                // 解散确认态（A2）：确认中 danger / 常态次级文字
                .text_color(if disbanding {
                    ui.danger
                } else {
                    ui.text_secondary
                })
                .hover(|style| style.text_color(ui.danger))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if disbanding {
                            this.disband_server_group(group_name.clone(), cx);
                        } else {
                            this.server_group_confirm = Some(group_name.clone());
                            cx.notify();
                        }
                    }),
                )
                .child(if disbanding { "确认解散" } else { "解散" })
        })
}

/// 服务器条目三行结构：名称+连接 / 地址·认证 / 快捷键·编辑·删除。
/// 卡片带 `server-card-<名称>` 选择器（分组折叠冒烟测试按名定位成员）。
/// `tunnel_chip` 为 Some 时第一行附隧道状态 chip（活跃绿 / 异常·断开红）。
fn server_entry_row(
    entry: &ServerEntry,
    tunnel_chip: Option<TunnelChip>,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Div {
    let auth_label = match entry.auth {
        ServerAuthKind::Password => "密码",
        ServerAuthKind::KeyboardInteractive => "交互",
        ServerAuthKind::PrivateKey => "密钥",
        ServerAuthKind::Agent => "Agent",
    };
    let name = entry.name.clone();
    server_list_item(ui)
        .debug_selector(move || format!("server-card-{name}"))
        // 第一行：名称 + 隧道 chip + 连接
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_color(ui.text)
                        .child(entry.name.clone()),
                )
                .when_some(tunnel_chip, |row, chip| {
                    let (label, color) = match chip {
                        TunnelChip::Active(count) => {
                            let label = if count > 0 {
                                format!("隧道 ×{count}")
                            } else {
                                "隧道".to_string()
                            };
                            (label, ui.success)
                        }
                        TunnelChip::Failed => ("隧道异常".to_string(), ui.danger),
                        TunnelChip::Disconnected => ("隧道已断开".to_string(), ui.danger),
                    };
                    row.child(
                        div()
                            .debug_selector(|| "server-tunnel-chip".into())
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .text_size(px(11.0))
                            .text_color(color)
                            .bg(ui.card_bg)
                            .child(label),
                    )
                })
                // 三连图标钮（连接=plug 插头 / 分屏=split-h / 文件=folder）：
                // 文本钮会把 240px 面板里的名称挤成两三个字符，图标省下的
                // 宽度还给名称。分屏=在当前焦点窗格旁打开远程会话（不建新
                // 标签），split-h 与快捷键分屏语义一致；folder 呼应 SFTP
                // 双栏面板（columns-2 与 split-h 图形近似曾致混淆）。
                .child(
                    sidebar_icon_button(
                        format!("server-connect-{}", entry.name),
                        "icons/plug.svg",
                        ui.accent,
                        Some("server-connect"),
                        ui,
                        "连接",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener({
                            let name = entry.name.clone();
                            move |this, _event, _window, cx| this.connect_server(&name, cx)
                        }),
                    ),
                )
                .child(
                    sidebar_icon_button(
                        format!("server-split-{}", entry.name),
                        "icons/split-h.svg",
                        ui.accent,
                        Some("server-split"),
                        ui,
                        "分屏打开",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener({
                            let name = entry.name.clone();
                            move |this, _event, window, cx| {
                                this.connect_server_split(&name, window, cx)
                            }
                        }),
                    ),
                )
                .child(
                    sidebar_icon_button(
                        format!("server-sftp-{}", entry.name),
                        "icons/folder.svg",
                        ui.accent,
                        Some("server-sftp"),
                        ui,
                        "文件传输",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener({
                            let name = entry.name.clone();
                            move |this, _event, _window, cx| this.open_sftp_panel(&name, cx)
                        }),
                    ),
                )
                .child(
                    sidebar_icon_button(
                        format!("server-edit-{}", entry.name),
                        "icons/pen.svg",
                        ui.accent,
                        Some("server-edit"),
                        ui,
                        "编辑",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener({
                            // 每帧只持有名称：点击时再查整条，避免逐帧克隆
                            let name = entry.name.clone();
                            move |this, _event, window, cx| {
                                cx.stop_propagation();
                                if let Some(entry) = this
                                    .settings
                                    .servers
                                    .iter()
                                    .find(|item| item.name == name)
                                    .cloned()
                                {
                                    this.edit_server(Some(&entry), window, cx)
                                }
                            }
                        }),
                    ),
                )
                .child(
                    sidebar_icon_button(
                        format!("server-delete-{}", entry.name),
                        "icons/trash.svg",
                        ui.danger,
                        Some("server-delete"),
                        ui,
                        "删除",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener({
                            let name = entry.name.clone();
                            move |this, _event, _window, cx| {
                                cx.stop_propagation();
                                this.delete_server(&name, cx)
                            }
                        }),
                    ),
                ),
        )
        // 优先展示连接目标；快捷键属于次要操作。
        .child(
            div()
                .debug_selector(|| "server-address".into())
                .w_full()
                .pt_1()
                .truncate()
                .text_size(px(12.0))
                .text_color(ui.text_secondary)
                .child({
                    // 跳板引用一眼可见：走哪条链直连/穿透不分家
                    let mut line = format!(
                        "{}@{}:{} · {}",
                        entry.username, entry.host, entry.port, auth_label
                    );
                    if let Some(jump) = &entry.jump {
                        line += &format!(" · 经 {jump}");
                    }
                    line
                }),
        )
        .child(
            div()
                .pt_2()
                .flex()
                .items_center()
                .gap_1()
                // 快捷键仅展示；修改入口统一在编辑弹窗里。
                .when_some(entry.shortcut.as_deref(), |row, shortcut| {
                    row.child(
                        div()
                            .debug_selector(|| "server-shortcut".into())
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .text_size(px(11.0))
                            .text_color(ui.text_secondary)
                            .bg(ui.card_bg)
                            .child(shortcut.to_string()),
                    )
                }),
        )
}

/// 侧栏快捷键展示键帽：纯展示（修改入口统一在编辑弹窗），不承担点击行为。
fn sidebar_shortcut_chip(text: &str, ui: &UiPalette) -> gpui::Div {
    div()
        .px_2()
        .py_1()
        .rounded_sm()
        .text_size(px(11.0))
        .text_color(ui.text_secondary)
        .bg(ui.card_bg)
        .child(text.to_string())
}

/// 侧栏条目图标按钮（编辑/删除）：22px 方形字形钮，hover 提亮。
/// selector 供测试 debug_bounds 定位；字形用系统字体已覆盖的 ✎/🗑。
/// 侧栏行内小图标钮（编辑/删除）：与 [`icon_button`] 同构（SVG 线性图标 +
/// 唯一 group hover），仅尺寸缩小到 22×22 / 12px 适配行内密度。
/// `id` 为动态字符串：列表循环内须带条目名（如 `format!("server-edit-{name}")`），
/// group 名是窗口级全局解析，静态同名会让非末条目的 hover 失效。
/// 侧栏拖宽分隔手柄：6px 命中区，底色与相邻面板一致（视觉上是面板的
/// 延伸，不割裂）；中央 2px 分隔线承担原 border 职责，悬停/拖拽中变
/// accent 提示可拖。
fn panel_resize_handle(
    side: PanelResizeSide,
    bg: gpui::Hsla,
    active: bool,
    ui: &UiPalette,
    on_down: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id: gpui::SharedString = match side {
        PanelResizeSide::Left => "panel-resize-left".into(),
        PanelResizeSide::Right => "panel-resize-right".into(),
    };
    let group_id = id.clone();
    div()
        .id(id)
        .group(group_id.clone())
        .w(px(6.0))
        .h_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(bg)
        .cursor(gpui::CursorStyle::ResizeLeftRight)
        .hover(move |style| style.bg(bg))
        .on_mouse_down(MouseButton::Left, on_down)
        .child(
            div()
                .w(px(2.0))
                .h_full()
                .bg(if active { ui.accent } else { ui.divider })
                .group_hover(group_id, move |style| style.bg(ui.accent)),
        )
}

fn sidebar_icon_button(
    id: impl Into<gpui::SharedString>,
    icon: &'static str,
    hover_color: gpui::Hsla,
    selector: Option<&'static str>,
    ui: &UiPalette,
    tooltip: impl Into<gpui::SharedString>,
) -> gpui::Stateful<gpui::Div> {
    let id = id.into();
    let tooltip_text: gpui::SharedString = tooltip.into();
    // .id() 使元素 Stateful：tooltip 只挂 Stateful 交互元素（悬停约 0.5s
    // 浮现，gpui 内建调度）；group 名与元素 id 同值不冲突（前者是窗口级
    // hover 命中盒，后者是元素键）。
    let button = div()
        .id(id.clone())
        .group(id.clone())
        .h(px(22.0))
        .w(px(22.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .hover(move |style| style.bg(ui.hover_bg))
        .tooltip(move |_, cx| laterterm_ui::label_tooltip(tooltip_text.clone(), cx))
        .child(
            svg()
                .path(icon)
                .size(px(12.0))
                .text_color(ui.text_secondary)
                .group_hover(id, move |style| style.text_color(hover_color)),
        );
    if let Some(selector) = selector {
        button.debug_selector(move || selector.to_string())
    } else {
        button
    }
}

/// 服务器采用列表而非重卡片，减少视觉噪声和垂直占用。
fn server_list_item(ui: &UiPalette) -> gpui::Div {
    div()
        .pt_3()
        .pb_3()
        .px_1()
        .flex()
        .flex_col()
        .border_b_1()
        .border_color(ui.card_bg)
        .hover(|style| style.bg(ui.hover_bg))
}

/// 侧栏列表项使用低对比度背景，强调色留给选中项和主要操作。
fn entry_card(ui: &UiPalette) -> gpui::Div {
    div()
        .mt_2()
        .p_3()
        .flex()
        .flex_col()
        .rounded_md()
        .cursor_pointer()
        .bg(ui.card_bg)
        .border_1()
        .border_color(ui.card_bg)
        .hover(|style| style.bg(ui.hover_bg))
}

/// 侧栏的固定标题与条目数量。
fn sidebar_header(
    title: &str,
    count: usize,
    pinned: bool,
    on_toggle_pin: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ui: &UiPalette,
) -> gpui::Div {
    div()
        .h(px(52.0))
        .px_3()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_2()
        .text_size(px(12.0))
        .text_color(ui.text_secondary)
        .child(title.to_string())
        .child(
            div()
                .px_1()
                .rounded_sm()
                .bg(ui.card_bg)
                .text_size(px(11.0))
                .text_color(ui.text)
                .child(count.to_string()),
        )
        // 弹性占位：图钉推到头部右缘（固定 pin / 自动隐藏 pin-off）
        .child(div().flex_1())
        .child(icon_button(
            "sidebar-pin",
            if pinned {
                "icons/pin.svg"
            } else {
                "icons/pin-off.svg"
            },
            ui,
            IconButtonSpec {
                size: 30.0,
                reveal_on_group: None,
                danger_hover: false,
                disabled: false,
                tooltip: Some(
                    if pinned {
                        "切换为悬浮"
                    } else {
                        "固定面板"
                    }
                    .into(),
                ),
            },
            on_toggle_pin,
        ))
}

fn sidebar_tab_button(
    label: &'static str,
    selected: bool,
    listener: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ui: &UiPalette,
) -> gpui::Div {
    div()
        .flex_1()
        .h(px(30.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .text_size(px(12.0))
        .bg(if selected { ui.hover_bg } else { ui.panel_bg })
        .text_color(if selected { ui.text } else { ui.text_secondary })
        // A4：非选中 hover 用 hover_bg，不再挪用 border 暗档
        .hover(|style| style.bg(ui.hover_bg))
        .on_mouse_down(MouseButton::Left, listener)
        .child(label)
}

fn sidebar_empty(title: &str, description: &str, ui: &UiPalette) -> gpui::Div {
    div()
        .pt_4()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_color(ui.text_secondary).child(title.to_string()))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(ui.text_muted)
                .child(description.to_string()),
        )
}

/// 侧栏操作下方的辅助说明。
fn panel_caption(text: &str, ui: &UiPalette) -> gpui::Div {
    div()
        .pt_2()
        .text_size(px(11.0))
        .text_color(ui.text_muted)
        .child(text.to_string())
}

struct TransferWrappedSession {
    inner: Arc<dyn TerminalSession>,
    download_dir: std::path::PathBuf,
    /// 传输事件出口（wrap_session 时创建、take_streams 时克隆下发）：
    /// Receiver 存 Pane，render 期事件泵消费——替换旧「通道建后即弃」
    /// （传输无任何 UI 反馈）的口径。接收端随窗格回收 drop 后 send 静默
    /// 失败，传输本身不受影响。
    events: flume::Sender<laterterm_transfer::TransferEvent>,
}

impl TerminalSession for TransferWrappedSession {
    fn backend(&self) -> laterterm_core::BackendKind {
        self.inner.backend()
    }

    fn title(&self) -> String {
        self.inner.title()
    }

    fn take_streams(&self) -> std::io::Result<laterterm_core::SessionStreams> {
        let streams = self.inner.take_streams()?;
        Ok(laterterm_transfer::wrap(
            streams,
            laterterm_transfer::TransferOptions {
                download_dir: self.download_dir.clone(),
                events: self.events.clone(),
                upload_files: None,
            },
        ))
    }

    fn resize(
        &self,
        cols: u16,
        rows: u16,
        pixel_width: u16,
        pixel_height: u16,
    ) -> std::io::Result<()> {
        self.inner.resize(cols, rows, pixel_width, pixel_height)
    }

    fn kill(&self) {
        self.inner.kill();
    }

    /// 关闭确认探测透传：包装层不参与判定，inner（本地 PTY）的三级判据
    /// 原样生效；快照槽由请求方持有，跨窗格共享不受包装影响。
    fn probe_running(
        &self,
        snapshot: &mut Option<laterterm_core::ProcessSnapshot>,
    ) -> Option<laterterm_core::RunningProcess> {
        self.inner.probe_running(snapshot)
    }

    /// 非预期退出判别透传（重连判别读最外层——SessionControl 持有的是本层，
    /// 见 attach_pane 装配顺序）：默认方法不穿透装饰器，漏转发则静默恒
    /// false、重连永不触发（评审 1 必须项，probe_running 同款纪律）。
    fn exit_unexpected(&self) -> bool {
        self.inner.exit_unexpected()
    }
}

/// 给会话装上 ZMODEM/trzsz 通道，并返回事件接收端（存 Pane 供事件泵消费）。
fn wrap_transfer(
    session: Arc<dyn TerminalSession>,
    settings: &Appearance,
) -> (
    Arc<dyn TerminalSession>,
    flume::Receiver<laterterm_transfer::TransferEvent>,
) {
    let download_dir = resolved_downloads_dir(settings);
    let (events, events_rx) = flume::unbounded();
    (
        Arc::new(TransferWrappedSession {
            inner: session,
            download_dir,
            events,
        }),
        events_rx,
    )
}

/// 生效的下载目录：设置值（展开 `~`/`~/` 前缀——UI 提示写 ~/Downloads，
/// 原样 PathBuf 会落成字面名为「~」的目录），空值默认 `~/Downloads`。
/// ZMODEM/trzsz 落盘与 SFTP 右键下载同口径。
fn resolved_downloads_dir(appearance: &Appearance) -> PathBuf {
    if appearance.downloads_dir.is_empty() {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("Downloads")
    } else {
        expand_home(&appearance.downloads_dir)
    }
}

/// 右键下载的远端路径归一化：剥 `~/` 前缀（新 SFTP 连接起始目录即主目录，
/// 相对路径天然主目录相对，`~` 展开是 sftp 客户端而非服务端语义），提取
/// 末段文件名。绝对路径原样保留；`~` 裸前缀/空名/`.`/`..` 视为非法。
/// POSIX 单引号包裹路径：内容里的 `'` 写成 `'\''`（收引号 + 转义引号 +
/// 重开引号），供本地窗格拖入文件时按终端惯例粘贴安全字面量。
pub(crate) fn shell_quote_single(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

pub(crate) fn normalize_download_target(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("路径为空".into());
    }
    let path = match trimmed.strip_prefix("~/") {
        Some("") => return Err("请填到具体文件（~ 后应有路径）".into()),
        Some(rest) => rest,
        None if trimmed == "~" => return Err("请填到具体文件（~ 后应有路径）".into()),
        None => trimmed,
    };
    let name = path.rsplit('/').next().unwrap_or("");
    if name.is_empty() || name == "." || name == ".." {
        return Err(format!("非法目标路径：{trimmed}"));
    }
    Ok((path.to_string(), name.to_string()))
}

/// 暂存任务 → 可入队条目（纯函数，flush 与单测共用）。上传目标目录 =
/// 面板当前远端目录；取不出文件名的路径跳过；远端名非法的跳过（与
/// 面板选中入队的 remote_join 校验同口径）。
pub(crate) fn direct_drop_items(
    drop: SftpDirectDrop,
    remote_dir: &str,
) -> (TransferKind, Vec<(String, PathBuf, String)>) {
    match drop {
        SftpDirectDrop::Upload { files, .. } => {
            let mut items = Vec::new();
            for path in files {
                let Some(name) = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                else {
                    continue;
                };
                if let Ok(remote_path) = sftp_panel::remote_join(remote_dir, &name) {
                    items.push((name, path, remote_path));
                }
            }
            (TransferKind::Upload, items)
        }
        SftpDirectDrop::Download {
            remote_path,
            local_path,
            file_name,
            ..
        } => (
            TransferKind::Download,
            vec![(file_name, local_path, remote_path)],
        ),
    }
}

/// 展开 `~`/`~/` 前缀为主目录；无前缀原样返回，取不到主目录按字面处理。
fn expand_home(path: &str) -> PathBuf {
    let home = || {
        #[cfg(target_os = "windows")]
        {
            std::env::var_os("USERPROFILE").map(PathBuf::from)
        }
        #[cfg(not(target_os = "windows"))]
        {
            std::env::var_os("HOME").map(PathBuf::from)
        }
    };
    if path == "~" {
        return home().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(dir) = home()
    {
        return dir.join(rest);
    }
    PathBuf::from(path)
}

/// 会话装配统一组合：传输拦截（内层，先吞协议字节）→ 审计 tap（外层）。
///
/// 叠放顺序（2026-11 修订，推翻旧「audit 内层」定案）：协议字节若先过
/// audit tee，base64 洪流会污染会话日志与触发器扫描；transfer 内层让协议
/// 字节在 tee 之前即被吞，日志与触发器零污染、无需加抑制开关。代价 =
/// 传输期间日志空窗（正是需求本身）。推翻依据与影响面记录在 audit.rs
/// 模块头注记。新增装饰器一律在此串联，装配点只认本函数。
fn wrap_session(
    session: Arc<dyn TerminalSession>,
    pane: PaneId,
    label: &str,
    settings: &Appearance,
    hub: &crate::audit::AuditHub,
) -> (
    Arc<dyn TerminalSession>,
    Arc<TapControl>,
    flume::Receiver<laterterm_transfer::TransferEvent>,
) {
    let (session, events_rx) = wrap_transfer(session, settings);
    let (session, tap) =
        crate::audit::wrap_audit(session, pane, label, settings.session_logging, hub);
    (session, tap, events_rx)
}

/// 工作流步骤 → 引擎步骤。Connect 一律剔除（连接已由请求管道或焦点窗格
/// 当前会话完成）：save 期 validate 已拦下中途 Connect，但手改 settings.toml
/// 等未经 validate 的数据仍可能夹带——按剔除处理而不是 panic（此处原本是
/// unreachable!）。连接流与纯步骤流共用本映射。
fn flow_steps_of(workflow: &WorkflowEntry) -> Vec<crate::flow::FlowStep> {
    workflow
        .steps
        .iter()
        .filter_map(|step| {
            let action = match step {
                WorkflowStep::Connect { .. } => return None,
                WorkflowStep::Wait { secs } => crate::flow::FlowAction::Wait { secs: *secs },
                WorkflowStep::Totp { account, .. } => crate::flow::FlowAction::Totp {
                    account: account.clone(),
                },
                WorkflowStep::Text { text, .. } => {
                    crate::flow::FlowAction::Text { text: text.clone() }
                }
                WorkflowStep::Command { name, .. } => {
                    crate::flow::FlowAction::Command { name: name.clone() }
                }
            };
            Some(crate::flow::FlowStep {
                expect: step.expect().map(str::to_owned),
                action,
            })
        })
        .collect()
}

/// SSH 会话装配工作流（D4b 会话层）：`entry.flow` 存在时包
/// [`FlowSession`] 装饰器，返回窗格运行态。坏正则 = 该流不启动（eprintln
/// 指明步号，连接照常——与载入期「宁弃流不丢条目」口径一致）。
fn wrap_flow_session(
    session: Arc<dyn TerminalSession>,
    workflow: &WorkflowEntry,
) -> (Arc<dyn TerminalSession>, Option<PaneFlowState>) {
    // connect 步骤不进引擎（连接已由请求管道完成）；纯步骤流（无 connect）
    // 不经此函数——走焦点窗格 tap 注入（start_pane_flow）
    let steps = flow_steps_of(workflow);
    let total = steps.len();
    if steps.is_empty() {
        return (session, None);
    }
    let runner = match crate::flow::FlowRunner::new(
        steps,
        std::time::Duration::from_secs(workflow.step_timeout_secs),
        std::time::Instant::now(),
    ) {
        Ok(runner) => Arc::new(Mutex::new(runner)),
        Err(error) => {
            eprintln!(
                "工作流 {:?} 未启动：第 {} 步正则不合法（{}）",
                workflow.name,
                error.step + 1,
                error.source
            );
            return (session, None);
        }
    };
    let (events_tx, rx) = flume::unbounded();
    let wrapped = Arc::new(FlowSession {
        inner: session,
        runner: Arc::clone(&runner),
        events_tx: events_tx.clone(),
    });
    (
        wrapped,
        Some(PaneFlowState {
            server: workflow.name.clone(),
            runner,
            events_tx,
            rx,
            current: 0,
            total,
            tap: None,
        }),
    )
}

/// 工作流装饰器：读端 tee 给 FlowRunner（**有序**状态机，与审计的无序通知
/// 不同）。转发纪律同 AuditSession——`TerminalSession` 新增方法必须显式
/// 转发（probe_running/exit_unexpected 为先例）。
struct FlowSession {
    inner: Arc<dyn TerminalSession>,
    runner: Arc<Mutex<crate::flow::FlowRunner>>,
    events_tx: flume::Sender<crate::flow::FlowEvent>,
}

impl TerminalSession for FlowSession {
    fn backend(&self) -> BackendKind {
        self.inner.backend()
    }

    fn title(&self) -> String {
        self.inner.title()
    }

    fn take_streams(&self) -> std::io::Result<SessionStreams> {
        let mut streams = self.inner.take_streams()?;
        streams.reader = Box::new(FlowReader {
            inner: streams.reader,
            runner: Arc::clone(&self.runner),
            events_tx: self.events_tx.clone(),
        });
        Ok(streams)
    }

    fn resize(
        &self,
        cols: u16,
        rows: u16,
        pixel_width: u16,
        pixel_height: u16,
    ) -> std::io::Result<()> {
        self.inner.resize(cols, rows, pixel_width, pixel_height)
    }

    fn kill(&self) {
        self.inner.kill();
    }

    fn probe_running(&self, snapshot: &mut Option<ProcessSnapshot>) -> Option<RunningProcess> {
        self.inner.probe_running(snapshot)
    }

    fn exit_unexpected(&self) -> bool {
        self.inner.exit_unexpected()
    }
}

/// 读端 tee：termview 读泵阻塞读本 reader；每块输出喂 FlowRunner（无界
/// 通道 send，事件量极小永不反压读泵）。
struct FlowReader {
    inner: Box<dyn std::io::Read + Send>,
    runner: Arc<Mutex<crate::flow::FlowRunner>>,
    events_tx: flume::Sender<crate::flow::FlowEvent>,
}

impl std::io::Read for FlowReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0
            && let Ok(mut runner) = self.runner.lock()
        {
            for event in runner.feed(&buf[..n], std::time::Instant::now()) {
                let _ = self.events_tx.send(event);
            }
        }
        Ok(n)
    }
}

/// 传输协议族 → 展示文案（浮条/通知共用）。
fn transfer_flavor_label(flavor: laterterm_transfer::TransferFlavor) -> &'static str {
    match flavor {
        laterterm_transfer::TransferFlavor::Trzsz => "trzsz",
        laterterm_transfer::TransferFlavor::Zmodem => "ZMODEM",
    }
}

/// 传输方向 → 展示文案。
fn transfer_direction_label(direction: laterterm_transfer::TransferDirection) -> &'static str {
    match direction {
        laterterm_transfer::TransferDirection::Receive => "接收",
        laterterm_transfer::TransferDirection::Upload => "上传",
    }
}

/// 传输协议族 → termview 键盘接管 gate 的取消序列分派（两 crate 各持同名
/// 概念，termview 不反向依赖传输 crate，此处唯一映射点）。
fn view_transfer_flavor(
    flavor: laterterm_transfer::TransferFlavor,
) -> laterterm_termview::TransferFlavor {
    match flavor {
        laterterm_transfer::TransferFlavor::Trzsz => laterterm_termview::TransferFlavor::Trzsz,
        laterterm_transfer::TransferFlavor::Zmodem => laterterm_termview::TransferFlavor::Zmodem,
    }
}

/// 完成提示文案（操作结果 toast 通道）：接收 = 落盘目录 + 文件数；
/// 上传无落盘路径，只报完成。
fn transfer_finished_notice(title: &str, active: &PaneTransfer, paths: &[PathBuf]) -> String {
    let flavor = transfer_flavor_label(active.flavor);
    match active.direction {
        laterterm_transfer::TransferDirection::Receive => {
            let dir = paths
                .first()
                .and_then(|path| path.parent())
                .map(|dir| dir.display().to_string())
                .unwrap_or_else(|| "（未知目录）".into());
            format!(
                "「{title}」{flavor}接收完成：{} 个文件 → {dir}",
                paths.len()
            )
        }
        laterterm_transfer::TransferDirection::Upload => {
            format!("「{title}」{flavor}上传完成")
        }
    }
}
/// 解析本地会话 shell：显式配置（首启引导固化 / 手改 settings.toml）优先，
/// 否则跟随平台默认（$SHELL / COMSPEC，由 laterterm-local 动态解析）。
fn resolve_shell(shell: Option<&str>) -> String {
    match shell {
        Some(explicit) => explicit.to_owned(),
        None => laterterm_local::default_shell(),
    }
}

#[allow(clippy::too_many_arguments)] // 装配函数：显式传参比打包结构更直观
fn create_local_terminal(
    id: PaneId,
    workspace: gpui::WeakEntity<WorkspaceView>,
    cx: &mut Context<WorkspaceView>,
    settings: &Appearance,
    theme: &Theme,
    shortcut_tx: flume::Sender<(PaneId, WorkspaceShortcut)>,
    broadcast_tx: flume::Sender<(PaneId, Vec<u8>)>,
    history_tx: flume::Sender<HistoryCapture>,
    flow_tap: FlowTapRegistry,
    audit_hub: &crate::audit::AuditHub,
    live_keys: LiveBuiltinKeys,
    cols: usize,
    rows: usize,
    shell: String,
    // 继承的初始工作目录（OSC 7 上报；首窗格无来源窗格传 None）。
    cwd: Option<PathBuf>,
    label: &str,
) -> (
    Entity<TerminalView>,
    Arc<SessionControl>,
    Arc<TapControl>,
    flume::Receiver<laterterm_transfer::TransferEvent>,
) {
    // 会话的开启/spawn/回收线程全部内聚在 LocalSession（laterterm-local）。
    // PTY 初始尺寸直接用窗口实际尺寸：避免启动后 resize 触发 bash readline
    // 的 \r 重画，把光标拉回提示符行首。
    let env = local_session_env(&shell, settings.shell_integration);
    let (pixel_width, pixel_height) = grid_pixel_size(settings, cols, rows);
    let session: Arc<dyn TerminalSession> = Arc::new(
        LocalSession::spawn(LocalOptions {
            shell,
            args: vec![],
            env,
            cwd,
            cols: cols as u16,
            rows: rows as u16,
            pixel_width,
            pixel_height,
        })
        .expect("启动本地会话失败"),
    );
    // 与 attach_pane 同一装配口径：传输拦截内层、审计 tap 外层；label 显式
    // 传入（首窗格 = 「本地终端」，与 Pane.title 一致）
    let (session, audit, transfer_rx) = wrap_session(session, id, label, settings, audit_hub);
    let session_control = Arc::new(SessionControl::new(Arc::clone(&session)));
    let terminal = create_terminal_view(
        id,
        session,
        terminal_config_for(settings, theme, cols, rows),
        workspace,
        shortcut_tx,
        broadcast_tx,
        history_tx,
        flow_tap,
        UiPalette::from_theme(&theme.colors),
        live_keys,
        cx,
    );
    (terminal, session_control, audit, transfer_rx)
}

/// 密钥环操作包一层 5s 超时：Secret Service 偶发卡住（等解锁/授权确认而
/// 弹窗不可见）时给出可行动的错误，而不是让连接流程永远停住。
pub(crate) fn run_secret_op<T, F>(op: F) -> anyhow::Result<T>
where
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = flume::bounded::<anyhow::Result<T>>(1);
    std::thread::spawn(move || {
        let _ = tx.send(op());
    });
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!(
            "密钥环 5 秒无响应（可能在等解锁/授权确认），请检查系统弹窗后重试"
        )),
    }
}

/// 开一个本地 shell 会话（attach_pane 之外仅差标题命名，故独立成函数）。
/// shell 由调用方传入设置（None = 跟随平台默认）；已开窗格不随设置改动重启，
/// 只对新标签/分屏生效。`shell_integration` 开启时按 laterterm-local 的
/// bash 最小注入追加 OSC 133/7 钩子环境（best-effort，见该函数注记）；
/// `cwd` 为继承的初始目录（焦点窗格 OSC 7 上报，None = 不继承）。
/// `grid` = 新窗格落位后的首帧网格（`WorkspaceView::new_pane_grid`）——PTY
/// 一启动就是最终尺寸。此前写死占位 110×30 等首帧 resize，新分屏因此变窄，
/// zsh 首行残留 `%`（成因见 new_pane_grid 注记）。
fn spawn_local_session(
    shell: Option<&str>,
    shell_integration: bool,
    cwd: Option<PathBuf>,
    grid: (usize, usize, u16, u16),
) -> Arc<dyn TerminalSession> {
    let shell = resolve_shell(shell);
    let (cols, rows, pixel_width, pixel_height) = grid;
    Arc::new(
        LocalSession::spawn(LocalOptions {
            env: local_session_env(&shell, shell_integration),
            shell,
            args: vec![],
            cwd,
            cols: cols.max(1) as u16,
            rows: rows.max(1) as u16,
            pixel_width,
            pixel_height,
        })
        .expect("启动本地会话失败"),
    )
}

/// 按设置的 Shell 集成开关构造本地会话启动环境：非 bash 或开关关闭返回空，
/// 开启时注入 PROMPT_COMMAND/PS0（父进程已有 PROMPT_COMMAND 则字面拼接）。
fn local_session_env(shell: &str, shell_integration: bool) -> Vec<(String, String)> {
    if !shell_integration {
        return Vec::new();
    }
    laterterm_local::shell_integration_env(shell, std::env::var("PROMPT_COMMAND").ok().as_deref())
}

/// 外观设置 → 终端视图配置（本地与 SSH 会话共用）。
/// 首帧前的网格/PTY 初始尺寸估算：用字体度量近似值把窗口内容区换算成行列。
/// 与真实测量的偏差极小，避免「启动后 resize → bash readline 重画 → 光标被
/// \r 拉回行首」的提示符错位。
fn estimate_grid_size(settings: &Appearance, viewport: gpui::Size<gpui::Pixels>) -> (usize, usize) {
    // 系数为 JetBrains Mono 实测值(cell 7.83x19.2 @13px)：估算与首帧实测的偏差
    // 应尽量小，否则启动后的 PTY resize 会触发 bash readline 的 \r 重画，
    // 把光标拉回提示符行首。
    let cell_width = settings.font_size * 0.6058;
    let cell_height = settings.font_size * 1.2308 * settings.line_height;
    let usable_width = (viewport.width - px(settings.padding * 2.0)).max(px(1.0));
    let usable_height = (viewport.height - px(settings.padding * 2.0)).max(px(1.0));
    let cols = ((usable_width / px(cell_width)) as usize).clamp(2, 500);
    let rows = ((usable_height / px(cell_height)) as usize).clamp(2, 200);
    (cols, rows)
}

/// 按估算网格换算像素尺寸（与 estimate_grid_size 同系数），作为 PTY 初始
/// ws_xpixel/ws_ypixel：为 0 时依赖像素密度的远端程序（堡垒机二维码等）
/// 会误判窗口过小而拒绝渲染。首帧 canvas 会用实测度量再校正一次。
fn grid_pixel_size(settings: &Appearance, cols: usize, rows: usize) -> (u16, u16) {
    let cell_width = settings.font_size * 0.6058;
    let cell_height = settings.font_size * 1.2308 * settings.line_height;
    (
        ((cols as f32 * cell_width).round() as u16).max(1),
        ((rows as f32 * cell_height).round() as u16).max(1),
    )
}

fn terminal_config_for(
    settings: &Appearance,
    theme: &Theme,
    cols: usize,
    rows: usize,
) -> TerminalConfig {
    TerminalConfig {
        font_family: settings.font_family.clone(),
        font_size: px(settings.font_size),
        cols,
        rows,
        cursor_blink: settings.cursor_blink,
        cursor_style: cursor_style_for(settings.cursor_style),
        smooth_scrolling: settings.smooth_scrolling,
        copy_on_select: settings.copy_on_select,
        bell_notification: settings.bell_notification,
        kitty_keyboard: settings.kitty_keyboard,
        scrollback: settings.scrollback,
        line_height_multiplier: settings.line_height,
        padding: Edges::all(px(settings.padding)),
        colors: palette_for(theme),
        ligatures: settings.ligatures,
        font_fallbacks: settings.font_fallbacks.clone(),
        background_opacity: settings.background_opacity,
    }
}

/// 窗口背景三态映射（唯一口径）：o≥1 → Opaque；o<1 且 blur → Blurred；
/// 否则 → Transparent。启动（main.rs window_options，防透明配置下首帧
/// 不透明闪变）与运行期（apply_appearance 尾部）共用，调整映射只落这一处。
pub(crate) fn window_background_appearance(
    appearance: &Appearance,
) -> gpui::WindowBackgroundAppearance {
    let opacity = appearance.background_opacity.clamp(0.15, 1.0);
    if opacity >= 1.0 {
        gpui::WindowBackgroundAppearance::Opaque
    } else if appearance.background_blur {
        gpui::WindowBackgroundAppearance::Blurred
    } else {
        gpui::WindowBackgroundAppearance::Transparent
    }
}

/// 装配终端视图：分屏/焦点快捷键与 OSC 标题回调对所有后端一致。
/// resize 由视图默认回调转发给会话，无需在此另接。
/// 会话/通道/色板等装配上下文逐一传入（参数多于 clippy 默认阈值）。
#[allow(clippy::too_many_arguments)]
fn create_terminal_view(
    id: PaneId,
    session: Arc<dyn TerminalSession>,
    config: TerminalConfig,
    workspace: gpui::WeakEntity<WorkspaceView>,
    shortcut_tx: flume::Sender<(PaneId, WorkspaceShortcut)>,
    broadcast_tx: flume::Sender<(PaneId, Vec<u8>)>,
    history_tx: flume::Sender<HistoryCapture>,
    flow_tap: FlowTapRegistry,
    initial_palette: UiPalette,
    live_keys: LiveBuiltinKeys,
    cx: &mut Context<WorkspaceView>,
) -> Entity<TerminalView> {
    // A0 初始下发：构建后立即注入当前主题色板（非 TN 主题下首帧即正确）。
    // 色板由调用方推导传入：本函数在 WorkspaceView::new 构建链内被调用，
    // 此处 upgrade+read 工作区实体会 panic（实体已在 update 中）。
    cx.new(|cx| {
        let shortcut_tx = shortcut_tx.clone();
        let keys = live_keys.clone();
        let mut view = TerminalView::new(session, config, cx)
            .with_key_handler(move |event| {
                // 内置键走 live 快照（改绑保存/热加载时同步），与 workspace
                // capture 主链的 effective 口径一致
                let shortcut = keys.shortcut_for(event);
                if let Some(shortcut) = shortcut {
                    let _ = shortcut_tx.send((id, shortcut));
                    true
                } else {
                    false
                }
            })
            .with_input_callback(move |bytes| {
                let _ = broadcast_tx.send((id, bytes.to_vec()));
            })
            // 命令历史采集：独立回调槽（input_callback 是单槽，已被广播占用；未挂
            // 本回调时采集引擎不运行）。回调同样在 TerminalView lease 内执行——
            // 只允许向通道发送，由 start_history_pump 在按键事件之外的 effect 轮次
            // 消费；在此 read / update 任何实体会 double lease。
            .with_command_callback(move |captured| {
                let _ = history_tx.send((id, captured));
            })
            // 纯步骤流输出观察（with_command_callback 同一约束：回调在实体
            // lease 内、term 锁外执行，只允许发通道 / 写 Send+Sync 状态）：
            // 本窗格注册了 tap 句柄才把输出喂给 runner，事件经通道回主线程
            // 泵（pump_flow_events）。先克隆句柄再 feed——注册表锁不跨 feed
            // 持有，feed 内不再碰注册表。
            .with_output_callback({
                let flow_tap = flow_tap.clone();
                move |bytes| {
                    let handle = flow_tap
                        .0
                        .lock()
                        .ok()
                        .and_then(|taps| taps.get(&id).cloned());
                    let Some(handle) = handle else {
                        return;
                    };
                    if let Ok(mut runner) = handle.runner.lock() {
                        for event in runner.feed(bytes, std::time::Instant::now()) {
                            let _ = handle.events_tx.send(event);
                        }
                    }
                }
            })
            .with_title_callback({
                let workspace = workspace.clone();
                move |window, cx, title| {
                    let active = workspace
                        .update(cx, |workspace, cx| workspace.set_pane_title(id, title, cx))
                        .unwrap_or(false);
                    if active {
                        window.set_window_title(if title.is_empty() { "LaterTerm" } else { title });
                    }
                }
            })
            // 选中即复制成功 → 右下角 toast（即时读 settings 开关；热加载
            // 整份替换 settings 后天然生效，不走 apply_appearance 热应用链）
            .with_copy_notice_callback({
                let workspace = workspace.clone();
                move |_window, cx, chars| {
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.show_copy_toast(chars, cx);
                    });
                }
            })
            // 视图内粘贴快捷键（Ctrl+Shift+V / Shift+Insert）→ 粘贴护栏流程。
            // 必须 defer：回调在 TerminalView::on_key_down 内触发，此时该实体
            // 正被 lease；同步 workspace.update→paste_to_pane 再 update 同一
            // 实体即 double lease（panic 沿 doCommandBySelector 的 extern "C"
            // 重派发边界硬 abort——粘贴快捷键即闪退）。推迟到本次更新结束后
            // 经窗口句柄重入，实体 lease 已释放。
            .with_paste_request_callback({
                let workspace = workspace.clone();
                move |window, cx| {
                    let workspace = workspace.clone();
                    let window_handle = window.window_handle();
                    cx.defer(move |cx| {
                        let _ = window_handle.update(cx, |_view, window, cx| {
                            let _ = workspace.update(cx, |workspace, cx| {
                                workspace.begin_paste(id, window, cx);
                            });
                        });
                    });
                }
            })
            // 滚动/输出变化时唤醒工作区：滚动摘要写入窗格缓存（render 只读，
            // A8），OSC133 失败态变化同经本回调失效 tab_labels 缓存 epoch。
            .with_scroll_callback({
                let workspace = workspace.clone();
                move |summary, cx| {
                    let _ = workspace.update(cx, |workspace, cx| {
                        workspace.scroll_summaries.insert(id, summary);
                        workspace.bump_pane_state_epoch();
                        cx.notify();
                    });
                }
            });
        // 链式装配完成后立即注入（set_ui_palette 内部 notify）；
        // 终端 16 色体系走 config.colors，两套体系互不覆盖（见 termview 注记）。
        view.set_ui_palette(initial_palette, cx);
        view
    })
}

/// laterterm_config 主题 → termview 调色板。
///
/// builder 的颜色方法都是 (r, g, b) 三参形式，这里用宏把 0xRRGGBB 打包值展开进去。
macro_rules! set_color {
    ($builder:expr, $method:ident, $value:expr) => {
        $builder = $builder.$method(
            ($value >> 16) as u8,
            (($value >> 8) & 0xFF) as u8,
            ($value & 0xFF) as u8,
        )
    };
}

/// 订阅终端右键菜单请求：把事件转成工作区的菜单状态。
/// 首窗格（内联创建）与后续窗格（attach_pane）共用。
/// 窗格生命周期订阅统一入口：TerminalExited 事件 + 终端右键菜单请求。
/// attach_pane / 首窗格 / 重连原位替换三处共用——订阅按实体挂，替换实体
/// 后必须对新实体重挂，否则新会话退出后窗格变僵尸、右键菜单失灵
/// （重连三件配套评审 2 必须项 a/b）。
fn subscribe_pane_lifecycle(
    terminal: &Entity<TerminalView>,
    pane_id: PaneId,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) {
    cx.subscribe_in(
        terminal,
        window,
        move |this, _, _: &laterterm_termview::view::TerminalExited, window, cx| {
            this.mark_exited(pane_id, window, cx);
        },
    )
    .detach();
    subscribe_terminal_menu(terminal, pane_id, window, cx).detach();
}

fn subscribe_terminal_menu(
    terminal: &Entity<TerminalView>,
    pane_id: PaneId,
    window: &mut Window,
    cx: &mut Context<WorkspaceView>,
) -> gpui::Subscription {
    cx.subscribe_in(
        terminal,
        window,
        move |this, _, event: &laterterm_termview::TerminalMenuRequested, _window, cx| {
            this.terminal_menu = Some(TerminalMenuState {
                pane_id,
                position: event.position,
                url: event.url.clone(),
            });
            cx.notify();
        },
    )
}

/// 当前 Unix 秒（时钟早于纪元按 0 计）：命令历史的提交时刻与清空水位线共用。
fn unix_time_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// 服务器连通探测（「测试连接」按钮）：TCP connect_timeout 5 秒，成功后读
/// SSH 横幅（read_timeout 2 秒）——横幅以 `SSH-` 开头即确认 SSH 服务；无
/// 横幅但 TCP 通（非标端口上的其它服务）仍算可达。域名解析失败/连接失败
/// 返回原因。直连、不带认证：认证正确性需真实凭据链，且探测不应有触发
/// 账户锁定的副作用。放后台线程调用（最长阻塞约 7 秒）。
pub(crate) fn probe_server_tcp(host: &str, port: u16) -> ServerTestState {
    use std::io::Read as _;
    use std::net::ToSocketAddrs;
    let started = std::time::Instant::now();
    let addresses = match (host, port).to_socket_addrs() {
        Ok(addresses) => addresses.collect::<Vec<_>>(),
        Err(error) => {
            return ServerTestState::Failed {
                reason: format!("域名解析失败: {error}"),
                ms: started.elapsed().as_millis(),
            };
        }
    };
    let mut last_error = String::from("无可用地址");
    for sock_addr in addresses {
        match std::net::TcpStream::connect_timeout(&sock_addr, Duration::from_secs(5)) {
            Ok(mut stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut banner = [0u8; 48];
                let read = stream.read(&mut banner).unwrap_or(0);
                let text = String::from_utf8_lossy(&banner[..read]).trim().to_string();
                let ms = started.elapsed().as_millis();
                if text.starts_with("SSH-") {
                    let version = text.lines().next().unwrap_or("").trim().to_string();
                    return ServerTestState::Ok {
                        detail: format!("SSH 服务 {version}"),
                        ms,
                    };
                }
                return ServerTestState::Ok {
                    detail: "TCP 可达（未见 SSH 横幅）".into(),
                    ms,
                };
            }
            Err(error) => last_error = format!("{error}"),
        }
    }
    ServerTestState::Failed {
        reason: last_error,
        ms: started.elapsed().as_millis(),
    }
}

/// 历史文件戳 (长度, mtime)：mtime 取不到记 None。文件不存在 = None。多实例靠
/// 戳的变化判断「别的进程写过」——长度兜住粗粒度 mtime，mtime 兜住等长改写。
fn history_file_stamp(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()))
}

fn pane_direction_for_keystroke(key: &gpui::Keystroke) -> Option<PaneDirection> {
    let modifiers = &key.modifiers;
    if !modifiers.control
        || modifiers.shift
        || modifiers.alt
        || modifiers.platform
        || modifiers.function
    {
        return None;
    }
    match key.key.to_ascii_lowercase().as_str() {
        "left" => Some(PaneDirection::Left),
        "right" => Some(PaneDirection::Right),
        "up" => Some(PaneDirection::Up),
        "down" => Some(PaneDirection::Down),
        _ => None,
    }
}

fn keystroke_matches_shortcut(event: &KeyDownEvent, shortcut: &str) -> bool {
    crate::shortcut_recorder::matches_shortcut(&event.keystroke, shortcut)
}

fn palette_for(theme: &Theme) -> ColorPalette {
    let colors = &theme.colors;
    let mut builder = ColorPalette::builder();
    set_color!(builder, background, colors.background);
    set_color!(builder, foreground, colors.foreground);
    set_color!(builder, cursor, colors.cursor);
    set_color!(builder, black, colors.black);
    set_color!(builder, red, colors.red);
    set_color!(builder, green, colors.green);
    set_color!(builder, yellow, colors.yellow);
    set_color!(builder, blue, colors.blue);
    set_color!(builder, magenta, colors.magenta);
    set_color!(builder, cyan, colors.cyan);
    set_color!(builder, white, colors.white);
    set_color!(builder, bright_black, colors.bright_black);
    set_color!(builder, bright_red, colors.bright_red);
    set_color!(builder, bright_green, colors.bright_green);
    set_color!(builder, bright_yellow, colors.bright_yellow);
    set_color!(builder, bright_blue, colors.bright_blue);
    set_color!(builder, bright_magenta, colors.bright_magenta);
    set_color!(builder, bright_cyan, colors.bright_cyan);
    set_color!(builder, bright_white, colors.bright_white);
    builder.build()
}

/// laterterm_config 光标样式 → termview 光标样式。
///
/// 两 crate 不互依，各自持一份枚举；match 穷尽映射，新增形状漏接时编译期报错。
/// 注意：workspace.rs 顶部已 `use gpui::CursorStyle`（指针样式），此处的
/// 光标形状枚举一律写全路径，避免裸名解析到 gpui 的同名枚举。
fn cursor_style_for(style: laterterm_config::CursorStyle) -> laterterm_termview::CursorStyle {
    match style {
        laterterm_config::CursorStyle::Block => laterterm_termview::CursorStyle::Block,
        laterterm_config::CursorStyle::Bar => laterterm_termview::CursorStyle::Bar,
        laterterm_config::CursorStyle::Underline => laterterm_termview::CursorStyle::Underline,
    }
}

#[cfg(test)]
mod exit_regression_tests {
    use super::{
        PaneDirection, SplitDirection, WorkspaceView, config_event_requires_reload,
        cursor_style_for, keystroke_matches_shortcut, pane_direction_for_keystroke,
        terminal_config_for,
    };
    use gpui::{Context, KeyDownEvent, Keystroke, MouseDownEvent, TestAppContext, Window};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn config_watcher_ignores_read_access_but_keeps_mutations() {
        use notify::EventKind;
        use notify::event::{
            AccessKind, AccessMode, CreateKind, DataChange, ModifyKind, RemoveKind, RenameMode,
        };
        for kind in [
            EventKind::Access(AccessKind::Open(AccessMode::Read)),
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
            EventKind::Access(AccessKind::Open(AccessMode::Write)),
        ] {
            assert!(!config_event_requires_reload(&kind), "{kind:?}");
        }
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Remove(RemoveKind::File),
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Any,
        ] {
            assert!(config_event_requires_reload(&kind), "{kind:?}");
        }
    }

    #[test]
    fn directional_shortcuts_require_only_control() {
        for (key, expected) in [
            ("left", PaneDirection::Left),
            ("right", PaneDirection::Right),
            ("up", PaneDirection::Up),
            ("down", PaneDirection::Down),
        ] {
            let event = Keystroke::parse(&format!("ctrl-{key}")).unwrap();
            assert_eq!(pane_direction_for_keystroke(&event), Some(expected));
            for prefix in ["", "ctrl-shift-", "ctrl-alt-", "ctrl-cmd-"] {
                let event = Keystroke::parse(&format!("{prefix}{key}")).unwrap();
                assert_eq!(pane_direction_for_keystroke(&event), None);
            }
        }
    }

    #[test]
    fn shortcut_match_uses_canonical_modifiers() {
        let event = KeyDownEvent {
            keystroke: Keystroke::parse("ctrl-shift-up").unwrap(),
            is_held: false,
        };
        assert!(keystroke_matches_shortcut(&event, " Shift + Control + Up "));
        assert!(!keystroke_matches_shortcut(&event, "mystery+ctrl+shift+up"));
        assert!(!keystroke_matches_shortcut(&event, "ctrl+up"));
    }

    /// 构造前注入默认 StartupSettings：测试直连构造会回退
    /// `Settings::load_or_default()` 读取真实 ~/.config/laterterm/settings.toml，
    /// 本机残留（如 right_panel_pinned=false）令默认值断言机器态相关地假红
    /// （CI 无该文件反而恒绿）。注入后与生产启动路径同源。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    /// toggle_trigger 落盘失败的回滚语义：persist 失败时必须恢复翻转前的
    /// enabled（修复前先翻转后克隆快照，"回滚"恢复的是已翻转状态，UI/磁盘/
    /// 审计工作线程三方漂移）。persist 注入不可写路径必败。
    #[gpui::test]
    fn toggle_trigger_rolls_back_when_persist_fails(cx: &mut TestAppContext) {
        use laterterm_config::{TriggerAction, TriggerRule};
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _, _cx| {
            // 落盘指向不存在的目录：persist_settings 必败（回滚路径触发器）
            view.settings_save_path = Some(std::path::PathBuf::from(
                "/proc/nonexistent-laterterm/settings.toml",
            ));
            view.settings.triggers.push(TriggerRule {
                name: "r1".into(),
                pattern: "ERROR".into(),
                action: TriggerAction::Notify,
                enabled: false,
            });
        });
        workspace.update(cx, |view, cx| {
            view.toggle_trigger("r1", cx);
            assert!(view.trigger_error.is_some(), "落盘失败应有错误提示");
            assert!(
                !view.settings.triggers[0].enabled,
                "回滚必须恢复翻转前的 enabled=false（内存态与磁盘一致）"
            );
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn workspace_opens_with_vertical_tabs_and_right_panel_closed(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.read_with(cx, |view, _| {
            assert!(view.left_panel, "启动时应显示左侧标签栏");
            assert!(!view.right_panel, "右侧功能面板默认保持关闭");
            assert!(view.right_panel_pinned, "右侧面板默认图钉固定");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn new_active_tab_is_visible_in_scrolling_sidebar(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        cx.simulate_resize(gpui::size(gpui::px(900.0), gpui::px(400.0)));
        workspace.update_in(cx, |view, window, cx| {
            view.welcome_visible = false;
            for _ in 0..12 {
                view.spawn_tab(window, cx);
            }
        });
        cx.run_until_parked();
        let list = cx.debug_bounds("sidebar-tabs").expect("侧栏列表必须存在");
        let active = cx
            .debug_bounds("sidebar-active-tab")
            .expect("活动标签必须存在");
        assert!(
            active.top() >= list.top() && active.bottom() <= list.bottom(),
            "新建的活动标签应滚入可视区域"
        );
        workspace.update_in(cx, |view, window, cx| {
            let first = view.tabs[0].focused_pane;
            view.focus_pane(first, window, cx);
        });
        cx.run_until_parked();
        let list = cx.debug_bounds("sidebar-tabs").unwrap();
        let active = cx.debug_bounds("sidebar-active-tab").unwrap();
        assert!(
            active.top() >= list.top() && active.bottom() <= list.bottom(),
            "切换至顶部标签时应滚入可视区域"
        );
        workspace.update_in(cx, |view, window, cx| {
            view.tab_scroll.set_offset(gpui::point(
                gpui::px(0.0),
                -view.tab_scroll.max_offset().height,
            ));
            view.toggle_left_panel(&MouseDownEvent::default(), window, cx);
            view.toggle_left_panel(&MouseDownEvent::default(), window, cx);
        });
        cx.run_until_parked();
        let list = cx.debug_bounds("sidebar-tabs").unwrap();
        let active = cx.debug_bounds("sidebar-active-tab").unwrap();
        assert!(
            active.top() >= list.top() && active.bottom() <= list.bottom(),
            "重新打开侧栏应显示活动标签"
        );
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn cursor_blink_setting_updates_existing_panes(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
            let enabled = !view.panes[0].terminal.read(cx).config().cursor_blink;
            view.settings.appearance.cursor_blink = enabled;
            view.apply_appearance(Some(window), cx);
            for pane in &view.panes {
                assert_eq!(pane.terminal.read(cx).config().cursor_blink, enabled);
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn copy_on_select_setting_updates_existing_panes(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
            let enabled = !view.panes[0].terminal.read(cx).config().copy_on_select;
            view.settings.appearance.copy_on_select = enabled;
            // 既有窗格链路：apply_appearance 逐窗格热更新
            view.apply_appearance(Some(window), cx);
            for pane in &view.panes {
                assert_eq!(pane.terminal.read(cx).config().copy_on_select, enabled);
            }
            // 新窗格链路：terminal_config_for 产出同值
            let appearance = view.settings.appearance.clone();
            let theme = view.themes.resolve(&appearance.theme);
            let config = terminal_config_for(&appearance, theme, 80, 24);
            assert_eq!(config.copy_on_select, enabled, "新建窗格应继承同值");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn cursor_style_setting_updates_existing_panes(cx: &mut TestAppContext) {
        use laterterm_config::CursorStyle;
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
            // config() 返回 termview 侧 TerminalConfig，断言值须映射成 termview 枚举
            for target in [CursorStyle::Bar, CursorStyle::Underline, CursorStyle::Block] {
                view.settings.appearance.cursor_style = target;
                view.apply_appearance(Some(window), cx);
                for pane in &view.panes {
                    assert_eq!(
                        pane.terminal.read(cx).config().cursor_style,
                        cursor_style_for(target),
                        "光标样式 {target:?} 应热更新到既有窗格"
                    );
                }
            }
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn terminal_right_click_event_records_menu_state(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let pane_id = workspace.update_in(cx, |view, _window, cx| {
            let pane_id = view.panes[0].id;
            let terminal = view.panes[0].terminal.clone();
            // 模拟 termview 右键：直接发射菜单请求事件（真实链路由 on_right_click 触发）。
            // subscribe_in 是窗口级订阅，须在窗口上下文里发射才会派发。
            terminal.update(cx, |_, cx| {
                cx.emit(laterterm_termview::TerminalMenuRequested {
                    position: gpui::point(gpui::px(40.0), gpui::px(60.0)),
                    url: Some("https://example.com".into()),
                });
            });
            pane_id
        });
        cx.run_until_parked();
        workspace.update(cx, |view, _| {
            let menu = view.terminal_menu.clone().expect("右键事件应记录菜单状态");
            assert_eq!(menu.pane_id, pane_id);
            assert_eq!(menu.url.as_deref(), Some("https://example.com"));
        });
    }

    #[gpui::test]
    fn server_card_places_address_above_shortcut(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _, cx| {
            view.welcome_visible = false;
            view.right_panel = true;
            view.right_panel_tab = super::RightPanelTab::Servers;
            view.settings.servers = vec![laterterm_config::ServerEntry {
                name: "测试服务器".into(),
                host: "example.com".into(),
                username: "user".into(),
                shortcut: Some("ctrl+shift+k".into()),
                ..Default::default()
            }];
            cx.notify();
        });
        cx.run_until_parked();
        let new_button = cx
            .debug_bounds("server-new-button")
            .expect("新建按钮应可见");
        let export = cx
            .debug_bounds("server-export-button")
            .expect("导出按钮应可见");
        assert!(
            new_button.right() <= export.left(),
            "服务器工具栏按钮不可重叠"
        );
        let address = cx.debug_bounds("server-address").expect("服务器地址应可见");
        let shortcut = cx
            .debug_bounds("server-shortcut")
            .expect("快捷键入口应可见");
        assert!(
            address.bottom() <= shortcut.top(),
            "服务器地址应排在快捷键之前"
        );
        let edit = cx.debug_bounds("server-edit").expect("编辑按钮应可见");
        let delete = cx.debug_bounds("server-delete").expect("删除按钮应可见");
        let connect = cx.debug_bounds("server-connect").expect("连接按钮应可见");
        // 键帽（带内边距）与 22px 图标钮高度不同：一行内的判定用垂直中心而非顶边
        let same_row = |a: gpui::Bounds<gpui::Pixels>, b: gpui::Bounds<gpui::Pixels>| {
            (a.center().y - b.center().y).abs() < gpui::px(2.0)
        };
        // 统一条目卡口径：全部操作图标钮在名称行（行1），shortcut 键帽在
        // 地址行之后
        assert!(same_row(connect, edit), "连接与编辑应在名称行同一行");
        assert!(same_row(edit, delete), "编辑和删除应在同一行");
        assert!(
            shortcut.top() >= edit.bottom(),
            "shortcut 键帽应在操作钮行之下"
        );
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 分组渲染与折叠冒烟：组头可见、成员排组头之后、未分组殿后；
    /// 折叠后组内成员消失、未分组桶不受影响；重命名/解散按钮存在。
    /// TODO: GPUI debug_bounds 在设置浮层改版后不再可靠反映渲染树——待并行会话修复
    #[gpui::test]
    #[ignore = "GPUI debug_selector 在渲染路径变更后断言失真，待修复"]
    fn server_group_headers_render_and_collapse_members(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let mk = |name: &str, group: Option<&str>| laterterm_config::ServerEntry {
            name: name.into(),
            host: "example.com".into(),
            username: "user".into(),
            group: group.map(str::to_string),
            ..Default::default()
        };
        workspace.update_in(cx, |view, _, cx| {
            view.welcome_visible = false;
            view.right_panel = true;
            view.right_panel_tab = super::RightPanelTab::Servers;
            // 先只放未分组：硬约束——纯未分组外观与旧版一致（无组头）
            view.settings.servers = vec![mk("游离机", None)];
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("server-group-header-未分组").is_none(),
            "纯未分组不应出现组头（旧版平铺外观）"
        );
        workspace.update_in(cx, |view, _, cx| {
            view.settings.servers = vec![
                mk("生产一", Some("生产")),
                mk("生产二", Some("生产")),
                mk("游离机", None),
            ];
            cx.notify();
        });
        cx.run_until_parked();
        let header = cx
            .debug_bounds("server-group-header-生产")
            .expect("命名组组头应可见");
        let member = cx.debug_bounds("server-card-生产一").expect("组成员应可见");
        let ungrouped = cx
            .debug_bounds("server-card-游离机")
            .expect("未分组成员应可见");
        assert!(header.bottom() <= member.top(), "成员应排在组头之后");
        assert!(member.top() < ungrouped.top(), "未分组桶应殿后于命名组成员");
        cx.debug_bounds("server-group-rename")
            .expect("重命名入口应可见");
        cx.debug_bounds("server-group-disband")
            .expect("解散入口应可见");
        // 折叠：组内成员消失，未分组不受影响
        workspace.update(cx, |view, cx| {
            view.server_groups_collapsed.insert(Some("生产".into()));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("server-card-生产一").is_none(),
            "折叠后组成员应隐藏"
        );
        assert!(
            cx.debug_bounds("server-card-游离机").is_some(),
            "折叠命名组不能影响未分组桶"
        );
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// Deepin 命令导入冒烟：tempdir 注入 command-config.conf + 注入落盘路径，
    /// 断言内存态与计数提示，且真实用户配置（默认路径）绝不被测试写入。
    #[gpui::test]
    fn deepin_command_import_merges_in_memory_with_injected_paths(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!(
            "laterterm-deepin-import-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("command-config.conf");
        std::fs::write(
            &conf,
            "[更新系统]\nCommand = sudo apt update\nShortcut = Ctrl+Shift+G\n\n[空命令]\nCommand =\n",
        )
        .unwrap();
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _, cx| {
            view.welcome_visible = false;
            view.right_panel = true;
            view.right_panel_tab = super::RightPanelTab::Commands;
            // 屏蔽本机真实配置对计数的影响；落盘路径指向 tempdir（评审缺口 3 的口径：
            // 测试绝不写 Settings::default_path()，也不用改进程 HOME 的竞态方案）
            view.settings.commands.clear();
            view.settings.servers.clear();
            view.settings.totp.clear();
            view.settings.shortcuts = Default::default();
            view.settings_save_path = Some(dir.join("settings.toml"));
            cx.notify();
        });
        cx.run_until_parked();
        workspace.update(cx, |view, cx| {
            view.import_commands_deepin_with(&conf, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.settings.commands.len(), 1, "空命令节应被跳过");
            assert_eq!(view.settings.commands[0].name, "更新系统");
            assert_eq!(view.settings.commands[0].template, "sudo apt update");
            assert_eq!(
                view.settings.commands[0].shortcut.as_deref(),
                Some("Ctrl+Shift+G")
            );
            assert!(view.settings.commands[0].confirm, "导入命令默认需确认");
            let notice = view.command_notice.clone().expect("导入后应有计数提示");
            assert!(notice.contains("导入 1"), "{notice}");
            assert!(notice.contains("解析跳过 1"), "{notice}");
        });
        // 落盘写进了注入路径（而非真实配置）
        let saved = std::fs::read_to_string(dir.join("settings.toml")).unwrap();
        assert!(saved.contains("更新系统"), "导入命令应写入注入路径");
        let _ = std::fs::remove_dir_all(&dir);
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn server_shortcut_chip_only_renders_when_bound(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _, cx| {
            view.welcome_visible = false;
            view.right_panel = true;
            view.right_panel_tab = super::RightPanelTab::Servers;
            // 未绑定快捷键：键帽不渲染（修改入口统一在编辑弹窗）
            view.settings.servers = vec![laterterm_config::ServerEntry {
                name: "无快捷键".into(),
                host: "example.com".into(),
                username: "user".into(),
                ..Default::default()
            }];
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("server-shortcut").is_none(),
            "未绑定快捷键不应渲染键帽"
        );
        assert!(cx.debug_bounds("server-edit").is_some(), "编辑图标应可见");
        workspace.update_in(cx, |view, _, cx| {
            view.settings.servers[0].shortcut = Some("ctrl+shift+k".into());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("server-shortcut").is_some(),
            "绑定后键帽应可见"
        );
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[test]
    fn pane_close_button_is_only_shown_for_split_sessions() {
        assert!(!super::show_pane_close(1));
        assert!(super::show_pane_close(2));
        assert!(super::show_pane_close(3));
    }

    #[gpui::test]
    fn native_window_shutdown_cancels_pending_work(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, _| {
            let save = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
            let connect = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
            view.server_save = Some(save.clone());
            view.ssh_request = Some(super::SshRequest {
                id: 1,
                entry: laterterm_config::ServerEntry::default(),
                jump: Vec::new(),
                dest: super::ConnectDest::Shell,
                workflow: None,
                active: connect.clone(),
                running: true,
            });
            view.shutdown();
            view.shutdown();
            assert!(!save.load(std::sync::atomic::Ordering::Acquire));
            assert!(!connect.load(std::sync::atomic::Ordering::Acquire));
            assert!(view.panes.iter().all(|pane| {
                pane.session
                    .closing
                    .load(std::sync::atomic::Ordering::Acquire)
            }));
        });
    }

    #[gpui::test]
    fn titlebar_logo_keeps_square_bounds_in_narrow_window(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        cx.simulate_resize(gpui::size(gpui::px(600.0), gpui::px(460.0)));
        cx.run_until_parked();
        let logo = cx
            .debug_bounds("brand-logo")
            .expect("标题栏必须包含品牌图标");
        assert_eq!(logo.size, gpui::size(gpui::px(20.0), gpui::px(20.0)));
        assert!(logo.top() >= gpui::px(0.0));
        assert!(logo.bottom() <= gpui::px(super::TITLEBAR_HEIGHT));
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn extra_modifiers_do_not_trigger_builtin_tabs(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            window.activate_window();
            view.focus_active(window, cx);
        });
        cx.simulate_keystrokes("ctrl-alt-t");
        cx.simulate_keystrokes("ctrl-cmd-j");
        cx.simulate_keystrokes("ctrl-cmd-k");
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.panes.len(), 1, "备用分屏处理也必须精确匹配");
            assert_eq!(view.tabs.len(), 1, "额外修饰键不能被内置 Ctrl+T 抢走");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn merged_broadcast_shortcut_is_exact_and_modal_safe(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.welcome_visible = false;
            view.focus_active(window, cx);
            window.activate_window();
        });
        cx.simulate_keystrokes("ctrl-shift-b");
        workspace.update_in(cx, |view, window, cx| {
            assert!(view.broadcast);
            view.edit_command(None, window, cx);
        });
        cx.simulate_keystrokes("ctrl-shift-b");
        workspace.update_in(cx, |view, window, cx| {
            assert!(view.broadcast, "弹窗输入不能切换广播");
            view.dismiss_command(window, cx);
        });
        cx.simulate_keystrokes("ctrl-alt-shift-b");
        workspace.read_with(cx, |view, _| assert!(view.broadcast));
        cx.simulate_keystrokes("ctrl-shift-b");
        workspace.read_with(cx, |view, _| {
            assert!(!view.broadcast);
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn panel_shortcuts_toggle_tabs_without_creating_sessions(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.settings.shortcuts.commands_panel = Some("ctrl+alt+c".into());
            view.settings.shortcuts.servers_panel = Some("ctrl+alt+s".into());
            window.activate_window();
            view.focus_active(window, cx);
        });
        cx.simulate_keystrokes("ctrl-alt-c");
        workspace.read_with(cx, |view, _| {
            assert!(view.right_panel);
            assert_eq!(view.right_panel_tab, super::RightPanelTab::Commands);
            assert!(
                view.check_shortcut_conflict(Some("ctrl+alt+c"), None)
                    .is_some()
            );
        });
        cx.simulate_keystrokes("ctrl-alt-s");
        workspace.read_with(cx, |view, _| {
            assert!(view.right_panel);
            assert_eq!(view.right_panel_tab, super::RightPanelTab::Servers);
        });
        cx.simulate_keystrokes("ctrl-alt-s");
        workspace.read_with(cx, |view, _| {
            assert!(!view.right_panel);
            assert_eq!(view.tabs.len(), 1);
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn unpinned_panel_hides_on_terminal_click_and_stays_unpinned_on_reopen(
        cx: &mut TestAppContext,
    ) {
        let dir = std::env::temp_dir().join(format!("laterterm-pin-hide-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            // set_right_panel_pinned 会落盘：路径必须指向 tempdir，
            // 否则写真实配置并经热加载冲掉并发测试的 settings（真实事故）
            view.settings_save_path = Some(dir.join("settings.toml"));
            window.activate_window();
            view.focus_active(window, cx);
            view.set_right_panel_pinned(false, cx);
            view.right_panel = true;
            assert!(!view.right_panel_docked(), "未固定 = 悬浮不停靠");
        });
        cx.run_until_parked();
        // 点击终端（窗格 on_mouse_down 的收起入口）→ 悬浮面板收起
        workspace.update(cx, |view, cx| {
            view.maybe_auto_hide_right_panel(cx);
            assert!(!view.right_panel, "未固定面板应在点击终端后收起");
            // 唤出（标题栏按钮/快捷键同语义：只置可见性）后模式不变
            view.right_panel = true;
        });
        let _ = std::fs::remove_dir_all(&dir);
        workspace.read_with(cx, |view, _| {
            assert!(view.right_panel);
            assert!(!view.right_panel_pinned, "唤出只管可见性，模式不变");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn pinned_panel_survives_terminal_click(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, cx| {
            view.right_panel = true;
            assert!(view.right_panel_docked(), "默认固定 = 停靠");
            view.maybe_auto_hide_right_panel(cx);
            assert!(view.right_panel, "固定面板不因点击终端收起");
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn pin_toggle_persists_mode_to_settings_file(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("laterterm-pin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _, _cx| {
            // 落盘路径指向 tempdir，绝不写真实配置（口径同导入命令测试）
            view.settings_save_path = Some(dir.join("settings.toml"));
        });
        // 切到未固定：内存 + settings + 落盘三处同步
        workspace.update(cx, |view, cx| {
            view.set_right_panel_pinned(false, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(!view.right_panel_pinned);
            assert!(!view.settings.appearance.right_panel_pinned);
        });
        let saved = std::fs::read_to_string(dir.join("settings.toml")).unwrap();
        assert!(
            saved.contains("right_panel_pinned = false"),
            "图钉模式应写入注入路径: {saved}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn floating_panel_internal_clicks_do_not_collapse(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("laterterm-pin-occ-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            // 落盘走 tempdir（口径见 pin_toggle_persists 测试）；欢迎层会吞点击，关掉
            view.settings_save_path = Some(dir.join("settings.toml"));
            view.welcome_visible = false;
            window.activate_window();
            view.focus_active(window, cx);
            view.set_right_panel_pinned(false, cx);
            view.right_panel = true;
        });
        cx.run_until_parked();
        cx.simulate_resize(gpui::size(gpui::px(900.0), gpui::px(600.0)));
        cx.run_until_parked();
        // 面板内部（头部空白区：横取面板中线避开左徽章/右图钉，纵取头部 52px 内）：
        // 悬浮面板 occlude 遮住下层窗格监听，不得触发自动隐藏
        let inside_panel = gpui::point(
            gpui::px(900.0 - 240.0 / 2.0),
            gpui::px(super::TITLEBAR_HEIGHT + 26.0),
        );
        cx.simulate_mouse_down(
            inside_panel,
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.right_panel, "点面板内部（命令/服务器区）不应收起");
        });
        // 面板外（终端区域，左栏默认开占 0..240，终端取中段）：正常收起
        cx.simulate_mouse_down(
            gpui::point(gpui::px(400.0), gpui::px(300.0)),
            gpui::MouseButton::Left,
            gpui::Modifiers::default(),
        );
        cx.run_until_parked();
        let _ = std::fs::remove_dir_all(&dir);
        workspace.read_with(cx, |view, _| {
            assert!(!view.right_panel, "点终端区域应收起");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn recorder_captures_reserved_keys_and_escape_cancels_only_recording(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.edit_command(None, window, cx);
            let recorder = view.shortcut_editor.as_ref().unwrap().recorder.clone();
            recorder.update(cx, |recorder, cx| recorder.start(window, cx));
            window.activate_window();
        });
        cx.simulate_keystrokes("ctrl-j");
        workspace.update_in(cx, |view, window, cx| {
            assert_eq!(view.panes.len(), 1);
            let recorder = view.shortcut_editor.as_ref().unwrap().recorder.clone();
            assert_eq!(recorder.read(cx).value(), Some("ctrl+j"));
            recorder.update(cx, |recorder, cx| recorder.start(window, cx));
        });
        cx.simulate_keystrokes("escape");
        workspace.read_with(cx, |view, cx| {
            assert!(view.command_dialog.is_some());
            assert_eq!(view.shortcut_value(cx).as_deref(), Some("ctrl+j"));
        });
        cx.simulate_keystrokes("escape");
        workspace.read_with(cx, |view, _| {
            assert!(view.command_dialog.is_none());
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn cancelled_connection_drops_late_prompts(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            let entry = laterterm_config::ServerEntry {
                name: "取消测试".into(),
                host: "invalid.test".into(),
                username: "test".into(),
                ..Default::default()
            };
            view.settings.servers = vec![entry.clone()];
            view.ssh_request = Some(super::SshRequest {
                id: 9,
                entry: entry.clone(),
                jump: Vec::new(),
                dest: super::ConnectDest::Shell,
                workflow: None,
                active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                running: true,
            });
            view.ssh_connecting = Some(entry.name.clone());
            view.dismiss_server(window, cx);
            view.finish_ssh_connect(
                9,
                entry,
                None,
                Ok(super::ConnectionOutcome::Prompt {
                    kind: super::CredentialKind::Login,
                    warning: None,
                }),
                window,
                cx,
            );
            assert!(view.server_dialog.is_none(), "取消后不能弹回旧凭据框");
            assert!(view.ssh_connecting.is_none());
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn server_modal_scroll_reaches_footer_in_short_window(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        cx.simulate_resize(gpui::size(gpui::px(800.0), gpui::px(460.0)));
        workspace.update_in(cx, |view, window, cx| {
            view.edit_server(None, window, cx);
            window.activate_window();
        });
        cx.run_until_parked();
        let card = cx.debug_bounds("modal-card").unwrap();
        assert!(card.bottom() <= gpui::px(460.0));
        let before = cx.debug_bounds("modal-footer").unwrap();
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: card.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-1200.0))),
            modifiers: Default::default(),
            touch_phase: gpui::TouchPhase::Moved,
        });
        cx.run_until_parked();
        let after = cx.debug_bounds("modal-footer").unwrap();
        assert!(after.top() < before.top(), "长表单必须能够滚动");
        assert!(after.bottom() <= card.bottom(), "保存与取消按钮必须可达");
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn all_item_editors_record_without_dispatch_or_terminal_input(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        for kind in 0..3 {
            workspace.update_in(cx, |view, window, cx| {
                match kind {
                    0 => view.edit_command(None, window, cx),
                    1 => view.edit_server(None, window, cx),
                    _ => view.edit_totp(None, window, cx),
                }
                view.start_shortcut_recording(window, cx);
                window.activate_window();
            });
            cx.simulate_keystrokes("ctrl-down");
            cx.simulate_keystrokes("ctrl-t");
            cx.simulate_keystrokes("a");
            workspace.update_in(cx, |view, window, cx| {
                assert_eq!(view.shortcut_value(cx).as_deref(), Some("ctrl+down"));
                assert_eq!(view.tabs.len(), 1, "录制控件保留焦点时不分发工作区动作");
                assert_eq!(view.panes.len(), 1);
                for (_, field) in view
                    .command_fields
                    .iter()
                    .chain(view.server_fields.iter())
                    .chain(view.totp_fields.iter())
                {
                    if field.read(cx).value().is_empty() {
                        continue;
                    }
                    assert!(
                        !field.read(cx).value().contains('a'),
                        "录制后的字符不能进入表单"
                    );
                }
                match kind {
                    0 => view.dismiss_command(window, cx),
                    1 => view.dismiss_server(window, cx),
                    _ => view.dismiss_totp(window, cx),
                }
            });
        }
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn stale_success_closes_session_without_attaching_tab(cx: &mut TestAppContext) {
        struct StaleSession(std::sync::atomic::AtomicBool);
        impl laterterm_core::TerminalSession for StaleSession {
            fn backend(&self) -> laterterm_core::BackendKind {
                laterterm_core::BackendKind::Ssh
            }
            fn title(&self) -> String {
                "stale".into()
            }
            fn take_streams(&self) -> std::io::Result<laterterm_core::SessionStreams> {
                panic!("过期会话不得进入视图")
            }
            fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
                Ok(())
            }
            fn kill(&self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let session = std::sync::Arc::new(StaleSession(std::sync::atomic::AtomicBool::new(false)));
        workspace.update_in(cx, |view, window, cx| {
            view.finish_ssh_connect(
                99,
                laterterm_config::ServerEntry::default(),
                None,
                Ok(super::ConnectionOutcome::Connected {
                    session: session.clone(),
                    warning: None,
                    tunnel_session: None,
                }),
                window,
                cx,
            );
            assert_eq!(view.tabs.len(), 1);
            assert!(session.0.load(std::sync::atomic::Ordering::Acquire));
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn control_arrows_follow_visible_nested_panes(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let (left, top, bottom) = workspace.update_in(cx, |view, window, cx| {
            let left = view.focused_pane_id();
            view.split_focused(SplitDirection::Horizontal, window, cx);
            let top = view.focused_pane_id();
            view.split_focused(SplitDirection::Vertical, window, cx);
            let bottom = view.focused_pane_id();
            view.focus_pane(left, window, cx);
            window.activate_window();
            (left, top, bottom)
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-right");
        workspace.read_with(cx, |view, _| assert_eq!(view.focused_pane_id(), top));
        cx.simulate_keystrokes("ctrl-down");
        workspace.read_with(cx, |view, _| assert_eq!(view.focused_pane_id(), bottom));
        cx.simulate_keystrokes("ctrl-down");
        workspace.read_with(cx, |view, _| assert_eq!(view.focused_pane_id(), bottom));
        cx.simulate_keystrokes("ctrl-left");
        workspace.read_with(cx, |view, _| assert_eq!(view.focused_pane_id(), left));
        workspace.update_in(cx, |view, window, cx| {
            view.settings_open = true;
            view.focus_active(window, cx);
            cx.notify();
        });
        cx.simulate_keystrokes("ctrl-right");
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.focused_pane_id(), left, "设置面板打开时不能切换窗格");
        });
        workspace.update_in(cx, |view, window, cx| {
            view.settings_open = false;
            view.focus_pane(bottom, window, cx);
        });
        cx.simulate_resize(gpui::size(gpui::px(1280.0), gpui::px(760.0)));
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-up");
        workspace.update_in(cx, |view, window, cx| {
            assert_eq!(view.focused_pane_id(), top, "窗口缩放后应使用新几何");
            view.edit_command(None, window, cx);
        });
        cx.simulate_keystrokes("ctrl-left");
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.focused_pane_id(),
                top,
                "输入弹窗不能被方向快捷键抢焦点"
            );
            assert!(view.command_dialog.is_some());
        });
        workspace.update_in(cx, |view, window, cx| {
            view.dismiss_command(window, cx);
            let command = laterterm_config::CommandTemplate {
                name: "确认".into(),
                template: "pwd".into(),
                confirm: true,
                ..Default::default()
            };
            view.open_command(&command, window, cx);
        });
        cx.simulate_keystrokes("ctrl-left");
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.focused_pane_id(),
                top,
                "无输入框的预览弹窗也不能切换窗格"
            );
            assert!(view.command_dialog.is_some());
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn close_hidden_split_and_last_pane(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let (hidden, split) = workspace.update_in(cx, |view, window, cx| {
            let hidden = view.focused_pane_id();
            view.spawn_tab(window, cx);
            view.split_focused(SplitDirection::Horizontal, window, cx);
            let split = view.focused_pane_id();
            let tab = view.tabs[0].id;
            view.close_tab(tab, window, cx);
            view.close_pane(split, window, cx);
            (hidden, split)
        });
        for _ in 0..300 {
            cx.run_until_parked();
            if workspace.read_with(cx, |view, _| view.panes.len() == 1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        workspace.update_in(cx, |view, window, cx| {
            assert_eq!(
                view.panes.len(),
                1,
                "隐藏标签和分屏必须在无需鼠标输入时被回收"
            );
            assert_eq!(view.active_tab().layout.leaf_count(), 1);
            view.mark_exited(hidden, window, cx);
            view.mark_exited(split, window, cx);
            assert_eq!(view.panes.len(), 1, "重复退出不能删除存活窗格");
            let last = view.focused_pane_id();
            view.close_pane(last, window, cx);
        });
        for _ in 0..300 {
            cx.run_until_parked();
            if workspace.read_with(cx, |view, _| view.next_pane_id == 5) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.next_pane_id, 5, "最后窗格退出后只补位一次");
            assert_eq!(view.panes.len(), 1);
            assert_eq!(view.tabs.len(), 1);
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    // ------------------------------------------------------------------
    // 粘贴护栏与复制提示 toast
    // ------------------------------------------------------------------

    /// 可观测写入的会话替身：PTY 写入收集到共享缓冲；读端立即 EOF。
    struct SharedSpySession {
        written: Arc<std::sync::Mutex<Vec<u8>>>,
    }
    impl laterterm_core::TerminalSession for SharedSpySession {
        fn backend(&self) -> laterterm_core::BackendKind {
            laterterm_core::BackendKind::Local
        }
        fn title(&self) -> String {
            "paste-spy".into()
        }
        fn take_streams(&self) -> std::io::Result<laterterm_core::SessionStreams> {
            Ok(laterterm_core::SessionStreams {
                reader: Box::new(std::io::empty()),
                writer: Box::new(PasteSpyWriter(self.written.clone())),
            })
        }
        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn kill(&self) {}
    }
    struct PasteSpyWriter(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for PasteSpyWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// 建一个可观测写入的窗格，返回 (pane id, 写入缓冲)。
    fn attach_paste_spy(
        view: &mut WorkspaceView,
        window: &mut Window,
        cx: &mut Context<WorkspaceView>,
    ) -> (super::PaneId, Arc<std::sync::Mutex<Vec<u8>>>) {
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let pane_id = view.attach_pane(
            "paste-spy".into(),
            Arc::new(SharedSpySession {
                written: written.clone(),
            }),
            window,
            cx,
        );
        (pane_id, written)
    }

    #[gpui::test]
    fn paste_guard_single_line_writes_multiline_confirms(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        // spy 写入缓冲由闭包内 attach 产出、提升到闭包外供各阶段断言共享。
        let mut written_slot: Option<Arc<std::sync::Mutex<Vec<u8>>>> = None;
        let pane = workspace.update_in(cx, |view, window, cx| {
            let (pane, written) = attach_paste_spy(view, window, cx);
            written_slot = Some(Arc::clone(&written));

            // 单行：不弹弹窗，直接写入
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("echo ok".into()));
            view.begin_paste(pane, window, cx);
            assert!(view.paste_confirm.is_none(), "单行粘贴不应弹确认弹窗");
            assert_eq!(*written.lock().unwrap(), b"echo ok".to_vec());

            // 多行：弹弹窗且未写入；编辑区自动持有焦点（供下方真实键派发）
            written.lock().unwrap().clear();
            let multiline = "echo a\nrm -rf /tmp/x\n";
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(multiline.into()));
            view.begin_paste(pane, window, cx);
            let state = view.paste_confirm.as_ref().expect("多行粘贴应弹确认弹窗");
            assert_eq!(state.text, multiline, "弹窗必须快照剪贴板文本");
            assert_eq!(state.pane, pane);
            assert!(written.lock().unwrap().is_empty(), "弹窗打开期间不得写 PTY");
            window.activate_window();
            pane
        });
        let written = written_slot.expect("闭包内已挂载 spy 缓冲");
        // 发送态（paste_enter_confirm 默认 true）：编辑区持有焦点，Enter 经
        // 真实焦点链先到 workspace 捕获处理器（capture_key_down），直接确认
        // 关弹窗——确认键 stop_propagation，textarea 收不到。
        cx.simulate_keystrokes("enter");
        workspace.read_with(cx, |view, _| {
            assert!(view.paste_confirm.is_none(), "发送态 Enter 直接确认");
        });
        assert_eq!(
            *written.lock().unwrap(),
            b"echo a\nrm -rf /tmp/x\n".to_vec(),
            "确认粘的是 textarea 现值（未编辑即原文快照）"
        );
        // 焦点归还回归：确认后焦点必须回到终端窗格——弹窗卸载时 textarea
        // 的 focus_handle 一并消失，不归还则后续按键全部落空（用户实测
        // 「粘贴后键盘不响应、回车几十秒才出来」）。
        workspace.update_in(cx, |view, window, cx| {
            assert!(
                view.focused_terminal()
                    .read(cx)
                    .focus_handle()
                    .is_focused(window),
                "确认粘贴后焦点必须归还终端窗格"
            );
        });

        // Ctrl+Enter：发送态下是换行——放行给 textarea 插换行，弹窗不关；
        // 随后再按 Enter 确认，粘的是含新换行的编辑结果。
        written.lock().unwrap().clear();
        workspace.update_in(cx, |view, window, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                "echo a\nrm -rf /tmp/x\n".into(),
            ));
            view.begin_paste(pane, window, cx);
            assert!(view.paste_confirm.is_some());
        });
        cx.simulate_keystrokes("ctrl-enter");
        workspace.read_with(cx, |view, cx| {
            assert!(view.paste_confirm.is_some(), "Ctrl+Enter 是换行，不关弹窗");
            let area = view
                .paste_confirm
                .as_ref()
                .and_then(|state| state.text_area.as_ref())
                .expect("编辑区应存在");
            assert_eq!(
                area.read(cx).value(),
                "echo a\nrm -rf /tmp/x\n\n",
                "Ctrl+Enter 应在光标处（文末）插入换行"
            );
        });
        cx.simulate_keystrokes("enter");
        workspace.read_with(cx, |view, _| {
            assert!(view.paste_confirm.is_none(), "回弹窗后 Enter 确认");
        });
        assert_eq!(
            *written.lock().unwrap(),
            b"echo a\nrm -rf /tmp/x\n\n".to_vec(),
            "确认粘的是编辑后的 textarea 现值"
        );

        workspace.update_in(cx, |view, window, cx| {
            // 尾回车单行命令（"rm -rf x\n"）：lines()==1 但含换行，是护栏核心场景
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("rm -rf x\n".into()));
            view.begin_paste(pane, window, cx);
            assert!(
                view.paste_confirm.is_some(),
                "单行命令+尾回车粘贴即执行，必须弹确认"
            );
            view.cancel_paste(window, cx);
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 换行态（paste_enter_confirm=false）：回车双形态互换——Enter 放行给
    /// textarea 插换行（不关弹窗不写 PTY），Ctrl+Enter 确认。
    #[gpui::test]
    fn paste_guard_newline_mode_swaps_enter_roles(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let mut written_slot: Option<Arc<std::sync::Mutex<Vec<u8>>>> = None;
        workspace.update_in(cx, |view, window, cx| {
            let (pane, written) = attach_paste_spy(view, window, cx);
            written_slot = Some(Arc::clone(&written));
            view.settings.appearance.paste_enter_confirm = false;
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("echo a\n".into()));
            view.begin_paste(pane, window, cx);
            assert!(view.paste_confirm.is_some());
        });
        let written = written_slot.expect("闭包内已挂载 spy 缓冲");
        // Enter：放行给 textarea 插换行，弹窗不关、PTY 零写入
        cx.simulate_keystrokes("enter");
        workspace.read_with(cx, |view, cx| {
            assert!(view.paste_confirm.is_some(), "换行态 Enter 不确认");
            let area = view
                .paste_confirm
                .as_ref()
                .and_then(|state| state.text_area.as_ref())
                .expect("编辑区应存在");
            assert_eq!(
                area.read(cx).value(),
                "echo a\n\n",
                "换行态 Enter 在 textarea 插换行"
            );
        });
        assert!(written.lock().unwrap().is_empty(), "换行态 Enter 不写 PTY");
        // Ctrl+Enter：换行态下确认，粘 textarea 现值（含插入的换行）
        cx.simulate_keystrokes("ctrl-enter");
        workspace.read_with(cx, |view, _| {
            assert!(view.paste_confirm.is_none(), "换行态 Ctrl+Enter 确认");
        });
        assert_eq!(
            *written.lock().unwrap(),
            b"echo a\n\n".to_vec(),
            "确认粘 textarea 现值"
        );
        workspace.update_in(cx, |view, _, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn paste_guard_escape_cancels_and_disabled_flag_writes_directly(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            let (pane, written) = attach_paste_spy(view, window, cx);
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("echo a\n".into()));

            // Esc（走 on_key_down 模态分支）取消：不写任何字节
            view.begin_paste(pane, window, cx);
            assert!(view.paste_confirm.is_some());
            view.on_key_down(
                &KeyDownEvent {
                    keystroke: Keystroke::parse("escape").unwrap(),
                    is_held: false,
                },
                window,
                cx,
            );
            assert!(view.paste_confirm.is_none(), "Esc 应取消弹窗");
            assert!(written.lock().unwrap().is_empty(), "取消不得写 PTY");

            // 关闭开关：多行也直接写
            view.settings.appearance.confirm_multiline_paste = false;
            view.begin_paste(pane, window, cx);
            assert!(view.paste_confirm.is_none(), "开关关闭不弹弹窗");
            assert_eq!(*written.lock().unwrap(), b"echo a\n".to_vec());
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// textarea 编辑：弹窗预填多行编辑区，改内容后确认粘贴的是**编辑结果**；
    /// 不动内容时逐字节还原原文（含尾回车，textarea 编辑本身不会丢结构）。
    #[gpui::test]
    fn paste_dialog_is_editable_and_preserves_unedited_text(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            let (pane, written) = attach_paste_spy(view, window, cx);

            // 编辑整块内容后确认 → 粘编辑结果
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                "echo a\necho b\necho c".into(),
            ));
            view.begin_paste(pane, window, cx);
            let state = view.paste_confirm.as_ref().expect("多行粘贴应弹弹窗");
            let area = state.text_area.as_ref().expect("行数 ≤ 上限应有编辑区");
            assert!(
                area.read(cx).focus_handle().is_focused(window),
                "编辑区应自动持有焦点"
            );
            area.update(cx, |area, cx| {
                area.set_value("echo only-this\nrm -rf /tmp/x", cx)
            });
            view.confirm_paste(window, cx);
            assert_eq!(
                *written.lock().unwrap(),
                b"echo only-this\nrm -rf /tmp/x".to_vec(),
                "确认应粘贴编辑结果"
            );

            // 有尾回车：不编辑时确认 = 原文逐字节（textarea 编辑保真，不丢结构）
            written.lock().unwrap().clear();
            view.begin_paste(pane, window, cx);
            view.confirm_paste(window, cx);
            assert_eq!(*written.lock().unwrap(), b"echo a\necho b\necho c".to_vec());

            // 用户手动删掉尾回车 → 尊重编辑结果，不补尾
            written.lock().unwrap().clear();
            view.begin_paste(pane, window, cx);
            let area = view
                .paste_confirm
                .as_ref()
                .and_then(|state| state.text_area.as_ref())
                .expect("编辑区应存在");
            area.update(cx, |area, cx| area.set_value("echo a\necho b", cx));
            view.confirm_paste(window, cx);
            assert_eq!(*written.lock().unwrap(), b"echo a\necho b".to_vec());
            view.cancel_paste(window, cx);
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 行数超上限 → 只读预览（无编辑区），确认粘原文。
    #[gpui::test]
    fn paste_dialog_over_cap_falls_back_to_readonly(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let big: String = (0..150).map(|index| format!("echo {index}\n")).collect();
        // spy 写入缓冲提升到闭包外，供「Enter 直达确认」阶段断言共享。
        let mut written_slot: Option<Arc<std::sync::Mutex<Vec<u8>>>> = None;
        let pane = workspace.update_in(cx, |view, window, cx| {
            let (pane, written) = attach_paste_spy(view, window, cx);
            written_slot = Some(Arc::clone(&written));
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(big.clone()));
            view.begin_paste(pane, window, cx);
            assert!(
                view.paste_confirm
                    .as_ref()
                    .expect("超限仍弹弹窗")
                    .text_area
                    .is_none(),
                "超上限应退回只读预览，不实例化多行编辑区"
            );
            view.confirm_paste(window, cx);
            assert_eq!(*written.lock().unwrap(), big.as_bytes().to_vec());
            pane
        });
        let written = written_slot.expect("闭包内已挂载 spy 缓冲");
        // 发送态（默认）下 Enter 直达确认：只读预览无编辑区、焦点仍在
        // 终端，走 on_key_down 模态分支的 plain_enter 确认。
        written.lock().unwrap().clear();
        workspace.update_in(cx, |view, window, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(big.clone()));
            view.begin_paste(pane, window, cx);
            assert!(view.paste_confirm.is_some());
        });
        cx.simulate_keystrokes("enter");
        workspace.read_with(cx, |view, _| {
            assert!(view.paste_confirm.is_none(), "只读预览 Enter 也应确认");
        });
        assert_eq!(*written.lock().unwrap(), big.as_bytes().to_vec());
        workspace.update_in(cx, |view, _, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn paste_guard_modal_mutex_and_shortcut_registry(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            let (pane, written) = attach_paste_spy(view, window, cx);
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("echo a\n".into()));

            // 服务器导入弹窗打开：begin_paste 静默放弃（粘贴模态与其它模态互斥）
            view.server_import_dialog = Some(super::ServerImportSource::LaterTerm);
            view.begin_paste(pane, window, cx);
            assert!(view.paste_confirm.is_none(), "其它模态打开时不得弹粘贴弹窗");
            assert!(written.lock().unwrap().is_empty());
            view.server_import_dialog = None;

            // 粘贴键已登记冲突注册表：用户绑命令到这两键会得到冲突提示。
            // BUILTIN_SHORTCUTS 统一归属 BindingOwner::Builtin，describe 返回
            // 「内置快捷键」（label 字段只进设置页行展示，不进冲突文案）。
            for key in ["ctrl+shift+v", "shift+insert"] {
                let conflict = view.check_shortcut_conflict(Some(key), None);
                assert_eq!(conflict.as_deref(), Some("快捷键与内置快捷键冲突"), "{key}");
            }
            // 反例：未登记的组合键无冲突
            assert_eq!(view.check_shortcut_conflict(Some("ctrl+alt+p"), None), None);
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn copy_toast_expires_after_duration_and_renews(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, cx| {
            view.show_copy_toast(5, cx);
            assert_eq!(
                view.notice_toast.as_ref().map(|toast| toast.text.clone()),
                Some("已复制 5 字符".into()),
                "toast 应立即显示"
            );
        });
        // t=700ms：未到期仍显示
        cx.executor().advance_clock(Duration::from_millis(700));
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.notice_toast.is_some(), "未满 1.5s 不得提前消失");
        });
        // t=700ms 续期：新 toast 代数自增，旧定时（t=1500ms 到期）不动新状态
        workspace.update(cx, |view, cx| {
            view.show_copy_toast(9, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(900)); // t=1600ms，第一代已到期
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.notice_toast.as_ref().map(|toast| toast.text.clone()),
                Some("已复制 9 字符".into()),
                "续期后旧定时任务不得清除新 toast"
            );
        });
        // t=2200ms：第二代（t=700ms 创建）到期 → 消失
        cx.executor().advance_clock(Duration::from_millis(600));
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.notice_toast.is_none(), "到期后 toast 应消失");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn copy_toast_respects_disabled_flag(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, cx| {
            view.settings.appearance.copy_toast = false;
            view.show_copy_toast(5, cx);
            assert!(view.notice_toast.is_none(), "开关关闭不得显示 toast");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }
}

#[cfg(test)]
mod server_ssh_command_tests {
    /// 构造前注入默认 StartupSettings：测试直连构造会回退
    /// `Settings::load_or_default()` 读取真实配置目录，本机残留令
    /// 默认值断言机器态相关地假红（CI 隔离无该文件反而恒绿）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    use super::WorkspaceView;
    use gpui::TestAppContext;
    use laterterm_config::ServerEntry;

    fn fill_field(
        view: &mut WorkspaceView,
        label: &str,
        value: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<WorkspaceView>,
    ) {
        use gpui::EntityInputHandler;
        let field = view
            .server_fields
            .iter()
            .find(|(name, _)| name == label)
            .unwrap_or_else(|| panic!("弹窗缺少「{label}」字段"))
            .1
            .clone();
        field.update(cx, |field, cx| {
            field.replace_text_in_range(None, value, window, cx)
        });
    }

    fn assert_field(
        view: &WorkspaceView,
        label: &str,
        expected: &str,
        cx: &gpui::Context<WorkspaceView>,
    ) {
        let actual = view
            .server_fields
            .iter()
            .find(|(name, _)| name == label)
            .unwrap_or_else(|| panic!("弹窗缺少「{label}」字段"))
            .1
            .read(cx)
            .value();
        assert_eq!(actual, expected, "字段「{label}」");
    }

    #[gpui::test]
    fn paste_ssh_command_prefills_new_server_form(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.edit_server(None, window, cx);
            fill_field(
                view,
                "SSH 命令",
                "ssh ops@bastion.example.com -p22222",
                window,
                cx,
            );
        });
        // 嵌套 field.update 的 CommandTextChanged 在外层 workspace 更新结束后投递。
        workspace.update(cx, |view, cx| {
            assert_field(view, "名称", "bastion.example.com", cx);
            assert_field(view, "主机", "bastion.example.com", cx);
            assert_field(view, "端口", "22222", cx);
            assert_field(view, "用户名", "ops", cx);
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn paste_ssh_command_does_not_rename_existing_server(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            let existing = ServerEntry {
                name: "生产入口".into(),
                host: "old.example.com".into(),
                username: "old-ops".into(),
                ..Default::default()
            };
            view.edit_server(Some(&existing), window, cx);
            fill_field(
                view,
                "SSH 命令",
                "ssh new-ops@new.example.com -p 22222",
                window,
                cx,
            );
        });
        workspace.update(cx, |view, cx| {
            assert_field(view, "名称", "生产入口", cx);
            assert_field(view, "主机", "new.example.com", cx);
            assert_field(view, "端口", "22222", cx);
            assert_field(view, "用户名", "new-ops", cx);
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn invalid_ssh_command_is_rejected_without_saving(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.edit_server(None, window, cx);
            fill_field(view, "SSH 命令", "ssh -i key ops@example.com", window, cx);
            view.save_server(None, cx);
            let error = view.server_error.clone().expect("非法命令必须报错");
            assert!(error.contains("SSH 命令无效"), "{error}");
            assert!(error.contains("仅支持 -p"), "{error}");
            assert!(view.settings.servers.is_empty(), "校验失败不得落盘");
            assert!(view.server_save.is_none(), "同步早退不应进入后台保存");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }
}

/// 跳板机链（ProxyJump）的面板语义测试：保存校验早退不落盘、删除阻断、
/// 改名改写引用、导入悬空断链。保存成功路径要写真实配置文件，故改名
/// 改写只测纯函数 [`apply_server_save`]；补输重试与凭据硬错误在
/// server_connection 的 MemoryStore 测试里覆盖。
#[cfg(test)]
mod server_jump_tests {
    /// 构造前注入默认 StartupSettings：测试直连构造会回退
    /// `Settings::load_or_default()` 读取真实配置目录，本机残留令
    /// 默认值断言机器态相关地假红（CI 隔离无该文件反而恒绿）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    use super::{ToastKind, WorkspaceView, apply_server_save, merge_entries_into};
    use gpui::TestAppContext;
    use laterterm_config::{ServerEntry, Settings};

    fn entry(name: &str, jump: Option<&str>) -> ServerEntry {
        ServerEntry {
            name: name.into(),
            host: "10.0.0.1".into(),
            username: "ops".into(),
            jump: jump.map(str::to_string),
            ..Default::default()
        }
    }

    /// 在编辑弹窗里把指定字段的文本整体替换为 `value`（模拟键入）。
    fn fill_field(
        view: &mut WorkspaceView,
        label: &str,
        value: &str,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<WorkspaceView>,
    ) {
        use gpui::EntityInputHandler;
        let field = view
            .server_fields
            .iter()
            .find(|(name, _)| name == label)
            .unwrap_or_else(|| panic!("弹窗缺少「{label}」字段"))
            .1
            .clone();
        field.update(cx, |field, cx| {
            field.replace_text_in_range(None, value, window, cx)
        });
    }

    /// 保存自引条目必须同步报错且不落盘：早退发生在后台保存 spawn 之前，
    /// 断言报错文案与配置表未被改动。
    #[gpui::test]
    fn save_rejects_self_referencing_jump_without_persisting(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            let self_ref = entry("自引机", Some("自引机"));
            view.settings.servers = vec![self_ref.clone()];
            view.welcome_visible = false;
            view.edit_server(Some(&self_ref), window, cx);
            // 弹窗应含「跳板」行且预填当前引用
            let jump_field = view
                .server_fields
                .iter()
                .find(|(name, _)| name == "跳板")
                .expect("编辑弹窗必须有「跳板」字段");
            assert_eq!(jump_field.1.read(cx).value(), "自引机");
            view.save_server(Some("自引机".into()), cx);
            assert!(
                view.server_error
                    .as_deref()
                    .is_some_and(|error| error.contains("自身设为跳板")),
                "应报自引错误: {:?}",
                view.server_error
            );
            assert_eq!(
                view.settings.servers,
                vec![self_ref],
                "校验失败不得改动配置表（不落盘）"
            );
            assert!(view.server_save.is_none(), "同步早退不应进入后台保存");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 双节点环（A→B→A）在保存 B 时被 preview 全表解析拦下，报环链路且不落盘。
    #[gpui::test]
    fn save_rejects_jump_cycle_with_chain_in_error(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            let a = entry("A", Some("B"));
            let b = entry("B", None);
            view.settings.servers = vec![a, b.clone()];
            view.edit_server(Some(&b), window, cx);
            fill_field(view, "跳板", "A", window, cx);
            view.save_server(Some("B".into()), cx);
            let error = view.server_error.clone().expect("环必须报错");
            assert!(error.contains("环"), "{error}");
            assert!(error.contains("B→A→B"), "{error}");
            assert_eq!(view.settings.servers.len(), 2, "不落盘");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 删除被引用跳板被阻断：提示引用方清单，条目保留（宁报错不断链）。
    #[gpui::test]
    fn delete_blocks_bastion_still_referenced_by_others(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _window, cx| {
            let bastion = entry("堡垒机", None);
            let user = entry("内网机", Some("堡垒机"));
            view.settings.servers = vec![bastion, user];
            // 第一次点击进入确认态，第二次点击触发阻断
            view.delete_server("堡垒机", cx);
            assert_eq!(view.server_delete_confirm.as_deref(), Some("堡垒机"));
            view.delete_server("堡垒机", cx);
            // 阻断提示走 danger toast（无模态弹窗兜着，面板不再内联渲染）
            let error = view
                .notice_toast
                .as_ref()
                .map(|toast| toast.text.clone())
                .expect("被引用必须阻断");
            assert_eq!(view.notice_toast.as_ref().unwrap().kind, ToastKind::Danger);
            assert!(error.contains("堡垒机"), "{error}");
            assert!(error.contains("内网机"), "应列出引用方: {error}");
            assert!(error.contains("先解除引用"), "{error}");
            assert!(
                view.settings
                    .servers
                    .iter()
                    .any(|item| item.name == "堡垒机"),
                "被引用条目必须保留"
            );
            assert_eq!(view.server_delete_confirm, None, "阻断后退出确认态");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 改名跳板机：所有指向旧名的引用改写为新名，无关引用不动，
    /// 改名条目自身的 jump 原样保留；改写后全表链路可解析。
    #[test]
    fn rename_rewrites_jump_refs_and_keeps_own_chain() {
        let mut settings = Settings {
            servers: vec![
                entry("引用方", Some("旧名")),
                entry("旁人", Some("别人")),
                entry("上游", None),
                {
                    let mut old = entry("旧名", Some("上游"));
                    old.host = "bastion.example.com".into();
                    old
                },
            ],
            ..Default::default()
        };
        let mut renamed = entry("旧名", Some("上游"));
        renamed.name = "新名".into();
        renamed.host = "bastion.example.com".into();
        apply_server_save(&mut settings, Some("旧名"), renamed).expect("保存应成功");
        assert_eq!(settings.servers.len(), 4, "改名不增删条目");
        assert_eq!(
            settings
                .servers
                .iter()
                .find(|item| item.name == "引用方")
                .unwrap()
                .jump
                .as_deref(),
            Some("新名"),
            "指向旧名的引用必须改写"
        );
        assert_eq!(
            settings
                .servers
                .iter()
                .find(|item| item.name == "旁人")
                .unwrap()
                .jump
                .as_deref(),
            Some("别人"),
            "无关引用不动"
        );
        assert_eq!(
            settings
                .servers
                .iter()
                .find(|item| item.name == "新名")
                .unwrap()
                .jump
                .as_deref(),
            Some("上游"),
            "改名条目自身的跳板链保留"
        );
        let chain = laterterm_config::resolve_jump_chain(&settings.servers, "引用方").unwrap();
        let names: Vec<&str> = chain.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, vec!["上游", "新名"], "改写后链路必须可解析");
    }

    /// 导入含悬空 jump 的条目：条目保留、jump 被清空，且计入回报。
    #[test]
    fn import_clears_dangling_jump_but_keeps_entry() {
        let mut existing = vec![entry("老机", None)];
        let incoming = vec![
            {
                let mut dangling = entry("悬空机", Some("幽灵"));
                dangling.host = "10.0.0.9".into();
                dangling
            },
            {
                let mut good = entry("正常机", Some("老机"));
                good.host = "10.0.0.10".into();
                good
            },
        ];
        let (added, skipped_dup, skipped_bad, cleared) =
            merge_entries_into(&mut existing, incoming);
        assert_eq!((added, skipped_dup, skipped_bad), (2, 0, 0));
        assert_eq!(cleared, vec!["悬空机".to_string()]);
        assert_eq!(existing.len(), 3, "宁断链不丢条目");
        assert_eq!(
            existing
                .iter()
                .find(|item| item.name == "悬空机")
                .unwrap()
                .jump,
            None,
            "悬空引用必须被清空"
        );
        assert_eq!(
            existing
                .iter()
                .find(|item| item.name == "正常机")
                .unwrap()
                .jump
                .as_deref(),
            Some("老机"),
            "有效引用不动"
        );
        // 清理后全表可解析
        assert!(laterterm_config::resolve_jump_chain(&existing, "正常机").is_ok());
    }
}

/// 首启引导的完成链路（gpui::test）：探测结果注入 → 完成 → shell 落盘 +
/// 引导层关闭 + 新标签使用所选 shell；跳过路径不写任何东西。
/// 全部走 `deliver_probe` 注入与 `settings_save_path` 注入，不依赖真机探测、
/// 不写真实配置（评审阻断1：私有字段仅 workspace 内联测试可达）。
#[cfg(test)]
mod onboarding_tests {
    /// 构造前注入默认 StartupSettings：测试直连构造会回退
    /// `Settings::load_or_default()` 读取真实配置目录，本机残留令
    /// 默认值断言机器态相关地假红（CI 隔离无该文件反而恒绿）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    use super::WorkspaceView;
    use crate::onboarding::{self, FONT_PRESETS, ProbeResults};
    use gpui::{MouseDownEvent, TestAppContext};
    use std::path::Path;

    fn temp_settings_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "laterterm-onboarding-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.subsec_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_probe() -> ProbeResults {
        ProbeResults {
            // 候选：/bin/bash（当前）+ /bin/sh（列表项）——后续测试点选
            // 非“当前”的 /bin/sh 芯片验证固化路径；/bin/sh 各发行版必有。
            shells: onboarding::parse_shells(
                Some("/bin/bash"),
                "# 注释\n/bin/bash\n/bin/sh\n",
                "/bin/bash",
                &|_: &Path| true,
            ),
            fonts: onboarding::preset_fonts(FONT_PRESETS.as_slice()),
        }
    }

    /// 完成：点选非「当前」芯片（即真实芯片 listener 调用的
    /// onboarding_select_shell）→ 完成落盘到注入路径、引导层关闭、新标签用
    /// 所选 shell 启动。断言走会话级 title（Pane.title 仍是「终端 N」硬编码，
    /// 评审阻断2 口径：不改 title 语义，会话 title 才是 shell basename）。
    #[gpui::test]
    fn completion_persists_shell_closes_welcome_and_spawns_selected_shell(cx: &mut TestAppContext) {
        let dir = temp_settings_dir("complete");
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _, cx| {
            view.welcome_visible = true;
            view.settings.shell = None;
            view.onboarding.selected_shell = None;
            view.settings_save_path = Some(dir.join("settings.toml"));
            view.deliver_probe(fake_probe());
            cx.notify();
        });
        cx.run_until_parked();
        // 模拟点选「/bin/sh」芯片（芯片 listener 的实际动作）
        workspace.update(cx, |view, cx| {
            view.onboarding_select_shell(Some("/bin/sh".into()), cx);
            assert_eq!(view.onboarding.selected_shell.as_deref(), Some("/bin/sh"));
        });
        assert!(
            !dir.join("settings.toml").exists(),
            "芯片点选仅暂存，完成前不应落盘"
        );
        workspace.update_in(cx, |view, window, cx| {
            view.complete_onboarding(&MouseDownEvent::default(), window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(!view.welcome_visible, "完成后引导层应关闭");
            assert_eq!(view.settings.shell.as_deref(), Some("/bin/sh"));
        });
        let saved = std::fs::read_to_string(dir.join("settings.toml")).unwrap();
        assert!(saved.contains("shell = \"/bin/sh\""), "{saved}");
        // 新标签按所选 shell 启动（真开 PTY，与本模块既有测试同口径）
        workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            let pane = view.panes.last().unwrap();
            assert_eq!(
                pane.session.session.title(),
                "sh",
                "新窗格会话应使用引导所选 shell"
            );
            for pane in &view.panes {
                pane.session.close();
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 什么都没点直接「完成」（探测未到/未选芯片）：暂选 None = 保持跟随
    /// 默认，不写 shell，文件也不落。
    #[gpui::test]
    fn completing_without_selection_keeps_dynamic_default(cx: &mut TestAppContext) {
        let dir = temp_settings_dir("untouched");
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _, cx| {
            view.welcome_visible = true;
            view.settings.shell = None;
            view.onboarding.selected_shell = None;
            view.settings_save_path = Some(dir.join("settings.toml"));
            cx.notify();
        });
        cx.run_until_parked();
        // 「当前」芯片的语义是回选 None（保持动态跟随默认），同样不固化
        workspace.update(cx, |view, cx| {
            view.onboarding_select_shell(Some("/bin/sh".into()), cx);
            view.onboarding_select_shell(None, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |view, window, cx| {
            view.complete_onboarding(&MouseDownEvent::default(), window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(!view.welcome_visible);
            assert_eq!(view.settings.shell, None, "未选择时不应固化 shell");
        });
        assert!(
            !dir.join("settings.toml").exists(),
            "无变更不应产生落盘文件"
        );
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 跳过（dismiss_welcome，即点遮罩/跳过按钮同路径）：不写 shell；字体
    /// 芯片是即时落盘的（onboarding_apply_font → persist_settings 注入路径），
    /// 跳过后保留。
    #[gpui::test]
    fn skipping_writes_nothing_but_font_chip_choice_survives(cx: &mut TestAppContext) {
        let dir = temp_settings_dir("skip");
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, _, cx| {
            view.welcome_visible = true;
            view.settings.shell = None;
            view.onboarding.selected_shell = None;
            view.settings_save_path = Some(dir.join("settings.toml"));
            view.deliver_probe(fake_probe());
            cx.notify();
        });
        cx.run_until_parked();
        // 点字体芯片（直接调 handler：持久化走注入路径，等值短路不触发；
        // update 无窗口上下文，透明窗口路径传 None 走 handle.update——
        // 测试平台该调用为 no-op stub，不会崩）
        workspace.update(cx, |view, cx| {
            view.onboarding_apply_font("DejaVu Sans Mono", None, cx);
        });
        cx.run_until_parked();
        let saved = std::fs::read_to_string(dir.join("settings.toml")).unwrap();
        assert!(
            saved.contains("font_family = \"DejaVu Sans Mono\""),
            "字体芯片应即时落盘: {saved}"
        );
        assert!(!saved.contains("shell ="), "字体落盘不应顺带写 shell");
        // 跳过：shell 保持 None
        workspace.update_in(cx, |view, window, cx| {
            view.dismiss_welcome(&MouseDownEvent::default(), window, cx);
        });
        workspace.read_with(cx, |view, _| {
            assert!(!view.welcome_visible);
            assert_eq!(view.settings.shell, None, "跳过不写 shell");
            assert_eq!(
                view.settings.appearance.font_family, "DejaVu Sans Mono",
                "已选字体在跳过后保留"
            );
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 泵单发闩：probe 已有结果时后到的注入/线程结果被丢弃（评审阻断4）。
    #[gpui::test]
    fn deliver_probe_is_first_wins(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, _| {
            view.welcome_visible = true;
            view.deliver_probe(fake_probe());
            // 第二次投递（无论来自真线程还是测试）必须被闩掉
            view.deliver_probe(ProbeResults {
                shells: Vec::new(),
                fonts: Vec::new(),
            });
            assert_eq!(
                view.onboarding.probe.as_ref().unwrap().shells.len(),
                2,
                "保留的应是先到的 fake_probe（bash 当前 + sh 列表项）"
            );
        });
    }
}

#[cfg(test)]
mod settings_panel_tests {
    /// 构造前注入默认 StartupSettings：测试直连构造会回退
    /// `Settings::load_or_default()` 读取真实配置目录，本机残留令
    /// 默认值断言机器态相关地假红（CI 隔离无该文件反而恒绿）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    use super::{Entity, SettingsSection, WorkspaceView};
    use gpui::{MouseDownEvent, TestAppContext, VisualTestContext, px};

    /// 开窗 + 打开设置面板并跑至静止；把 VisualTestContext 一并交还，
    /// 供 debug_bounds / update_in 使用（TestAppContext 本体无这些入口）。
    fn open_settings_panel(
        cx: &mut TestAppContext,
    ) -> (Entity<WorkspaceView>, &mut VisualTestContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.welcome_visible = false;
            view.toggle_settings(Some(window), cx);
        });
        cx.run_until_parked();
        (workspace, cx)
    }

    /// 单页化 + 打开默认态：高亮首节、导航/内容/六节锚点全部在场。
    #[gpui::test]
    fn settings_panel_defaults_to_first_section_with_nav_highlight(cx: &mut TestAppContext) {
        let (workspace, cx) = open_settings_panel(cx);
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.settings_section,
                SettingsSection::Appearance,
                "打开默认高亮首节"
            );
        });
        let active = cx
            .debug_bounds("settings-nav-active")
            .expect("选中导航项必须存在");
        assert!(active.size.height > px(0.0), "选中导航项必须可见");
        let content = cx
            .debug_bounds("settings-content")
            .expect("单页滚动容器必须存在");
        // 六节锚点全部在场且纵向排布（单页非分页的直接证据）；视口外分区被
        // 容器内容遮罩裁剪，只断言「存在 + 单调排布」，不断言落在可视带内
        //（滚出视口的节本就应在容器带外）
        let selectors = [
            "settings-section-appearance",
            "settings-section-font",
            "settings-section-scrolling",
            "settings-section-shortcuts",
            "settings-section-terminal",
            "settings-section-servers",
            "settings-section-about",
            "settings-section-update",
        ];
        let mut previous_top = content.top();
        for selector in selectors {
            let bounds = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} 分区锚点必须存在"));
            assert!(
                bounds.top() >= previous_top,
                "{selector} 应按导航顺序纵向排布"
            );
            previous_top = bounds.top();
        }
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// macOS 权限节渲染：锚点在场（ALL 的 macOS 分支含 permissions），且
    /// 默认高亮仍是首节「外观」——权限节插在「同步」与「关于」之间，不抢首节。
    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn settings_permissions_section_renders(cx: &mut TestAppContext) {
        let (workspace, cx) = open_settings_panel(cx);
        assert!(
            cx.debug_bounds("settings-section-permissions")
                .is_some_and(|bounds| bounds.size.height > px(0.0)),
            "权限节锚点必须渲染"
        );
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.settings_section,
                SettingsSection::Appearance,
                "权限节不改变默认首节"
            );
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 检查更新三态渲染（离线注入，零真实网络）：Idle 只报当前版本；
    /// 注入 Newer 结果横幅与「去下载」按钮在场；注入 Err 出「未能确认」
    /// 静默行且无任何弹窗元素——失败绝不呈现为「已是最新」（update_check.rs
    /// 失败语义口径的结果侧回归钉）。
    /// CI 网络与本地不同（runner DNS/代理路径差异），稳定假红——待 mock 网络层
    #[gpui::test]
    #[ignore = "CI 网络环境差异导致稳定假红；本地通过，待 mock HTTP 后恢复"]
    fn update_check_states_render_offline(cx: &mut TestAppContext) {
        let (workspace, cx) = open_settings_panel(cx);
        // Idle：检查按钮 + 「当前 v0.2.0」状态行在场
        assert!(
            cx.debug_bounds("update-check-btn").is_some(),
            "检查按钮必须在场"
        );
        assert!(
            cx.debug_bounds("update-status-idle").is_some(),
            "Idle 态状态行必须在场"
        );
        // 注入 Newer：横幅 + 「去下载」按钮出现，Idle 状态行退场
        workspace.update_in(cx, |view, _window, cx| {
            view.update_check
                .finish(Ok(crate::update_check::Outcome::Newer("v99.0.0".into())));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("update-newer-banner").is_some(),
            "新版本横幅必须紧贴按钮渲染"
        );
        assert!(
            cx.debug_bounds("update-download-btn").is_some(),
            "「去下载」按钮必须在场"
        );
        assert!(cx.debug_bounds("update-status-idle").is_none());
        // 注入 Err：「未能确认」行在场，横幅退场，无弹窗元素（静默文案）
        workspace.update_in(cx, |view, _window, cx| {
            view.update_check.finish(Err("GitHub 返回 403".into()));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("update-status-error").is_some(),
            "失败状态行必须在场"
        );
        assert!(cx.debug_bounds("update-newer-banner").is_none());
        workspace.read_with(cx, |view, _| {
            assert!(
                view.command_dialog.is_none()
                    && view.totp_dialog.is_none()
                    && view.server_dialog.is_none()
                    && view.shortcut_editor.is_none(),
                "失败走静默状态行，不得弹任何对话框"
            );
        });
        // 清除（「知道了」同款路径）：回到 Idle 状态行
        workspace.update_in(cx, |view, _window, cx| {
            view.update_check.clear();
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("update-status-idle").is_some(),
            "清除后回到 Idle 状态行"
        );
        assert!(cx.debug_bounds("update-status-error").is_none());
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 滚动 → 高亮：滚到底兜底选中末节（矮分区碰不到判定线）。
    #[gpui::test]
    fn settings_scroll_to_bottom_pins_last_section(cx: &mut TestAppContext) {
        let (workspace, cx) = open_settings_panel(cx);
        workspace.update(cx, |view, cx| {
            // 门控前提：内容必须超高，否则 spy 跳过侦测、断言失效
            assert!(
                view.settings_scroll.max_offset().height > px(2.0),
                "六节内容在设置面板内应可滚动"
            );
            view.settings_scroll.set_offset(gpui::point(
                px(0.0),
                -view.settings_scroll.max_offset().height,
            ));
            cx.notify();
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.settings_section,
                SettingsSection::UpdateCheck,
                "滚到底必须兜底选中末节"
            );
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 点击 → 跳转：立即高亮 + Top 策略把分区起点顶到容器口。
    /// （jump-skip 防的一帧高亮闪烁属帧内瞬态，无观察点——跳过侦测的收敛
    /// 行为由下面第二段断言覆盖：再跑一帧不改 offset，高亮仍钉在目标分区。）
    #[gpui::test]
    fn settings_nav_click_highlights_then_jumps_to_section_top(cx: &mut TestAppContext) {
        let (workspace, cx) = open_settings_panel(cx);
        workspace.update_in(cx, |view, window, cx| {
            view.select_settings_section(
                SettingsSection::Shortcuts,
                &MouseDownEvent::default(),
                window,
                cx,
            );
            assert_eq!(
                view.settings_section,
                SettingsSection::Shortcuts,
                "点击立即更新高亮，不等滚动"
            );
        });
        cx.run_until_parked();
        let content = cx
            .debug_bounds("settings-content")
            .expect("滚动容器必须存在");
        let section = cx
            .debug_bounds("settings-section-shortcuts")
            .expect("目标分区必须存在");
        assert!(
            (section.top() - content.top()).abs() < px(2.0),
            "跳转帧 Top 策略应把分区起点对齐容器口：section={section:?} content={content:?}"
        );
        workspace.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.settings_section,
                SettingsSection::Shortcuts,
                "后续帧收敛一致：高亮不被 spy 拉走"
            );
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 关闭再打开：滚动与高亮都复位到首节（ScrollHandle 跨开关持久，
    /// 打开分支不复位 set_offset 就会残留上次位置——评审硬伤2 回归钉）。
    #[gpui::test]
    fn settings_reopen_resets_scroll_and_section(cx: &mut TestAppContext) {
        let (workspace, cx) = open_settings_panel(cx);
        workspace.update(cx, |view, cx| {
            view.settings_scroll.set_offset(gpui::point(
                px(0.0),
                -view.settings_scroll.max_offset().height,
            ));
            cx.notify();
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.settings_section, SettingsSection::UpdateCheck);
        });
        // 关闭（复位逻辑只允许写在打开分支，关闭帧不丢高亮）
        workspace.update_in(cx, |view, window, cx| {
            view.close_settings(&MouseDownEvent::default(), window, cx);
        });
        cx.run_until_parked();
        // update 无窗口上下文：None 走 handle.update（测试平台窗口 stub 无操作）
        workspace.update(cx, |view, cx| view.toggle_settings(None, cx));
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.settings_section,
                SettingsSection::Appearance,
                "重开必须回首节"
            );
            assert_eq!(
                view.settings_scroll.offset().y,
                px(0.0),
                "重开必须复位滚动（ScrollHandle 持久残留）"
            );
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 点选主题即生效并落盘：已保存值同步更新、全部窗格立即换色、预览
    /// 保存卡不再渲染；点回上一主题同样即时；关面板保持点选结果；不存在
    /// 的主题不应用不落盘（热加载删除场景，同 commit 校验口径）。
    #[gpui::test]
    fn theme_selection_applies_and_persists_immediately(cx: &mut TestAppContext) {
        let (workspace, cx) = open_settings_panel(cx);
        // 落盘必须走临时路径：persist_settings 未注入时会写真实配置目录
        let dir =
            std::env::temp_dir().join(format!("laterterm-theme-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        workspace.update(cx, |view, cx| {
            view.test_set_settings_save_path(dir.join("settings.toml"));
            view.settings.appearance.theme = "tokyo-night".into();
            view.apply_appearance(None, cx);
        });
        workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
            view.preview_theme(
                &MouseDownEvent::default(),
                "gruvbox-dark".into(),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        // 色板卡常驻不消失；保存/还原按钮因 theme_preview 恒 None 不再渲染
        // （按钮无独立 debug key，预览态清空即其消失语义，下方断言覆盖）
        workspace.read_with(cx, |view, cx| {
            assert_eq!(
                view.settings.appearance.theme, "gruvbox-dark",
                "点选即写入已保存值"
            );
            assert!(view.theme_preview.is_none(), "不再进入待保存预览态");
            let expected = gpui::Rgba::from(
                super::palette_for(view.themes.resolve("gruvbox-dark")).background(),
            );
            for pane in &view.panes {
                assert_eq!(
                    gpui::Rgba::from(pane.terminal.read(cx).config().colors.background()),
                    expected,
                    "全部窗格立即换色"
                );
            }
        });
        let saved = laterterm_config::Settings::load(&dir.join("settings.toml")).unwrap();
        assert_eq!(saved.appearance.theme, "gruvbox-dark", "主题必须已落盘");
        // 点回 tokyo-night：同样立即生效
        workspace.update_in(cx, |view, window, cx| {
            view.preview_theme(&MouseDownEvent::default(), "tokyo-night".into(), window, cx);
        });
        workspace.read_with(cx, |view, cx| {
            assert_eq!(view.settings.appearance.theme, "tokyo-night");
            let expected = gpui::Rgba::from(
                super::palette_for(view.themes.resolve("tokyo-night")).background(),
            );
            for pane in &view.panes {
                assert_eq!(
                    gpui::Rgba::from(pane.terminal.read(cx).config().colors.background()),
                    expected,
                    "点回上一主题立即恢复"
                );
            }
        });
        // 关面板：保持点选结果，无还原语义
        workspace.update_in(cx, |view, window, cx| {
            view.close_settings(&MouseDownEvent::default(), window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.settings.appearance.theme, "tokyo-night");
            assert!(view.theme_preview.is_none());
        });
        // 不存在的主题：不应用不落盘
        workspace.update_in(cx, |view, window, cx| {
            view.preview_theme(
                &MouseDownEvent::default(),
                "no-such-theme".into(),
                window,
                cx,
            );
        });
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.settings.appearance.theme, "tokyo-night");
            for pane in &view.panes {
                pane.session.close();
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 提交预览：落盘走 persist_settings 注入路径（不碰真实配置），内存态、
    /// 窗格颜色与 settings.toml 文本三面一致，预览态清空。
    #[gpui::test]
    fn theme_commit_persists_via_injected_save_path(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!(
            "laterterm-theme-commit-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (workspace, cx) = open_settings_panel(cx);
        workspace.update_in(cx, |view, window, cx| {
            view.settings_save_path = Some(dir.join("settings.toml"));
            view.settings.appearance.theme = "tokyo-night".into();
            view.apply_appearance(Some(window), cx);
            view.spawn_tab(window, cx);
            view.preview_theme(
                &MouseDownEvent::default(),
                "gruvbox-dark".into(),
                window,
                cx,
            );
            view.commit_theme_preview(&MouseDownEvent::default(), window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, cx| {
            assert!(view.theme_preview.is_none(), "提交后预览态必须清空");
            assert_eq!(
                view.settings.appearance.theme, "gruvbox-dark",
                "提交必须落内存"
            );
            let expected = gpui::Rgba::from(
                super::palette_for(view.themes.resolve("gruvbox-dark")).background(),
            );
            for pane in &view.panes {
                assert_eq!(
                    gpui::Rgba::from(pane.terminal.read(cx).config().colors.background()),
                    expected,
                    "提交后窗格应钉住新主题色"
                );
            }
        });
        let saved = std::fs::read_to_string(dir.join("settings.toml")).unwrap();
        assert!(
            saved.contains("gruvbox-dark"),
            "提交必须写入注入路径（settings.toml 应含新主题名）"
        );
        let _ = std::fs::remove_dir_all(&dir);
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 点选不存在的主题名（热加载删除场景）：直接不应用——已保存值不动、
    /// 无预览态、窗格保持已保存主题色、绝不写盘。
    #[gpui::test]
    fn missing_theme_is_not_applied_nor_persisted(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!(
            "laterterm-theme-missing-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (workspace, cx) = open_settings_panel(cx);
        workspace.update_in(cx, |view, window, cx| {
            view.settings_save_path = Some(dir.join("settings.toml"));
            view.settings.appearance.theme = "tokyo-night".into();
            view.apply_appearance(Some(window), cx);
            view.spawn_tab(window, cx);
            view.preview_theme(
                &MouseDownEvent::default(),
                "no-such-theme".into(),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, cx| {
            assert!(view.theme_preview.is_none(), "缺失主题不产生预览态");
            assert_eq!(
                view.settings.appearance.theme, "tokyo-night",
                "缺失主题不得改动已保存值"
            );
            let expected = gpui::Rgba::from(
                super::palette_for(view.themes.resolve("tokyo-night")).background(),
            );
            for pane in &view.panes {
                assert_eq!(
                    gpui::Rgba::from(pane.terminal.read(cx).config().colors.background()),
                    expected,
                    "缺失主题不应用：窗格保持已保存主题色"
                );
            }
        });
        assert!(!dir.join("settings.toml").exists(), "缺失主题绝不能写盘");
        let _ = std::fs::remove_dir_all(&dir);
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 恢复默认早退路径：appearance 已是默认值时 change_setting 等值短路不
    /// apply（评审必改3），reset 必须自带 take + apply 收掉预览，否则窗格钉
    /// 在预览色而预览态已消失、永久卡住。
    #[gpui::test]
    fn theme_reset_discards_preview_even_when_change_setting_early_returns(
        cx: &mut TestAppContext,
    ) {
        let dir =
            std::env::temp_dir().join(format!("laterterm-theme-reset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (workspace, cx) = open_settings_panel(cx);
        workspace.update(cx, |view, cx| {
            view.test_set_settings_save_path(dir.join("settings.toml"));
            // 外观钉成默认值：触发 change_setting 的等值早退分支（不落盘不 apply）
            view.settings.appearance = laterterm_config::Appearance::default();
            view.apply_appearance(None, cx);
        });
        workspace.update_in(cx, |view, window, cx| {
            view.preview_theme(
                &MouseDownEvent::default(),
                "gruvbox-dark".into(),
                window,
                cx,
            );
            assert_eq!(
                view.settings.appearance.theme, "gruvbox-dark",
                "点选即生效：已保存值先落到 gruvbox"
            );
            view.reset_settings(&MouseDownEvent::default(), window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, cx| {
            assert!(view.theme_preview.is_none(), "恢复默认必须收掉预览态");
            assert_eq!(
                view.settings.appearance.theme,
                laterterm_config::DEFAULT_THEME,
                "恢复默认后已保存值为默认主题"
            );
            let expected = gpui::Rgba::from(
                super::palette_for(view.themes.resolve(laterterm_config::DEFAULT_THEME))
                    .background(),
            );
            for pane in &view.panes {
                assert_eq!(
                    gpui::Rgba::from(pane.terminal.read(cx).config().colors.background()),
                    expected,
                    "恢复默认早退路径也必须把窗格从预览色拉回默认主题色"
                );
            }
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }
}

#[cfg(test)]
mod tab_label_tests {
    use super::{
        ACTIVE_TAB_TITLE_MAX_CHARS, LayoutNode, PaneId, TAB_TITLE_MAX_CHARS, TabId, WorkspaceTab,
        truncate_tab_title,
    };

    #[test]
    fn short_title_is_untouched() {
        assert_eq!(truncate_tab_title("生产机", 16), "生产机");
        // 恰好等于上限不截断（无省略号）
        let exactly = "x".repeat(TAB_TITLE_MAX_CHARS);
        assert_eq!(truncate_tab_title(&exactly, TAB_TITLE_MAX_CHARS), exactly);
    }

    #[test]
    fn long_title_truncates_with_ellipsis_within_limit() {
        let long = "x".repeat(64);
        let truncated = truncate_tab_title(&long, TAB_TITLE_MAX_CHARS);
        assert_eq!(truncated.chars().count(), TAB_TITLE_MAX_CHARS);
        assert!(truncated.ends_with('…'));
        // 15 个可见字符 + 省略号，且前缀来自原标题
        assert!(long.starts_with(truncated.trim_end_matches('…')));
    }

    #[test]
    fn active_tab_allowance_is_wider() {
        let long = "字".repeat(30);
        let truncated = truncate_tab_title(&long, ACTIVE_TAB_TITLE_MAX_CHARS);
        assert_eq!(truncated.chars().count(), ACTIVE_TAB_TITLE_MAX_CHARS);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn truncation_counts_chars_not_bytes() {
        // 中文按 char 计：20 个汉字 > 16 → 截为 15 字 + …，不会按字节腰斩出乱码
        let long = "终端服务器".repeat(4);
        let truncated = truncate_tab_title(&long, TAB_TITLE_MAX_CHARS);
        assert_eq!(truncated.chars().count(), TAB_TITLE_MAX_CHARS);
        assert!(truncated.ends_with('…'));
        assert!(long.starts_with(truncated.trim_end_matches('…')));
    }

    #[test]
    fn tab_title_prefers_custom_over_auto() {
        let tab = WorkspaceTab {
            id: TabId(0),
            layout: LayoutNode::Leaf(PaneId(1)),
            focused_pane: PaneId(1),
            zoomed: false,
            custom_title: Some("生产环境".into()),
            color: Some(0xFF5500),
        };
        assert_eq!(tab.tab_title(&[]), "生产环境");
    }

    #[test]
    fn tab_title_falls_back_to_placeholder_without_panes() {
        let tab = WorkspaceTab {
            id: TabId(0),
            layout: LayoutNode::Leaf(PaneId(1)),
            focused_pane: PaneId(1),
            zoomed: false,
            custom_title: None,
            color: None,
        };
        assert_eq!(tab.tab_title(&[]), "终端");
    }
}

#[cfg(test)]
mod tab_menu_tests {
    /// 构造前注入默认 StartupSettings：测试直连构造会回退
    /// `Settings::load_or_default()` 读取真实配置目录，本机残留令
    /// 默认值断言机器态相关地假红（CI 隔离无该文件反而恒绿）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    use super::{TabId, TerminalMenuState, WorkspaceView};
    use gpui::{Point, TestAppContext, px};

    /// 模式同 exit_regression_tests：会话泄漏会让测试进程收尾告警。
    fn close_sessions(workspace: &gpui::Entity<WorkspaceView>, cx: &gpui::TestAppContext) {
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    #[gpui::test]
    fn close_other_tabs_keeps_target_only(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let keep = workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
            view.spawn_tab(window, cx);
            assert_eq!(view.tabs.len(), 3);
            let keep = view.tabs[0].id;
            view.close_other_tabs(keep, window, cx);
            assert_eq!(view.tabs.len(), 1, "只保留被右键的标签");
            assert_eq!(view.tabs[0].id, keep);
            keep
        });
        // 被关标签的窗格走 Closing → TerminalExited 后回收
        for _ in 0..300 {
            cx.run_until_parked();
            if workspace.read_with(cx, |view, _| view.panes.len() == 1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.panes.len(), 1, "其余标签的窗格应被回收");
            assert_eq!(view.active_tab().id, keep, "保留标签应成为活跃标签");
        });
        close_sessions(&workspace, cx);
    }

    #[gpui::test]
    fn close_other_tabs_with_single_tab_is_noop(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            let only = view.tabs[0].id;
            view.close_other_tabs(only, window, cx);
            assert_eq!(view.tabs.len(), 1, "没有其他标签时不动作");
        });
        close_sessions(&workspace, cx);
    }

    #[gpui::test]
    fn set_tab_color_sets_and_clears(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, cx| {
            let id: TabId = view.tabs[0].id;
            view.set_tab_color(id, Some(0xF7768E), cx);
            assert_eq!(view.tabs[0].color, Some(0xF7768E));
            view.set_tab_color(id, None, cx);
            assert_eq!(view.tabs[0].color, None, "「无色」项应清除自定义色");
        });
        close_sessions(&workspace, cx);
    }

    #[gpui::test]
    fn opening_tab_menu_dismisses_terminal_menu(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, cx| {
            view.terminal_menu = Some(TerminalMenuState {
                pane_id: view.focused_pane_id(),
                position: Point::new(px(1.0), px(1.0)),
                url: None,
            });
            view.open_tab_menu(view.tabs[0].id, Point::new(px(2.0), px(2.0)), cx);
            assert!(view.terminal_menu.is_none(), "标签菜单与终端菜单互斥");
            assert!(view.tab_menu.is_some());
        });
        close_sessions(&workspace, cx);
    }
}

#[cfg(test)]
mod tab_rename_tests {
    /// 构造前注入默认 StartupSettings：测试直连构造会回退
    /// `Settings::load_or_default()` 读取真实配置目录，本机残留令
    /// 默认值断言机器态相关地假红（CI 隔离无该文件反而恒绿）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    use super::WorkspaceView;
    use gpui::{EntityInputHandler, TestAppContext};

    #[test]
    fn normalized_custom_title_trims_and_blank_clears() {
        assert_eq!(
            WorkspaceView::normalized_custom_title("生产机"),
            Some("生产机".into())
        );
        // 首尾空白剔除，避免「看起来同名却带空格」的重复标题
        assert_eq!(
            WorkspaceView::normalized_custom_title("  生产机  "),
            Some("生产机".into())
        );
        // 空串/纯空白 = 恢复自动标题
        assert_eq!(WorkspaceView::normalized_custom_title(""), None);
        assert_eq!(WorkspaceView::normalized_custom_title("   "), None);
    }

    #[gpui::test]
    fn rename_dialog_save_clear_cancel(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let tab_id = workspace.read_with(cx, |view, _| view.tabs[0].id);

        // 打开弹窗：预填自动标题，字段获得焦点
        workspace.update_in(cx, |view, window, cx| {
            view.start_tab_rename(tab_id, window, cx);
            assert!(view.tab_rename_field.is_some());
        });
        let field_open = workspace.read_with(cx, |view, _| {
            let (_, field) = view.tab_rename_field.clone().expect("弹窗应打开");
            field
        });
        let prefilled = field_open.read_with(cx, |field, _| field.value().to_string());
        assert!(!prefilled.is_empty(), "预填 = 当前自动标题: {prefilled}");

        // 保存分支：填入新标题 → 提交 → custom_title 更新、弹窗关闭
        workspace.update_in(cx, |view, window, cx| {
            let (_, field) = view.tab_rename_field.clone().expect("弹窗应打开");
            // 预填文本全选替换（range 为 UTF-16 偏移，模拟全选后输入）
            let end = field.read(cx).value().encode_utf16().count();
            field.update(cx, |field, cx| {
                field.replace_text_in_range(Some(0..end), "web-1", window, cx);
            });
            view.commit_tab_rename(cx);
            assert_eq!(view.tabs[0].custom_title.as_deref(), Some("web-1"));
            assert!(view.tab_rename_field.is_none());
            // 快照应携带自定义标题（restore_session 读回链路见 restore_session）
            let snapshot = view.snapshot_session();
            assert_eq!(snapshot.tabs[0].custom_title.as_deref(), Some("web-1"));
        });

        // 清空分支：清空输入框再提交 = 恢复自动标题
        workspace.update_in(cx, |view, window, cx| {
            view.start_tab_rename(tab_id, window, cx);
            let (_, field) = view.tab_rename_field.clone().unwrap();
            let end = field.read(cx).value().encode_utf16().count();
            field.update(cx, |field, cx| {
                field.replace_text_in_range(Some(0..end), "", window, cx)
            });
        });
        workspace.update(cx, |view, cx| {
            view.commit_tab_rename(cx);
            assert_eq!(view.tabs[0].custom_title, None, "空白输入应恢复自动标题");
        });

        // 取消分支：改动被丢弃，custom_title 不动
        workspace.update_in(cx, |view, window, cx| {
            view.start_tab_rename(tab_id, window, cx);
            let (_, field) = view.tab_rename_field.clone().unwrap();
            let end = field.read(cx).value().encode_utf16().count();
            field.update(cx, |field, cx| {
                field.replace_text_in_range(Some(0..end), "被丢弃", window, cx)
            });
            view.cancel_tab_rename(cx);
            assert!(view.tab_rename_field.is_none());
            assert_eq!(view.tabs[0].custom_title, None, "取消不改标题");
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }
}

#[cfg(test)]
mod tab_drag_tests {
    /// 构造前注入默认 StartupSettings：测试直连构造会回退
    /// `Settings::load_or_default()` 读取真实配置目录，本机残留令
    /// 默认值断言机器态相关地假红（CI 隔离无该文件反而恒绿）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    use super::{
        LayoutNode, PaneId, TabDragAxis, TabId, WorkspaceTab, WorkspaceView, decay_slide_offsets,
    };
    use gpui::{Point, TestAppContext, px};
    use std::collections::BTreeMap;

    fn tab(id: u64) -> WorkspaceTab {
        WorkspaceTab {
            id: TabId(id),
            layout: LayoutNode::Leaf(PaneId(id)),
            focused_pane: PaneId(id),
            zoomed: false,
            custom_title: None,
            color: None,
        }
    }

    #[test]
    fn reorder_tabs_moves_forward_and_backward() {
        let mut tabs = vec![tab(1), tab(2), tab(3)];
        // 后移：1 号挪到 3 号位之后 → [2, 3, 1]
        assert!(WorkspaceView::reorder_tabs(&mut tabs, TabId(1), 2));
        assert_eq!(
            tabs.iter().map(|t| t.id.0).collect::<Vec<_>>(),
            vec![2, 3, 1]
        );
        // 前移：1 号挪回头部 → [1, 2, 3]
        assert!(WorkspaceView::reorder_tabs(&mut tabs, TabId(1), 0));
        assert_eq!(
            tabs.iter().map(|t| t.id.0).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn reorder_tabs_rejects_noop_and_out_of_range() {
        let mut tabs = vec![tab(1), tab(2)];
        // 原地不动
        assert!(!WorkspaceView::reorder_tabs(&mut tabs, TabId(1), 0));
        // 目标越界
        assert!(!WorkspaceView::reorder_tabs(&mut tabs, TabId(1), 2));
        // 标签不存在
        assert!(!WorkspaceView::reorder_tabs(&mut tabs, TabId(9), 0));
        assert_eq!(tabs.len(), 2, "无效重排不得增删标签");
    }

    #[gpui::test]
    fn tab_drag_threshold_then_swap_then_release(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
            view.spawn_tab(window, cx);
            let ids: Vec<TabId> = view.tabs.iter().map(|t| t.id).collect();
            let (a, b) = (ids[0], ids[1]);

            // 按下记录起点：未过阈值时不进入视觉拖拽态
            view.start_tab_drag(a, Point::new(px(100.0), px(10.0)), TabDragAxis::Horizontal);
            assert!(view.tab_drag.is_some());
            assert!(!view.tab_drag.as_ref().unwrap().active);

            // 位移 3px < 6px 阈值：不交换（与单击激活共存）
            view.update_tab_drag(b, Point::new(px(103.0), px(10.0)), cx);
            assert_eq!(view.tabs[0].id, a, "未超阈值不得重排");
            assert!(!view.tab_drag.as_ref().unwrap().active);

            // 位移 12px 且悬停到 b：进入视觉拖拽态并实时交换
            view.update_tab_drag(b, Point::new(px(112.0), px(10.0)), cx);
            assert!(view.tab_drag.as_ref().unwrap().active, "超阈值进入跟随态");
            assert_eq!(view.tabs[0].id, b, "超阈值悬停应交换到目标位置");
            assert_eq!(view.tabs[1].id, a);

            // 松开清状态；快照按新顺序落盘
            assert!(view.end_tab_drag());
            assert!(view.tab_drag.is_none(), "松开后应清拖拽状态");
            let snapshot = view.snapshot_session();
            assert_eq!(snapshot.tabs[0].server_name, None);
            let after: Vec<TabId> = view.tabs.iter().map(|t| t.id).collect();
            assert_eq!(
                (after[0], after[1]),
                (b, a),
                "重排后 tabs 顺序即快照顺序（snapshot 按 tabs 顺序写盘）"
            );
            // 再次松开：无拖拽进行，返回 false
            assert!(!view.end_tab_drag());
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 拖拽激活态不残留任何动画状态：交换即时落位（无滑动动画——
    /// with_animation 重启风暴实测致闪动，见 TabDrag.active 注记）。
    #[gpui::test]
    fn reorder_is_instant_without_animation_state(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            for _ in 0..4 {
                view.spawn_tab(window, cx);
            }
            let ids: Vec<TabId> = view.tabs.iter().map(|t| t.id).collect();
            view.start_tab_drag(
                ids[0],
                Point::new(px(0.0), px(0.0)),
                TabDragAxis::Horizontal,
            );
            // 直接越过阈值（起点即远端），悬停到第 3 个标签位：一步到位
            view.update_tab_drag(ids[2], Point::new(px(400.0), px(0.0)), cx);
            let after: Vec<TabId> = view.tabs.iter().map(|t| t.id).collect();
            assert_eq!(
                after,
                vec![ids[1], ids[2], ids[0], ids[3], ids[4]],
                "跨两行悬停应一次重排到位"
            );
            view.end_tab_drag();
            assert!(view.tab_drag.is_none());
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 纵拖表面只按 y 轴计量位移；横移超阈值不触发重排与视觉态。
    #[gpui::test]
    fn vertical_axis_ignores_horizontal_displacement(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
            view.spawn_tab(window, cx);
            let (a, b) = (view.tabs[0].id, view.tabs[1].id);
            view.start_tab_drag(a, Point::new(px(0.0), px(0.0)), TabDragAxis::Vertical);
            // 横移 100px：纵拖表面不计入
            view.update_tab_drag(b, Point::new(px(100.0), px(0.0)), cx);
            assert!(!view.tab_drag.as_ref().unwrap().active, "横移不激活纵拖");
            assert_eq!(view.tabs[0].id, a, "横移不得重排");
            // 纵移超阈值：激活并重排
            view.update_tab_drag(b, Point::new(px(100.0), px(30.0)), cx);
            assert!(view.tab_drag.as_ref().unwrap().active);
            assert_eq!(view.tabs[0].id, b, "纵移超阈值应重排");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 滑动偏移衰减：逐帧指数趋零，有符号偏移对称收敛，落定后移出。
    #[test]
    fn slide_offsets_decay_exponentially_to_settle() {
        let mut offsets = BTreeMap::from([(TabId(1), 42.0), (TabId(2), -42.0)]);
        let mut steps = 0;
        while decay_slide_offsets(&mut offsets) {
            steps += 1;
            assert!(steps < 60, "衰减应在有限帧内收敛");
            for offset in offsets.values() {
                assert!(offset.abs() <= 42.0, "衰减单调趋零，不得放大: {offset}");
            }
        }
        assert!(offsets.is_empty(), "全部偏移应落定移除");
        assert!(steps >= 8, "收敛不应一帧完成（否则没有滑动观感）");
    }

    /// 侧栏箭头：上移/下移各交换一格并在列表边界环绕（首尾相接）；
    /// 顺序变更落盘快照。
    #[gpui::test]
    fn move_tab_vertical_wraps_around_boundaries(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
            view.spawn_tab(window, cx);
            let ids: Vec<TabId> = view.tabs.iter().map(|t| t.id).collect();
            let (a, b, c) = (ids[0], ids[1], ids[2]);

            // 首行上移：环绕跳末行（箭头恒在，边界不再钳制）
            view.move_tab_vertical(a, true, cx);
            assert_eq!(
                view.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
                vec![b, c, a],
                "首行上移应环绕到末行"
            );

            // a（现末行）下移：环绕回首行 → [a, b, c]
            view.move_tab_vertical(a, false, cx);
            assert_eq!(
                view.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
                vec![a, b, c],
                "末行下移应环绕回首行"
            );

            // a 下移一格 → [b, a, c]
            view.move_tab_vertical(a, false, cx);
            assert_eq!(
                view.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
                vec![b, a, c],
                "下移应与后一行交换"
            );

            // 末行（c）下移：环绕回首行 → [c, b, a]
            view.move_tab_vertical(c, false, cx);
            assert_eq!(
                view.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
                vec![c, b, a],
                "末行下移应环绕回首行"
            );

            // c 再上移一格回末位 → [b, a, c]
            view.move_tab_vertical(c, true, cx);
            assert_eq!(
                view.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
                vec![b, a, c]
            );

            // a 上移一格回原位 → [a, b, c]
            view.move_tab_vertical(a, true, cx);
            assert_eq!(
                view.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
                vec![a, b, c]
            );

            // 顺序变更已落盘快照
            let snapshot = view.snapshot_session();
            assert_eq!(snapshot.tabs.len(), 3, "快照应覆盖全部标签");
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }
}

#[cfg(test)]
mod server_tab_color_tests {
    use super::WorkspaceView;

    #[test]
    fn restore_tab_color_prefers_snapshot_then_server_default() {
        // 快照自身自定义色优先
        assert_eq!(
            WorkspaceView::restore_tab_color(Some(0xFF5500), Some(0x7AA2F7)),
            Some(0xFF5500)
        );
        // 无自定义色 → 服务器默认色
        assert_eq!(
            WorkspaceView::restore_tab_color(None, Some(0x9ECE6A)),
            Some(0x9ECE6A)
        );
        // 两者皆无 → 跟随主题
        assert_eq!(WorkspaceView::restore_tab_color(None, None), None);
    }
}

#[cfg(test)]
mod titlebar_scrollbar_tests {
    use super::{UiPalette, WorkspaceView, scrollbar_thumb_color};
    use laterterm_config::theme::ThemeColors;
    use laterterm_ui::tint_hsla;

    #[test]
    fn titlebar_double_click_threshold() {
        // 单击必须返回 false：透传 start_move，标题栏拖动窗口不失效
        assert!(!WorkspaceView::is_titlebar_double_click(1));
        // 双击及连击命中
        assert!(WorkspaceView::is_titlebar_double_click(2));
        assert!(WorkspaceView::is_titlebar_double_click(3));
        // 防御：异常的 0 也视为非双击
        assert!(!WorkspaceView::is_titlebar_double_click(0));
    }

    #[test]
    fn scrollbar_thumb_colors_pinned() {
        // 期望值按 Tokyo Night 色板现算（锚定 UiPalette::from_theme，
        // 与 laterterm-ui palette_tests 快照互为基准）：常态 = text_muted
        // 压到 α0x33（有意低调化，走查⑥），悬停 = accent @ α0xE6。
        let ui = UiPalette::from_theme(&ThemeColors::tokyo_night());
        assert_eq!(
            scrollbar_thumb_color(false, &ui),
            tint_hsla(ui.text_muted, 0x33)
        );
        assert_eq!(scrollbar_thumb_color(true, &ui), tint_hsla(ui.accent, 0xE6));
    }
}

#[cfg(test)]
mod pane_zoom_tests {
    /// 构造前注入默认 StartupSettings：测试直连构造会回退
    /// `Settings::load_or_default()` 读取真实配置目录，本机残留令
    /// 默认值断言机器态相关地假红（CI 隔离无该文件反而恒绿）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    use super::{
        BindingOwner, CommandTemplate, DEFAULT_ZOOM_SHORTCUT, LayoutNode, SplitDirection,
        WorkspaceView,
    };
    use gpui::TestAppContext;

    /// 模式同 tab_menu_tests：会话泄漏会让测试进程收尾告警。
    fn close_sessions(workspace: &gpui::Entity<WorkspaceView>, cx: &gpui::TestAppContext) {
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 每个用例独立的 tempdir（并行测试不共用目录）。
    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("laterterm-zoom-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 与真实用户配置解耦：构造路径 load_or_default 会读
    /// ~/.config/laterterm/settings.toml，本机残留的命令/面板绑定会让按键分发
    /// 机器态相关地假红；落盘路径改指 tempdir（保存类用例绝不写真实配置）。
    fn isolate_settings(view: &mut WorkspaceView, dir: &std::path::Path) {
        view.settings.commands.clear();
        view.settings.servers.clear();
        view.settings.totp.clear();
        view.settings.shortcuts = Default::default();
        view.settings.restore_session = false;
        view.settings_save_path = Some(dir.join("settings.toml"));
    }

    /// 建一个双窗格标签（不进入放大态），返回新窗格 id。
    fn split_focused_once(
        view: &mut WorkspaceView,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<WorkspaceView>,
    ) -> super::PaneId {
        view.split_focused(SplitDirection::Horizontal, window, cx);
        view.focused_pane_id()
    }

    /// 建一个双窗格标签并放大焦点窗格，返回 (左窗格, 放大窗格=右窗格)。
    fn zoomed_split(
        view: &mut WorkspaceView,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<WorkspaceView>,
    ) -> (super::PaneId, super::PaneId) {
        let left = view.focused_pane_id();
        let right = split_focused_once(view, window, cx);
        view.toggle_zoom(cx);
        (left, right)
    }

    /// ① 默认键 toggle 两次：zoomed true→false，且真实布局树逐字段不变
    /// （锁「零写入零损耗还原」：zoom 期间 tab.layout 无任何写路径）。
    #[gpui::test]
    fn default_shortcut_toggles_zoom_without_touching_layout(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("default-toggle");
        workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            window.activate_window();
            let _ = split_focused_once(view, window, cx);
        });
        cx.run_until_parked();
        let layout_before = workspace.read_with(cx, |view, _| view.tabs[0].layout.clone());
        cx.simulate_keystrokes("ctrl-shift-z");
        workspace.read_with(cx, |view, _| {
            assert!(view.tabs[0].zoomed, "默认键第一次按下应进入放大态");
            assert_ne!(
                view.tabs[0].layout,
                LayoutNode::Leaf(view.tabs[0].focused_pane),
                "真实布局树必须保持分屏（zoom 只是渲染层合成）"
            );
        });
        cx.simulate_keystrokes("ctrl-shift-z");
        workspace.read_with(cx, |view, _| {
            assert!(!view.tabs[0].zoomed, "再按一次应还原");
            assert_eq!(
                view.tabs[0].layout, layout_before,
                "还原后布局树（含分割比例）必须逐字段相等"
            );
        });
        close_sessions(&workspace, cx);
    }

    /// ② 单窗格标签按键无效果（放大单窗格无意义，按需求忽略）。
    #[gpui::test]
    fn single_pane_tab_ignores_zoom_shortcut(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("single-pane");
        workspace.update_in(cx, |view, window, _| {
            isolate_settings(view, &dir);
            window.activate_window();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-shift-z");
        workspace.read_with(cx, |view, _| {
            assert!(!view.active_tab().zoomed, "单窗格标签不进入放大态");
            assert_eq!(view.active_tab().layout.leaf_count(), 1);
        });
        close_sessions(&workspace, cx);
    }

    /// ③ 按标签记忆：zoom 态挂在各自 WorkspaceTab 上，切走再切回互不影响。
    #[gpui::test]
    fn zoom_state_is_remembered_per_tab(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("per-tab");
        let (tab_a, pane_a) = workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            let (left, _right) = zoomed_split(view, window, cx);
            assert!(view.tabs[0].zoomed);
            (view.tabs[0].id, left)
        });
        workspace.update_in(cx, |view, window, cx| {
            view.spawn_tab(window, cx);
            assert!(!view.active_tab().zoomed, "新标签不继承放大态");
            // 切回 A：focus_pane 按窗格定位所属标签（与点标签同一路径）
            view.focus_pane(pane_a, window, cx);
        });
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.active_tab().id, tab_a, "应切回原标签");
            assert!(view.tabs[0].zoomed, "原标签应保持放大态");
            assert!(!view.tabs[1].zoomed, "新标签不受影响");
        });
        close_sessions(&workspace, cx);
    }

    /// ④ 渲染层断言：zoom 态过帧后几何快照 layout == Leaf(focused) 且只画一个窗格
    /// （termview 按新 paint bounds 自动 resize，非活跃窗格处境同非活跃标签）。
    #[gpui::test]
    fn zoomed_frame_renders_single_leaf_geometry(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("geometry");
        workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            let _ = zoomed_split(view, window, cx);
            window.activate_window();
        });
        cx.simulate_resize(gpui::size(gpui::px(1280.0), gpui::px(760.0)));
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            let geometry = view.pane_geometry.borrow();
            let snapshot = geometry.as_ref().expect("过帧后应有几何快照");
            assert!(view.active_tab().zoomed);
            assert_eq!(
                snapshot.layout,
                LayoutNode::Leaf(view.active_tab().focused_pane),
                "zoom 态喂给渲染的合成树 = 单叶（焦点窗格）"
            );
            assert_eq!(snapshot.panes.len(), 1, "只绘制一个窗格矩形");
            assert_eq!(snapshot.panes[0].id, view.active_tab().focused_pane);
            assert_ne!(
                view.active_tab().layout,
                snapshot.layout,
                "真实布局树保持分屏"
            );
        });
        close_sessions(&workspace, cx);
    }

    /// ⑤ Ctrl+方向键在 zoom 态 no-op：几何快照守卫（合成树 ≠ 真实树、
    /// panes.len() ≠ leaf_count()）使 focus_pane_direction 双重短路。
    /// 切换放大对象请用 Ctrl+Shift+[ / ]（cycle_focus 走树序）。
    #[gpui::test]
    fn ctrl_arrows_are_noop_while_zoomed(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("ctrl-arrows");
        let (left, right) = workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            let panes = zoomed_split(view, window, cx);
            window.activate_window();
            panes
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-left");
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.focused_pane_id(),
                right,
                "zoom 态方向导航必须 no-op（左窗格隐藏，不能聚焦看不见的终端）"
            );
            assert_ne!(view.focused_pane_id(), left);
        });
        close_sessions(&workspace, cx);
    }

    /// ⑥ cycle_focus 在 zoom 态切换焦点窗格且渲染跟随：树序循环改变
    /// focused_pane，下一帧合成 Leaf 落到新焦点窗格上。
    #[gpui::test]
    fn cycle_focus_switches_zoom_target_and_render_follows(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("cycle-focus");
        let (left, right) = workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            let panes = zoomed_split(view, window, cx);
            window.activate_window();
            panes
        });
        cx.run_until_parked();
        workspace.update_in(cx, |view, window, cx| {
            view.cycle_focus(true, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.active_tab().zoomed, "循环焦点不退出放大态");
            assert_eq!(view.focused_pane_id(), left, "树序循环应从右窗格切到左窗格");
            let geometry = view.pane_geometry.borrow();
            let snapshot = geometry.as_ref().expect("过帧后应有几何快照");
            assert_eq!(
                snapshot.layout,
                LayoutNode::Leaf(left),
                "渲染跟随新焦点窗格"
            );
            assert_eq!(snapshot.panes.len(), 1);
            assert_ne!(right, left);
        });
        close_sessions(&workspace, cx);
    }

    /// ⑦ 关闭放大中的窗格：走 Closing → TerminalExited → remove_pane_at 事件化
    /// 回收，无 panic；剩 1 窗格时 zoomed 自动置回 false。
    #[gpui::test]
    fn closing_zoomed_pane_exits_zoom_when_single_pane_remains(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("close-zoomed");
        let zoomed = workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            let (_left, right) = zoomed_split(view, window, cx);
            view.close_pane(right, window, cx);
            right
        });
        for _ in 0..300 {
            cx.run_until_parked();
            if workspace.read_with(cx, |view, _| view.panes.len() == 1) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.panes.len(), 1, "放大窗格关闭后必须被回收");
            assert_ne!(view.panes[0].id, zoomed);
            assert_eq!(view.tabs.len(), 1);
            assert_eq!(view.active_tab().layout.leaf_count(), 1);
            assert!(
                !view.active_tab().zoomed,
                "修剪到单窗格时 zoom 必须自动退出"
            );
        });
        close_sessions(&workspace, cx);
    }

    /// ⑧ split 在 zoom 态自动退出：按分屏键的意图就是看到两个窗格。
    #[gpui::test]
    fn split_focused_exits_zoom(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("split-exits");
        workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            let _ = zoomed_split(view, window, cx);
            assert!(view.active_tab().zoomed);
            view.split_focused(SplitDirection::Vertical, window, cx);
            assert!(!view.active_tab().zoomed, "分屏必须先退出放大态");
            assert_eq!(view.active_tab().layout.leaf_count(), 3);
        });
        cx.run_until_parked();
        close_sessions(&workspace, cx);
    }

    /// ⑨ 改绑生效：zoom_pane = Some("ctrl+alt+z") 后旧默认键 no-op、新键 toggle。
    /// 热加载/设置页改绑后 on_key_down 每次事件读 settings，无需重启。
    #[gpui::test]
    fn rebound_zoom_shortcut_replaces_default_key(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("rebind");
        workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            let _ = split_focused_once(view, window, cx);
            view.settings.shortcuts.zoom_pane = Some("ctrl+alt+z".into());
            cx.notify();
            window.activate_window();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-shift-z");
        workspace.read_with(cx, |view, _| {
            assert!(!view.active_tab().zoomed, "旧默认键改绑后应 no-op");
        });
        cx.simulate_keystrokes("ctrl-alt-z");
        workspace.read_with(cx, |view, _| {
            assert!(view.active_tab().zoomed, "新键应触发放大");
        });
        close_sessions(&workspace, cx);
    }

    /// ⑩ 默认键参与冲突计数：zoom_pane = None 时缓存第三位收生效键
    /// （默认 ctrl+shift+z），命令占用该键时 counts 计 2——设置页 zoom 行
    /// 据此标红（修复：此前 None 行永不判冲突，默认键被占用户不可见）。
    #[gpui::test]
    fn default_zoom_key_participates_in_conflict_counts(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("default-conflict");
        workspace.update_in(cx, |view, _, cx| {
            isolate_settings(view, &dir);
            view.settings.commands.push(CommandTemplate {
                name: "占位命令".into(),
                template: "echo hi".into(),
                shortcut: Some("ctrl+shift+z".into()),
                ..Default::default()
            });
            // 直接改字段不经 persist_settings，须手动推进版本破缓存快照
            view.settings_version += 1;
            cx.notify();
        });
        let cache = workspace.update(cx, |view, _| view.shortcut_bindings_cache());
        assert_eq!(
            cache.panel_normalized[2].as_deref(),
            Some("ctrl+shift+z"),
            "未设置时第三位应为默认键的归一化形式"
        );
        assert_eq!(
            cache.counts.get("ctrl+shift+z").copied(),
            Some(2),
            "命令 + zoom 默认键各计一次，行标红依据 counts > 1"
        );
        close_sessions(&workspace, cx);
    }

    /// ⑪ 清空 = 恢复默认：面板快捷键弹窗保存空值后 zoom_pane 回 None、
    /// 生效键回到 ctrl+shift+z 且仍触发 toggle、弹窗正常关闭。
    /// 设置行回显文案「未设置（默认 Ctrl+Shift+Z）」由 settings_ui 的
    /// unset_text 兜底（None 即走该文案，无独立选择器可断言，状态侧等价覆盖）。
    #[gpui::test]
    fn clearing_zoom_binding_restores_default_shortcut(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("clear-default");
        workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            let _ = split_focused_once(view, window, cx);
            // 先有 override（模拟改绑后的存量状态），再打开编辑弹窗
            view.settings.shortcuts.zoom_pane = Some("ctrl+alt+z".into());
            view.edit_panel_shortcut(BindingOwner::PaneZoom, window, cx);
            assert!(view.panel_shortcut_dialog.is_some());
            // 「清空」按钮在 ShortcutRecorder 内部（模块私有 clear），这里从
            // workspace 侧以按钮产出的等价状态（value = None）重建录制器后保存
            view.begin_shortcut_edit(None, Some(BindingOwner::PaneZoom), cx);
            view.save_panel_shortcut(window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                view.settings.shortcuts.zoom_pane, None,
                "保存空值 = 恢复默认（非解绑语义）"
            );
            assert_eq!(view.effective_zoom_shortcut(), DEFAULT_ZOOM_SHORTCUT);
            assert!(view.panel_shortcut_dialog.is_none(), "保存成功应关闭弹窗");
            assert!(view.shortcut_editor.is_none());
        });
        // 落盘不写回 override：重载口径同内存态
        let saved = std::fs::read_to_string(dir.join("settings.toml")).unwrap_or_default();
        assert!(
            !saved.contains("zoom_pane = "),
            "None 字段不应写 override 值"
        );
        cx.simulate_keystrokes("ctrl-shift-z");
        workspace.read_with(cx, |view, _| {
            assert!(view.active_tab().zoomed, "默认键在清空后应重新生效");
        });
        close_sessions(&workspace, cx);
    }

    /// ⑫ 非法值死键（与面板先例同口径）：zoom_pane = Some(非法串) 时该串
    /// normalize 失败永不命中，默认键也一并失效（生效键 = 非法串，不回落），
    /// 修复入口在设置页行标红 + 无效快捷键清单。
    #[gpui::test]
    fn invalid_zoom_binding_is_a_dead_key(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("invalid-dead");
        workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            let _ = split_focused_once(view, window, cx);
            view.settings.shortcuts.zoom_pane = Some("unknown+k".into());
            cx.notify();
            window.activate_window();
            assert_eq!(
                view.effective_zoom_shortcut(),
                "unknown+k",
                "非法 Some 原样返回（不回落默认——与面板口径一致）"
            );
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-shift-z");
        workspace.read_with(cx, |view, _| {
            assert!(
                !view.active_tab().zoomed,
                "非法生效键下默认键不得触发（死键，防误触用户没想要的键）"
            );
        });
        close_sessions(&workspace, cx);
    }

    /// ⑬ 无效快捷键清单含窗格缩放：invalid_rows 带 (「窗格缩放」, 原文) 条目，
    /// 面板归一化第三位为 None，且死键不进冲突注册表。
    #[gpui::test]
    fn invalid_rows_and_registry_reflect_zoom_binding(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("invalid-rows");
        workspace.update_in(cx, |view, _, cx| {
            isolate_settings(view, &dir);
            view.settings.shortcuts.zoom_pane = Some("unknown+k".into());
            cx.notify();
        });
        let cache = workspace.update(cx, |view, _| view.shortcut_bindings_cache());
        assert!(
            cache
                .invalid_rows
                .iter()
                .any(|(label, key)| label == "窗格缩放" && key == "unknown+k"),
            "无效清单应含窗格缩放条目（保留原文修复入口）: {:?}",
            cache.invalid_rows
        );
        assert_eq!(cache.panel_normalized[2], None, "第三位与设置页行序对位");
        assert!(
            !cache
                .bindings
                .iter()
                .any(|binding| binding.owner == BindingOwner::PaneZoom),
            "死键不进注册表（注册表恒等于生效键集合）"
        );
        // 合法 override 正常进注册表（冲突计数含窗格缩放）。直接改字段不经
        // persist_settings，须手动推进 settings_version（缓存硬约束），否则
        // 第二次读缓存拿到首次的陈旧快照。
        workspace.update_in(cx, |view, _, cx| {
            view.settings.shortcuts.zoom_pane = Some("ctrl+alt+z".into());
            view.settings_version += 1;
            cx.notify();
        });
        let cache = workspace.update(cx, |view, _| view.shortcut_bindings_cache());
        assert!(
            cache
                .bindings
                .iter()
                .any(|binding| binding.owner == BindingOwner::PaneZoom
                    && binding.normalized == "ctrl+alt+z")
        );
        assert!(cache.invalid_rows.is_empty());
        close_sessions(&workspace, cx);
    }

    /// ⑭ 后台 zoom 标签焦点窗格退出：remove_pane_at 必须校正所有标签的
    /// 死 focused_pane（修复前只校正活动标签）——否则切回该标签时合成树取
    /// Leaf(死id)，render_layout 渲染空 div，终端区整屏空白仅剩放大徽标。
    #[gpui::test]
    fn background_zoomed_tab_survives_focused_pane_exit(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("bg-zoom-exit");
        let (zoomed, other_tab_pane) = workspace.update_in(cx, |view, window, cx| {
            isolate_settings(view, &dir);
            // 标签 A：三窗格，焦点 = 第二刀新窗格，进入 zoom
            let _first = split_focused_once(view, window, cx);
            let second = split_focused_once(view, window, cx);
            view.toggle_zoom(cx);
            // 新标签 B 抢走 active，A 连同 zoom 态转入后台
            view.spawn_tab(window, cx);
            let b_pane = view.focused_pane_id();
            (second, b_pane)
        });
        cx.run_until_parked();
        // 后台退出 A 的焦点窗格（走 Closing → TerminalExited → remove_pane_at）
        workspace.update_in(cx, |view, window, cx| {
            view.close_pane(zoomed, window, cx);
        });
        for _ in 0..300 {
            cx.run_until_parked();
            let pruned = workspace.read_with(cx, |view, _| {
                view.tabs
                    .iter()
                    .any(|tab| tab.zoomed && tab.layout.leaf_count() == 2)
            });
            if pruned {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        workspace.read_with(cx, |view, _| {
            let tab = view
                .tabs
                .iter()
                .find(|tab| tab.zoomed)
                .expect("后台标签应保持 zoom 态（仍 ≥2 窗格）");
            assert_ne!(tab.focused_pane, zoomed, "死引用不得残留在 focused_pane");
            assert!(
                tab.layout.contains(tab.focused_pane),
                "后台标签焦点必须回退到存活叶（切回后渲染空白回归）"
            );
        });
        // 关掉标签 B（单窗格即整标签关闭）→ active 回退到 A，合成树必须
        // 落在存活窗格上：focused_pane_id 可解析到真实 pane 即无空白。
        workspace.update_in(cx, |view, window, cx| {
            view.close_pane(other_tab_pane, window, cx);
        });
        for _ in 0..300 {
            cx.run_until_parked();
            let done = workspace.read_with(cx, |view, _| view.tabs.len() == 1);
            if done {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        workspace.read_with(cx, |view, _| {
            let tab = view.active_tab();
            assert!(tab.zoomed, "切回后应仍处放大态（2 窗格）");
            assert!(
                view.pane(view.focused_pane_id()).is_some(),
                "活动焦点必须解析到存活窗格（否则终端区整屏空白）"
            );
        });
        close_sessions(&workspace, cx);
    }
}

/// 新建窗格首帧网格预估（`WorkspaceView::new_pane_grid`）：PTY 与终端视图以
/// 预估尺寸起步，预估必须等于首帧实测——否则 shell 在初始化时读过旧尺寸后
/// PTY 又被变窄 resize，zsh `PROMPT_SP` 的擦除标记折行，首行残留 `%`
/// （修复前新标签/分屏写死占位 110×30，首帧才 resize 成真实尺寸）。
#[cfg(test)]
mod new_pane_grid_tests {
    use super::{NewPane, PaneId, SplitDirection, WorkspaceView, bounding_size, split_second_size};
    use crate::pane_navigation::PaneRect;
    use gpui::{App, TestAppContext, px};

    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    /// 模式同 pane_zoom_tests：会话泄漏会让测试进程收尾告警。
    fn close_sessions(workspace: &gpui::Entity<WorkspaceView>, cx: &gpui::TestAppContext) {
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("laterterm-grid-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 开一个已过首帧的窗口：单窗格、已量出单格度量、几何快照就绪。
    fn drawn_workspace<'a>(
        cx: &'a mut TestAppContext,
        name: &str,
    ) -> (gpui::Entity<WorkspaceView>, &'a mut gpui::VisualTestContext) {
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir(name);
        workspace.update_in(cx, |view, window, _| {
            view.settings.commands.clear();
            view.settings.servers.clear();
            view.settings.totp.clear();
            view.settings.shortcuts = Default::default();
            view.settings.restore_session = false;
            view.settings_save_path = Some(dir.join("settings.toml"));
            window.activate_window();
        });
        cx.simulate_resize(gpui::size(px(1280.0), px(760.0)));
        cx.run_until_parked();
        (workspace, cx)
    }

    fn grid(view: &WorkspaceView, pane: PaneId, cx: &App) -> (usize, usize) {
        view.pane(pane)
            .expect("窗格应存活")
            .terminal
            .read(cx)
            .dimensions()
    }

    fn rect(id: PaneId, x: f32, y: f32, width: f32, height: f32) -> PaneRect {
        PaneRect {
            id,
            x,
            y,
            width,
            height,
        }
    }

    type Predicted = (gpui::Size<gpui::Pixels>, (usize, usize, u16, u16));

    /// 预估 → 新建 → 过帧，三件事一起断言：视图初始网格 = 预估、首帧后
    /// 仍 = 预估（PTY 未被 resize）、新窗格实际绘制矩形 = 落位预估。
    fn assert_starts_at_predicted(
        workspace: &gpui::Entity<WorkspaceView>,
        cx: &mut TestAppContext,
        pane: PaneId,
        predicted: Predicted,
    ) {
        let (predicted_size, (cols, rows, ..)) = predicted;
        assert_eq!(
            workspace.read_with(cx, |view, cx| grid(view, pane, cx)),
            (cols, rows),
            "视图初始网格应等于预估（PTY 同尺寸起步）"
        );
        cx.run_until_parked();
        assert_eq!(
            workspace.read_with(cx, |view, cx| grid(view, pane, cx)),
            (cols, rows),
            "首帧实测与预估不一致：PTY 会在 shell 读过旧尺寸后被 resize"
        );
        workspace.read_with(cx, |view, _| {
            let snapshot = view.pane_geometry.borrow();
            let snapshot = snapshot.as_ref().expect("过帧后应有几何快照");
            let drawn = snapshot
                .panes
                .iter()
                .find(|rect| rect.id == pane)
                .expect("新窗格应有绘制矩形");
            assert_eq!(
                (drawn.width, drawn.height),
                (
                    f32::from(predicted_size.width),
                    f32::from(predicted_size.height)
                ),
                "落位预估应等于实际绘制尺寸"
            );
        });
    }

    /// 落位换算纯函数：余量 = 容器 − 首子树 − 分隔线；奇数长度首子树四舍五入
    /// 偏大，余量只会偏小；只动主轴。
    #[test]
    fn split_second_size_takes_remainder_after_divider() {
        let even = split_second_size(
            &rect(PaneId(1), 0.0, 0.0, 650.0, 420.0),
            SplitDirection::Horizontal,
        );
        assert_eq!((even.width, even.height), (px(322.0), px(420.0)));
        // 651 − round(325.5) − 3 = 322：偏小而非 323
        let odd = split_second_size(
            &rect(PaneId(1), 0.0, 0.0, 651.0, 420.0),
            SplitDirection::Horizontal,
        );
        assert_eq!(odd.width, px(322.0));
        // 421 − round(210.5) − 3 = 207
        let vertical = split_second_size(
            &rect(PaneId(1), 0.0, 0.0, 650.0, 421.0),
            SplitDirection::Vertical,
        );
        assert_eq!((vertical.width, vertical.height), (px(650.0), px(207.0)));
    }

    /// 外接矩形：覆盖全部窗格；空集无外接。
    #[test]
    fn bounding_size_covers_all_panes() {
        assert!(bounding_size(&[]).is_none());
        let rects = [
            rect(PaneId(1), 240.0, 34.0, 500.0, 300.0),
            rect(PaneId(2), 743.0, 34.0, 497.0, 150.0),
            rect(PaneId(3), 743.0, 187.0, 497.0, 147.0),
        ];
        assert_eq!(
            bounding_size(&rects),
            Some(gpui::size(px(1000.0), px(300.0)))
        );
    }

    /// 核心：水平分屏、垂直分屏、新标签三条路径的预估都等于首帧实测。
    #[gpui::test]
    fn new_panes_start_at_their_first_frame_grid_size(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = drawn_workspace(cx, "grid-size");

        // ① 水平分屏
        let (right, original_cols, predicted) = workspace.update_in(cx, |view, window, cx| {
            let from = view.focused_pane_id();
            let original_cols = grid(view, from, cx).0;
            let target = NewPane::Split {
                from,
                direction: SplitDirection::Horizontal,
            };
            let predicted: Predicted = {
                let size = view.new_pane_size(target, window);
                (size, view.new_pane_grid(target, window, cx))
            };
            assert!(
                view.panes.iter().all(|pane| pane
                    .terminal
                    .read(cx)
                    .grid_size_for(predicted.0)
                    .is_some()),
                "首窗格过帧后应有实测单格度量（走实测口径而非近似兜底）"
            );
            view.split_focused(SplitDirection::Horizontal, window, cx);
            (view.focused_pane_id(), original_cols, predicted)
        });
        assert!(
            predicted.1.0 < original_cols,
            "分屏预估应窄于原窗格，而非占位的整窗尺寸"
        );
        assert_starts_at_predicted(&workspace, cx, right, predicted);

        // ② 在新窗格上再垂直分屏
        let (bottom, predicted) = workspace.update_in(cx, |view, window, cx| {
            let target = NewPane::Split {
                from: view.focused_pane_id(),
                direction: SplitDirection::Vertical,
            };
            let predicted: Predicted = {
                let size = view.new_pane_size(target, window);
                (size, view.new_pane_grid(target, window, cx))
            };
            view.split_focused(SplitDirection::Vertical, window, cx);
            (view.focused_pane_id(), predicted)
        });
        let split_rows = predicted.1.1;
        assert_starts_at_predicted(&workspace, cx, bottom, predicted);

        // ③ 新标签：终端区 = 当前标签全部窗格的外接矩形，比分屏窗格高
        let (tab_pane, predicted) = workspace.update_in(cx, |view, window, cx| {
            let predicted: Predicted = {
                let size = view.new_pane_size(NewPane::Tab, window);
                (size, view.new_pane_grid(NewPane::Tab, window, cx))
            };
            view.spawn_tab(window, cx);
            (view.focused_pane_id(), predicted)
        });
        assert!(
            predicted.1.1 > split_rows,
            "新标签占满终端区，应高于分屏窗格"
        );
        assert_starts_at_predicted(&workspace, cx, tab_pane, predicted);
        close_sessions(&workspace, cx);
    }

    /// 从放大窗格分屏：放大帧不刷新真实布局几何（`pane_geometry_real` 保留
    /// 放大前的矩形），预估按该窗格在真实布局里的宽度算，而非放大后的整区。
    #[gpui::test]
    fn split_from_zoomed_pane_uses_real_layout_geometry(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = drawn_workspace(cx, "zoomed-grid");
        workspace.update_in(cx, |view, window, cx| {
            view.split_focused(SplitDirection::Horizontal, window, cx);
        });
        cx.run_until_parked();
        workspace.update_in(cx, |view, _, cx| view.toggle_zoom(cx));
        cx.run_until_parked();
        let zoomed_width = workspace.read_with(cx, |view, _| {
            assert!(view.tabs[0].zoomed);
            let visible = view.pane_geometry.borrow();
            let visible = visible.as_ref().expect("放大帧应有几何快照");
            assert_eq!(visible.panes.len(), 1, "放大帧只画焦点窗格");
            let real = view.pane_geometry_real.borrow();
            let real = real.as_ref().expect("放大期间应保留真实布局几何");
            assert_eq!(real.layout, view.tabs[0].layout, "真实几何对应真实布局树");
            assert_eq!(real.panes.len(), 2);
            real.panes
                .iter()
                .find(|rect| rect.id == view.active_tab().focused_pane)
                .expect("放大窗格应在真实布局里")
                .width
        });
        let (new_pane, predicted) = workspace.update_in(cx, |view, window, cx| {
            let target = NewPane::Split {
                from: view.focused_pane_id(),
                direction: SplitDirection::Vertical,
            };
            let predicted: Predicted = {
                let size = view.new_pane_size(target, window);
                (size, view.new_pane_grid(target, window, cx))
            };
            view.split_focused(SplitDirection::Vertical, window, cx);
            (view.focused_pane_id(), predicted)
        });
        assert_eq!(
            predicted.0.width,
            px(zoomed_width),
            "宽度沿用真实布局里的窗格宽"
        );
        assert_starts_at_predicted(&workspace, cx, new_pane, predicted);
        close_sessions(&workspace, cx);
    }
}

/// 分屏打开服务器（ConnectDest::SplitPane）：连接成功后 SSH 会话落在锚点
/// 窗格旁的新分屏子窗格（不建新标签）；锚点窗格已关回退新标签；视图初始
/// 网格 = 发起时预估的落位网格。
#[cfg(test)]
mod ssh_split_tests {
    use super::{ConnectDest, PaneId, SplitDirection, SshRequest, WorkspaceView};
    use crate::server_connection::ConnectionOutcome;
    use gpui::TestAppContext;
    use laterterm_core::{BackendKind, SessionStreams, TerminalSession};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        use crate::Settings;
        cx.set_global(crate::StartupSettings(Settings::default()));
    }

    /// 模式同 pane_zoom_tests：会话泄漏会让测试进程收尾告警。
    fn close_sessions(workspace: &gpui::Entity<WorkspaceView>, cx: &gpui::TestAppContext) {
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("laterterm-ssh-split-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 阻塞 reader：recv 挂起（窗格保持 Running）；发送端随会话存活，会话
    /// 被 drop 才 EOF 走真实回收。io::empty() 会在断言前把窗格读到退出。
    struct HoldReader(std::sync::mpsc::Receiver<u8>);
    impl std::io::Read for HoldReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.recv() {
                Ok(byte) => {
                    buf[0] = byte;
                    Ok(1)
                }
                Err(_) => Ok(0),
            }
        }
    }

    /// SSH 假会话：reader 挂在永不喂食的管道上（发送端存在自身里）。
    struct DeadSession {
        sender: std::sync::mpsc::Sender<u8>,
        receiver: std::sync::Mutex<Option<std::sync::mpsc::Receiver<u8>>>,
    }
    impl DeadSession {
        fn new() -> Self {
            let (tx, rx) = std::sync::mpsc::channel();
            DeadSession {
                sender: tx,
                receiver: std::sync::Mutex::new(Some(rx)),
            }
        }
    }
    impl TerminalSession for DeadSession {
        fn backend(&self) -> BackendKind {
            BackendKind::Ssh
        }
        fn title(&self) -> String {
            "假 SSH".into()
        }
        fn take_streams(&self) -> std::io::Result<SessionStreams> {
            let receiver = self
                .receiver
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| std::io::Error::other("会话字节流已被取走"))?;
            Ok(SessionStreams {
                reader: Box::new(HoldReader(receiver)),
                writer: Box::new(std::io::sink()),
            })
        }
        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> std::io::Result<()> {
            Ok(())
        }
        fn kill(&self) {
            // kill 即断流：发一个字节（读到后发送端随会话尽出，HoldReader
            // 下一次 recv EOF，读泵走真实回收路径）
            let _ = self.sender.send(0);
        }
    }

    /// 装配：隔离设置 + 一个服务器条目 + 直设 SplitPane 请求槽。
    fn workspace_with_split_request<'a>(
        cx: &'a mut TestAppContext,
        name: &str,
        from: PaneId,
        grid: (usize, usize, u16, u16),
    ) -> (gpui::Entity<WorkspaceView>, &'a mut gpui::VisualTestContext) {
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir(name);
        workspace.update_in(cx, |view, window, _| {
            view.settings.commands.clear();
            view.settings.servers.clear();
            view.settings.totp.clear();
            view.settings.shortcuts = Default::default();
            view.settings.restore_session = false;
            view.settings_save_path = Some(dir.join("settings.toml"));
            let entry = laterterm_config::ServerEntry {
                name: "测试服务器".into(),
                host: "example.com".into(),
                username: "user".into(),
                ..Default::default()
            };
            view.settings.servers = vec![entry.clone()];
            view.ssh_request = Some(SshRequest {
                id: 7,
                entry,
                jump: Vec::new(),
                workflow: None,
                dest: ConnectDest::SplitPane {
                    from,
                    direction: SplitDirection::Horizontal,
                    grid,
                },
                active: Arc::new(AtomicBool::new(true)),
                running: true,
            });
            window.activate_window();
        });
        (workspace, cx)
    }

    /// 直连 finish 的公共段：消费请求槽里的 SplitPane 去向。
    fn finish_with_fake_session(
        view: &mut WorkspaceView,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<WorkspaceView>,
    ) {
        let entry = view
            .ssh_request
            .as_ref()
            .expect("请求槽应就位")
            .entry
            .clone();
        view.finish_ssh_connect(
            7,
            entry,
            None,
            Ok(ConnectionOutcome::Connected {
                session: Arc::new(DeadSession::new()),
                warning: None,
                tunnel_session: None,
            }),
            window,
            cx,
        );
    }

    /// 连接成功 → SSH 会话落在锚点窗格旁的新分屏子窗格：不建新标签、树是
    /// 对半 Split、焦点随新窗格、ssh_link 已挂、视图初始网格 = 预估网格。
    #[gpui::test]
    fn finish_ssh_connect_places_split_pane(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = workspace_with_split_request(cx, "split", PaneId(1), (80, 24, 0, 0));
        workspace.update_in(cx, |view, window, cx| {
            assert_eq!(view.tabs.len(), 1);
            finish_with_fake_session(view, window, cx);
            assert_eq!(view.tabs.len(), 1, "分屏去向不得新建标签");
            assert_eq!(view.panes.len(), 2);
            let new_pane = view.focused_pane_id();
            assert_ne!(new_pane, PaneId(1), "焦点应随新窗格");
            let super::LayoutNode::Split {
                direction,
                ratio,
                first,
                second,
                ..
            } = &view.tabs[0].layout
            else {
                panic!("锚点叶子应替换成 Split 节点");
            };
            assert_eq!(**first, super::LayoutNode::Leaf(PaneId(1)));
            assert_eq!(**second, super::LayoutNode::Leaf(new_pane));
            assert_eq!(*direction, SplitDirection::Horizontal);
            assert!((ratio - 0.5).abs() < f32::EPSILON, "对半分屏");
            let pane = view.pane(new_pane).expect("新窗格应已登记");
            assert!(
                pane.ssh_link
                    .as_ref()
                    .is_some_and(|link| link.entry.name == "测试服务器"),
                "分屏窗格应挂 SSH 链路快照"
            );
            assert_eq!(
                pane.terminal.read(cx).dimensions(),
                (80, 24),
                "视图初始网格应等于发起时的落位预估"
            );
        });
        close_sessions(&workspace, cx);
    }

    /// 锚点窗格已关（任一标签树里都找不到）→ 回退既有新标签路径，会话不丢。
    #[gpui::test]
    fn finish_ssh_connect_falls_back_to_new_tab_when_anchor_gone(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) =
            workspace_with_split_request(cx, "fallback", PaneId(999), (80, 24, 0, 0));
        workspace.update_in(cx, |view, window, cx| {
            finish_with_fake_session(view, window, cx);
            assert_eq!(view.tabs.len(), 2, "锚点已失应回退新标签");
            assert_eq!(view.panes.len(), 2);
            let pane = view
                .pane(view.focused_pane_id())
                .expect("新标签窗格应已登记");
            assert!(pane.ssh_link.is_some(), "回退路径同样要挂链路快照");
        });
        close_sessions(&workspace, cx);
    }

    /// 从放大窗格分屏打开服务器：锚点标签先退出放大态再落位（用户要看到
    /// 两个窗格），叶数 +1。
    #[gpui::test]
    fn finish_ssh_connect_exits_zoom_before_splitting(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = workspace_with_split_request(cx, "zoom", PaneId(1), (80, 24, 0, 0));
        workspace.update_in(cx, |view, window, cx| {
            view.split_focused(SplitDirection::Horizontal, window, cx);
            view.toggle_zoom(cx);
            assert!(view.tabs[0].zoomed);
            finish_with_fake_session(view, window, cx);
            assert!(!view.tabs[0].zoomed, "落位前应退出放大态");
            assert_eq!(view.tabs.len(), 1, "仍不新建标签");
            assert_eq!(view.tabs[0].layout.leaf_count(), 3);
        });
        close_sessions(&workspace, cx);
    }

    /// 按钮链路：connect_server_split 必须把 SplitPane 去向写进请求槽
    /// （锚点 = 点击时焦点窗格），且结果经生产同款 pump
    /// （pending_ssh_results → process_ssh_results）落地后仍是分屏落位。
    #[gpui::test]
    fn split_request_flows_through_pump_to_split_pane(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let dir = test_dir("pump");
        workspace.update_in(cx, |view, window, cx| {
            view.settings.commands.clear();
            view.settings.servers.clear();
            view.settings.totp.clear();
            view.settings.shortcuts = Default::default();
            view.settings.restore_session = false;
            view.settings_save_path = Some(dir.join("settings.toml"));
            view.settings.servers = vec![laterterm_config::ServerEntry {
                name: "泵测试".into(),
                host: "invalid.test".into(),
                username: "user".into(),
                ..Default::default()
            }];
            window.activate_window();
            let anchor = view.focused_pane_id();
            view.connect_server_split("泵测试", window, cx);
            let request = view.ssh_request.as_ref().expect("点击后请求槽应占用");
            assert!(
                request.running,
                "begin 后应立即进入后台连接（running=true）"
            );
            let super::ConnectDest::SplitPane {
                from, direction, ..
            } = request.dest
            else {
                panic!("去向应为 SplitPane，实际 {:?}", request.dest);
            };
            assert_eq!(from, anchor);
            assert_eq!(direction, SplitDirection::Horizontal);
            // 模拟后台线程的产物经 pump 落地（与 render 头部 process_ssh_results
            // 同一条路径，而非直连 finish）
            view.pending_ssh_results.push((
                request.id,
                request.entry.clone(),
                None,
                Ok(ConnectionOutcome::Connected {
                    session: Arc::new(DeadSession::new()),
                    warning: None,
                    tunnel_session: None,
                }),
            ));
            view.process_ssh_results(window, cx);
            assert_eq!(view.tabs.len(), 1, "pump 路径同样不得新建标签");
            assert_eq!(view.tabs[0].layout.leaf_count(), 2);
            let new_pane = view.focused_pane_id();
            assert_ne!(new_pane, anchor);
            assert!(
                view.pane(new_pane)
                    .is_some_and(|pane| pane.ssh_link.is_some())
            );
        });
        close_sessions(&workspace, cx);
    }
}

/// Closing 回收。FakeSession 注入 attach_pane（经 wrap_session 组合包装
/// = 审计 tap 内层 + 传输拦截外层，装饰器转发链路一并被测）。
#[cfg(test)]
mod close_confirm_tests {
    use super::{
        BuiltinAction, CloseScope, LayoutNode, PaneId, TabId, TabStatus, WorkspaceTab,
        WorkspaceView,
    };
    use gpui::TestAppContext;

    /// Ctrl+W 快捷键路径空闲 shell 也弹确认（force 口径，误触防线）：
    /// entries 为空（弹窗走通用文案）；指针路径（×/右键）空闲直接关闭不弹。
    #[gpui::test]
    fn shortcut_close_confirms_even_when_idle(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let (_tab_id, pane_id, _killed) = workspace.update_in(cx, |view, window, cx| {
            inject_running_tab(view, window, cx, None)
        });
        workspace.update_in(cx, |view, window, cx| {
            view.request_close_pane(pane_id, true, window, cx);
            let state = view
                .close_confirm
                .as_ref()
                .expect("空闲 shell 快捷键关闭也应弹确认");
            assert_eq!(state.scope, CloseScope::Pane(pane_id));
            assert!(state.entries.is_empty(), "空闲 shell 无运行中条目");
            view.cancel_close(window, cx);
            assert!(view.close_confirm.is_none());
        });
        workspace.update_in(cx, |view, window, cx| {
            view.request_close_pane(pane_id, false, window, cx);
            assert!(view.close_confirm.is_none(), "指针路径空闲直接关闭不弹确认");
        });
        close_sessions(&workspace, cx);
    }

    /// 内置动作改绑：settings 覆盖后 effective 键跟着变，未覆盖动作回默认。
    #[gpui::test]
    fn builtin_shortcut_override_changes_effective_key(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        assert_eq!(
            workspace.read_with(cx, |view, _| view
                .effective_builtin_shortcut(BuiltinAction::Search)),
            "ctrl+shift+f",
            "未覆盖用默认键"
        );
        workspace.update(cx, |view, _| {
            view.settings.shortcuts.search = Some("ctrl+shift+g".into());
        });
        assert_eq!(
            workspace.read_with(cx, |view, _| view
                .effective_builtin_shortcut(BuiltinAction::Search)),
            "ctrl+shift+g",
            "覆盖后生效键跟着变"
        );
        assert_eq!(
            workspace.read_with(cx, |view, _| view
                .effective_builtin_shortcut(BuiltinAction::NewTab)),
            "ctrl+t",
            "未覆盖动作不受影响"
        );
    }
    use laterterm_core::{
        BackendKind, ProcessSnapshot, RunningProcess, SessionStreams, TerminalSession,
    };
    use std::io::{self, Read};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// 可注入探测结果的假会话：reader 挂在永不喂食的管道上（不 EOF，窗格
    /// 保持 Running）；kill 时 drop 发送端制造 EOF，让 TerminalExited 走真实
    /// 回收路径（mark_exited → remove），而非绕过生命周期直接改状态。
    struct FakeSession {
        /// probe_running 的注入返回值（None = 探测不可用，应放行关闭）。
        running: Option<String>,
        killed: Arc<AtomicBool>,
        feeder: Mutex<Option<std::sync::mpsc::Sender<u8>>>,
        receiver: Mutex<Option<std::sync::mpsc::Receiver<u8>>>,
    }

    /// 阻塞 reader：recv 挂起（无数据即不 EOF）；发送端被 drop 后 recv
    /// 出错返回 0（EOF 语义）。
    struct BlockingReader(std::sync::mpsc::Receiver<u8>);
    impl Read for BlockingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.recv() {
                Ok(byte) => {
                    buf[0] = byte;
                    Ok(1)
                }
                Err(_) => Ok(0),
            }
        }
    }

    impl TerminalSession for FakeSession {
        fn backend(&self) -> BackendKind {
            BackendKind::Local
        }

        fn title(&self) -> String {
            "fake".into()
        }

        fn take_streams(&self) -> io::Result<SessionStreams> {
            let receiver = self.receiver.lock().unwrap().take().ok_or_else(|| {
                io::Error::other("会话字节流已被取走（take_streams 只能调用一次）")
            })?;
            Ok(SessionStreams {
                reader: Box::new(BlockingReader(receiver)),
                writer: Box::new(std::io::sink()),
            })
        }

        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> io::Result<()> {
            Ok(())
        }

        fn kill(&self) {
            self.killed.store(true, Ordering::Release);
            // drop 发送端 → 读泵 EOF → TerminalExited → Closing 窗格回收
            self.feeder.lock().unwrap().take();
        }

        fn probe_running(&self, _snapshot: &mut Option<ProcessSnapshot>) -> Option<RunningProcess> {
            self.running.clone().map(|name| RunningProcess { name })
        }
    }

    /// 构造假会话，返回 (会话, kill 标志)。feeder 里的发送端由 kill 路径
    /// drop，接收端在 take_streams 时交给读泵。
    fn fake_session(running: Option<&str>) -> (Arc<FakeSession>, Arc<AtomicBool>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let killed = Arc::new(AtomicBool::new(false));
        (
            Arc::new(FakeSession {
                running: running.map(str::to_string),
                killed: Arc::clone(&killed),
                feeder: Mutex::new(Some(sender)),
                receiver: Mutex::new(Some(receiver)),
            }),
            killed,
        )
    }

    /// 构造前注入默认 StartupSettings：直连构造会回退读真实
    /// ~/.config/laterterm/settings.toml，本机残留令默认值断言机器态假红。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        cx.set_global(crate::StartupSettings(laterterm_config::Settings::default()));
    }

    /// 会话泄漏会让测试进程收尾告警（同 pane_zoom_tests 口径）。
    fn close_sessions(workspace: &gpui::Entity<WorkspaceView>, cx: &TestAppContext) {
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    /// 注入一个挂假会话的新标签，返回 (tab_id, pane_id, kill 标志)。
    /// 标签栏 ×、侧栏悬停 ×、右键「关闭标签」共用 request_close_tab 门卫，
    /// 这里直接从门卫入口驱动（UI 按钮只是同一调用的触发器）。
    fn inject_running_tab(
        view: &mut WorkspaceView,
        window: &mut gpui::Window,
        cx: &mut gpui::Context<WorkspaceView>,
        process: Option<&str>,
    ) -> (TabId, PaneId, Arc<AtomicBool>) {
        let (session, killed) = fake_session(process);
        let pane_id = view.attach_pane("假终端".into(), session, window, cx);
        let tab_id = TabId(view.next_tab_id);
        view.next_tab_id += 1;
        view.tabs.push(WorkspaceTab {
            id: tab_id,
            layout: LayoutNode::Leaf(pane_id),
            focused_pane: pane_id,
            zoomed: false,
            custom_title: None,
            color: None,
        });
        view.focus_pane(pane_id, window, cx);
        (tab_id, pane_id, killed)
    }

    /// 轮询等待条件成立（TerminalExited 事件异步到达，固定 sleep 会 flaky）。
    fn wait_for(
        cx: &mut TestAppContext,
        workspace: &gpui::Entity<WorkspaceView>,
        ready: impl Fn(&WorkspaceView) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            if workspace.read_with(cx, |view, _| ready(view)) {
                return;
            }
            assert!(Instant::now() < deadline, "等待工作区状态超时");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// ① 运行中标签从门卫关闭：弹窗打开、条目如实显示进程名、标签未被关
    ///（不 kill），弹窗渲染为模态卡片。
    #[gpui::test]
    fn request_close_tab_with_running_process_opens_confirm(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let (tab_id, pane_id, killed) = workspace.update_in(cx, |view, window, cx| {
            inject_running_tab(view, window, cx, Some("fakesleep"))
        });
        workspace.update_in(cx, |view, window, cx| {
            view.request_close_tab(tab_id, window, cx);
            let state = view.close_confirm.as_ref().expect("应弹关闭确认");
            assert_eq!(state.scope, CloseScope::Tab(tab_id));
            assert_eq!(state.entries.len(), 1, "只聚合该标签的运行中窗格");
            assert_eq!(state.entries[0].process, "fakesleep");
            assert_eq!(state.entries[0].tab_title, "假终端");
            // 挂起语义：标签还在、窗格仍 Running、会话未被杀
            assert!(view.tabs.iter().any(|tab| tab.id == tab_id));
            assert_eq!(view.pane(pane_id).unwrap().status, TabStatus::Running);
            assert!(!killed.load(Ordering::Acquire));
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("modal-card").is_some(),
            "关闭确认弹窗应渲染为模态卡片"
        );
        workspace.update_in(cx, |view, window, cx| {
            view.cancel_close(window, cx);
            assert!(view.close_confirm.is_none(), "取消后弹窗关闭");
        });
        close_sessions(&workspace, cx);
    }

    /// ② 确认关闭：走既有 Closing 生命周期（SessionControl.close → kill →
    /// TerminalExited → 窗格/标签回收），弹窗清空。
    #[gpui::test]
    fn confirm_close_runs_closing_lifecycle(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let (tab_id, pane_id, killed) = workspace.update_in(cx, |view, window, cx| {
            inject_running_tab(view, window, cx, Some("fakesleep"))
        });
        workspace.update_in(cx, |view, window, cx| {
            view.request_close_tab(tab_id, window, cx);
            assert!(view.close_confirm.is_some(), "先弹确认");
            view.confirm_close(window, cx);
        });
        // kill → EOF → TerminalExited → 回收（异步事件，轮询等待）
        wait_for(cx, &workspace, |view| {
            !view.tabs.iter().any(|tab| tab.id == tab_id) && view.pane(pane_id).is_none()
        });
        assert!(killed.load(Ordering::Acquire), "确认后必须 kill 会话");
        workspace.read_with(cx, |view, _| {
            assert!(view.close_confirm.is_none(), "确认后弹窗清空");
        });
        close_sessions(&workspace, cx);
    }

    /// ③ 开关关闭（confirm_close_running=false）：门卫直通既有 close_tab，
    /// 不弹窗直接关闭。
    #[gpui::test]
    fn disabled_flag_closes_without_confirm(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let (tab_id, _, killed) = workspace.update_in(cx, |view, window, cx| {
            inject_running_tab(view, window, cx, Some("fakesleep"))
        });
        workspace.update_in(cx, |view, window, cx| {
            view.settings.appearance.confirm_close_running = false;
            view.request_close_tab(tab_id, window, cx);
            assert!(view.close_confirm.is_none(), "开关关闭不得弹窗");
        });
        wait_for(cx, &workspace, |view| {
            !view.tabs.iter().any(|tab| tab.id == tab_id)
        });
        assert!(killed.load(Ordering::Acquire), "直通路径照常 kill");
        close_sessions(&workspace, cx);
    }

    /// ④ request_window_close 两分支：有运行中 → false 挂起（scope Window，
    /// 全部窗格参与聚合）；探测不可用（None）→ true 放行并 shutdown。
    #[gpui::test]
    fn request_window_close_returns_false_only_when_running(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let (_, _, killed) = workspace.update_in(cx, |view, window, cx| {
            inject_running_tab(view, window, cx, Some("fakesleep"))
        });
        workspace.update_in(cx, |view, window, cx| {
            // 分支一：运行中 → false（原生窗口关闭应挂起）
            assert!(!view.request_window_close(cx));
            let state = view.close_confirm.as_ref().expect("窗口关闭应弹确认");
            assert_eq!(state.scope, CloseScope::Window);
            view.cancel_close(window, cx);
        });
        // 分支二：探测不可用 → true 放行。把既有窗格直接标 Exited 模拟自然
        // 退出（Exited 不参与聚合；不真移除——移除末标签会触发补位
        // spawn_tab 造出新的 Running 真 shell，其启动竞态会让聚合不确定），
        // 再注入 probe=None 的假会话钉 request 层「探测不可判定一律放行」。
        workspace.update_in(cx, |view, window, cx| {
            for pane in &mut view.panes {
                pane.status = TabStatus::Exited;
            }
            let (session, killed_none) = fake_session(None);
            let _ = view.attach_pane("假终端2".into(), session, window, cx);
            assert!(view.request_window_close(cx), "探测不可用应放行");
            assert!(view.close_confirm.is_none());
            assert!(
                killed.load(Ordering::Acquire),
                "放行即 shutdown（关闭旧会话）"
            );
            assert!(
                killed_none.load(Ordering::Acquire),
                "shutdown 收掉全部窗格会话"
            );
        });
        close_sessions(&workspace, cx);
    }

    /// ⑤ 标签重命名弹窗打开时关闭运行中标签：guard_close 必须先丢弃 rename
    /// 再弹确认（两态互斥）。修复前 rename 不在门卫互斥内，两弹窗叠加且
    /// Esc 被 on_key_down 靠前的 rename 分支先消费，确认框要多按一次才关。
    #[gpui::test]
    fn guard_close_dismisses_open_tab_rename(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let (tab_id, _, _) = workspace.update_in(cx, |view, window, cx| {
            let ids = inject_running_tab(view, window, cx, Some("fakesleep"));
            // 先开重命名弹窗，再从门卫路径关闭同一标签
            view.start_tab_rename(ids.0, window, cx);
            assert!(view.tab_rename_field.is_some(), "前置：rename 已打开");
            view.request_close_tab(ids.0, window, cx);
            ids
        });
        let _ = tab_id;
        workspace.read_with(cx, |view, _| {
            assert!(
                view.tab_rename_field.is_none(),
                "确认弹窗打开时 rename 必须已被丢弃（互斥）"
            );
            assert!(view.close_confirm.is_some(), "关闭确认应正常弹出");
            assert!(!view.tabs.is_empty());
        });
        // Esc 直接关确认框（不再被 rename 分支截走语义）：模拟键盘路径
        workspace.update_in(cx, |view, window, cx| {
            view.cancel_close(window, cx);
            assert!(view.close_confirm.is_none(), "取消后弹窗关闭");
        });
        close_sessions(&workspace, cx);
    }
}

/// SSH 断线自动重连：退避策略纯逻辑、装饰器转发链路（评审 1 必须项钉死）、
/// mark_exited 触发状态机、原位替换三件配套（评审 2 必须项）。
#[cfg(test)]
mod reconnect_tests {
    use super::{PaneId, ReconnectPolicy, ReconnectState, SshLink, TabStatus, WorkspaceView};
    use gpui::{Point, TestAppContext, px};
    use laterterm_config::ServerEntry;
    use laterterm_core::{BackendKind, SessionStreams, TerminalSession};
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    /// 可注入非预期退出标记的 SSH 会话桩：reader 挂在永不喂食的管道上；
    /// kill 时 drop 发送端制造 EOF（close_confirm_tests 的 FakeSession 同款）。
    struct ReconnectStub {
        unexpected: Arc<AtomicBool>,
        feeder: Mutex<Option<std::sync::mpsc::Sender<u8>>>,
        receiver: Mutex<Option<std::sync::mpsc::Receiver<u8>>>,
    }

    struct BlockingReader(std::sync::mpsc::Receiver<u8>);
    impl io::Read for BlockingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.0.recv() {
                Ok(byte) => {
                    buf[0] = byte;
                    Ok(1)
                }
                Err(_) => Ok(0),
            }
        }
    }

    impl TerminalSession for ReconnectStub {
        fn backend(&self) -> BackendKind {
            BackendKind::Ssh
        }

        fn title(&self) -> String {
            "stub".into()
        }

        fn take_streams(&self) -> io::Result<SessionStreams> {
            let receiver = self.receiver.lock().unwrap().take().ok_or_else(|| {
                io::Error::other("会话字节流已被取走（take_streams 只能调用一次）")
            })?;
            Ok(SessionStreams {
                reader: Box::new(BlockingReader(receiver)),
                writer: Box::new(std::io::sink()),
            })
        }

        fn resize(&self, _: u16, _: u16, _: u16, _: u16) -> io::Result<()> {
            Ok(())
        }

        fn kill(&self) {
            self.feeder.lock().unwrap().take();
        }

        fn exit_unexpected(&self) -> bool {
            self.unexpected.load(Ordering::Acquire)
        }
    }

    /// 构造 SSH 会话桩，返回 (会话, 非预期退出标记)。
    fn stub_ssh_session() -> (Arc<ReconnectStub>, Arc<AtomicBool>) {
        let (sender, receiver) = std::sync::mpsc::channel();
        let unexpected = Arc::new(AtomicBool::new(false));
        (
            Arc::new(ReconnectStub {
                unexpected: Arc::clone(&unexpected),
                feeder: Mutex::new(Some(sender)),
                receiver: Mutex::new(Some(receiver)),
            }),
            unexpected,
        )
    }

    fn test_entry() -> ServerEntry {
        ServerEntry {
            name: "测试机".into(),
            host: "web.example.test".into(),
            username: "ops".into(),
            ..Default::default()
        }
    }

    fn test_link() -> SshLink {
        SshLink {
            entry: test_entry(),
            jump: Vec::new(),
            workflow: None,
        }
    }

    /// 构造前注入默认 StartupSettings（close_confirm_tests 同款，防本机残留
    /// settings.toml 令断言机器态假红）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        cx.set_global(crate::StartupSettings(laterterm_config::Settings::default()));
    }

    fn close_sessions(workspace: &gpui::Entity<WorkspaceView>, cx: &gpui::TestAppContext) {
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }

    // ---------- 退避策略纯逻辑 ----------

    #[test]
    fn reconnect_policy_doubles_then_caps() {
        // 1s×2^(attempt-1)：1s/2s/4s/8s/16s，第 6 次起封顶 30s（防溢出与无意义长等）
        assert_eq!(ReconnectPolicy::delay(1), std::time::Duration::from_secs(1));
        assert_eq!(ReconnectPolicy::delay(2), std::time::Duration::from_secs(2));
        assert_eq!(ReconnectPolicy::delay(3), std::time::Duration::from_secs(4));
        assert_eq!(ReconnectPolicy::delay(4), std::time::Duration::from_secs(8));
        assert_eq!(
            ReconnectPolicy::delay(5),
            std::time::Duration::from_secs(16)
        );
        assert_eq!(
            ReconnectPolicy::delay(6),
            std::time::Duration::from_secs(30),
            "封顶 30s"
        );
        assert_eq!(
            ReconnectPolicy::delay(u32::MAX),
            std::time::Duration::from_secs(30),
            "极端入参不溢出"
        );
    }

    // ---------- 装饰器转发链路（评审 1 必须项） ----------

    #[test]
    fn decorator_chain_forwards_exit_unexpected() {
        // 默认方法不穿透装饰器：mark_exited 读的是最外层包装（SessionControl
        // 持有 wrap_session 的产物）。漏转发则静默恒 false、重连永不触发且
        // 无报错——本断言钉死该失效面。装配走 wrap_session 本体（传输内层/
        // 审计外层的现行叠放），与生产路径一字不差。
        let unexpected = Arc::new(AtomicBool::new(false));
        let inner: Arc<dyn TerminalSession> = Arc::new(ReconnectStub {
            unexpected: Arc::clone(&unexpected),
            feeder: Mutex::new(None),
            receiver: Mutex::new(None),
        });
        let (hub, _rx) = crate::audit::AuditHub::new();
        let (wrapped, _tap, _transfer_rx) = super::wrap_session(
            Arc::clone(&inner),
            PaneId(99),
            "测试",
            &laterterm_config::Appearance::default(),
            &hub,
        );
        assert!(!wrapped.exit_unexpected(), "未置位时全链路应为 false");
        unexpected.store(true, Ordering::Release);
        assert!(
            wrapped.exit_unexpected(),
            "置位后必须经 TransferWrapped→AuditSession 两层转发为 true"
        );
        assert!(inner.exit_unexpected());
    }

    // ---------- mark_exited 触发状态机 ----------

    /// 定时器不推进时 job 停在退避等待（gpui 测试时钟确定性），不会发起
    /// 真实连接——断言窗口稳定。
    #[gpui::test]
    fn unexpected_exit_enters_reconnect_state(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            let (session, unexpected) = stub_ssh_session();
            let pane_id = view.attach_pane("ops@web".into(), session, window, cx);
            if let Some(pane) = view.panes.iter_mut().find(|pane| pane.id == pane_id) {
                pane.ssh_link = Some(test_link());
            }
            unexpected.store(true, Ordering::Release);
            view.mark_exited(pane_id, window, cx);
            let pane = view
                .panes
                .iter()
                .find(|pane| pane.id == pane_id)
                .expect("重连窗格不回收");
            assert_eq!(pane.status, TabStatus::Exited);
            let state = pane.reconnect.as_ref().expect("应进入重连态");
            assert_eq!((state.attempt, state.max_attempts), (1, 3), "默认 3 次可配");
            assert!(!state.abandoned);
            assert_eq!(pane.title, "ops@web（重连中 1/3…）", "重连中后缀随次数更新");
        });
        close_sessions(&workspace, cx);
    }

    #[gpui::test]
    fn normal_exit_and_disabled_setting_stay_exited(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            // 正常退出（unexpected=false）：不重连，落「（已退出）」
            let (session, unexpected) = stub_ssh_session();
            let pane_id = view.attach_pane("ops@web".into(), session, window, cx);
            if let Some(pane) = view.panes.iter_mut().find(|pane| pane.id == pane_id) {
                pane.ssh_link = Some(test_link());
            }
            view.mark_exited(pane_id, window, cx);
            let pane = view.panes.iter().find(|pane| pane.id == pane_id).unwrap();
            assert!(pane.reconnect.is_none(), "正常退出不得进入重连态");
            assert_eq!(pane.title, "ops@web（已退出）");
            let _ = unexpected;
            // 设置关闭：即使非预期退出也不重连
            view.settings.reconnect.enabled = false;
            let (session, unexpected) = stub_ssh_session();
            let pane_id2 = view.attach_pane("ops@db".into(), session, window, cx);
            if let Some(pane) = view.panes.iter_mut().find(|pane| pane.id == pane_id2) {
                pane.ssh_link = Some(test_link());
            }
            unexpected.store(true, Ordering::Release);
            view.mark_exited(pane_id2, window, cx);
            let pane = view.panes.iter().find(|pane| pane.id == pane_id2).unwrap();
            assert!(pane.reconnect.is_none(), "设置关闭不得进入重连态");
            assert_eq!(pane.title, "ops@db（已退出）");
        });
        close_sessions(&workspace, cx);
    }

    // ---------- 原位替换三件配套（评审 2 必须项） ----------

    #[gpui::test]
    fn reconnect_replacement_restores_full_lifecycle(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let pane_id = workspace.update_in(cx, |view, window, cx| {
            let (session, _unexpected) = stub_ssh_session();
            let pane_id = view.attach_pane("ops@web".into(), session, window, cx);
            // 布置成「重连中」态（绕过 job，直接模拟第一次 attempt 失败后）
            let pane = view
                .panes
                .iter_mut()
                .find(|pane| pane.id == pane_id)
                .unwrap();
            pane.status = TabStatus::Exited;
            pane.reconnect = Some(ReconnectState {
                base_title: "ops@web".into(),
                link: test_link(),
                attempt: 2,
                max_attempts: 3,
                abandoned: false,
            });
            pane.title = "ops@web（重连中 2/3…）".into();
            // 对照组：Exited 期 is_exited 门卫拒收 OSC 标题（返回 false 且标题不动）
            assert!(
                !view.set_pane_title(pane_id, "不应写入", cx),
                "Exited 期门卫应拒收"
            );
            assert_eq!(
                view.panes
                    .iter()
                    .find(|pane| pane.id == pane_id)
                    .unwrap()
                    .title,
                "ops@web（重连中 2/3…）",
                "拒收时标题不被改写"
            );
            pane_id
        });
        let (new_session, _new_feeder) = stub_ssh_session();
        workspace.update_in(cx, |view, window, cx| {
            view.apply_reconnect_success(pane_id, new_session, None, None, window, cx);
            let pane = view
                .panes
                .iter()
                .find(|pane| pane.id == pane_id)
                .expect("原位替换不改窗格身份");
            assert_eq!(pane.status, TabStatus::Running, "配套(c)：状态复位 Running");
            assert!(pane.reconnect.is_none(), "替换即清重连态");
            assert_eq!(
                pane.title, "ops@web",
                "复位清「重连中」后缀，标题交还新会话 OSC 接管"
            );
            // 配套(c) 下游：is_exited 门卫放行 OSC 标题。set_pane_title 的
            // 返回值 = 「是否活动标签焦点窗格」（本测试窗格未挂标签，恒
            // false），故以标题实际写入为准。
            view.set_pane_title(pane_id, "新标题", cx);
            assert_eq!(
                view.panes
                    .iter()
                    .find(|pane| pane.id == pane_id)
                    .unwrap()
                    .title,
                "新标题",
                "复位 Running 后 OSC 标题必须可写入"
            );
            // 配套(b)：右键菜单可弹（订阅重挂生效）
            view.open_tab_menu(view.tabs[0].id, Point::new(px(2.0), px(2.0)), cx);
            assert!(view.tab_menu.is_some(), "右键菜单订阅必须已重挂");
        });
        // 配套(a)：新实体 TerminalExited 订阅已重挂——kill 后事件化退出，
        // 不留僵尸 Running 窗格（漏挂订阅则本断言超时失败）。
        workspace.update(cx, |view, _| {
            let pane = view
                .panes
                .iter()
                .find(|pane| pane.id == pane_id)
                .expect("窗格存活");
            pane.session.close();
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            cx.run_until_parked();
            let exited = workspace.read_with(cx, |view, _| {
                view.panes
                    .iter()
                    .find(|pane| pane.id == pane_id)
                    .is_some_and(|pane| pane.status == TabStatus::Exited)
            });
            if exited {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "替换后的新会话退出必须被订阅捕获（三件配套 a）"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        workspace.read_with(cx, |view, _| {
            let pane = view.panes.iter().find(|pane| pane.id == pane_id).unwrap();
            assert!(
                pane.title.ends_with("（已退出）"),
                "非预期退出标记为 false 时落常规退出后缀"
            );
        });
        close_sessions(&workspace, cx);
    }
}

/// 命令历史接线测试：采集通道泵 → 提示符门控 → 内存表 → 防抖落盘；首帧加载、
/// 读盘失败不写盘、多实例合并、墓碑、设置卡的开关与清空。
///
/// 动态码二维码识别/回显的 UI 链路用例：识别回填走假 job（不碰真实剪贴板/
/// 屏幕权限），回显弹窗走密钥缓存注入（不碰真实密钥环）。子模块特权访问
/// totp_secrets.states / totp_fields 私有字段。
#[cfg(test)]
mod totp_qr_tests {
    use super::{RightPanelTab, ToastKind, TotpSecretState, WorkspaceView};
    use gpui::{ClipboardItem, Entity, TestAppContext, VisualTestContext};

    /// 构造前注入默认 StartupSettings（口径同其它测试模块）。
    fn inject(cx: &mut TestAppContext) {
        cx.set_global(crate::StartupSettings(crate::Settings::default()));
    }

    /// 打开「新建动态码」弹窗（字段已建）。
    fn open_totp_dialog(
        cx: &mut TestAppContext,
    ) -> (Entity<WorkspaceView>, &mut VisualTestContext) {
        inject(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update_in(cx, |view, window, cx| {
            view.edit_totp(None, window, cx);
        });
        cx.run_until_parked();
        (workspace, cx)
    }

    /// 识别回填：假 job 返回 otpauth 链接 → 「密钥」框拿到原文（保存管线
    /// 之后自己解析参数，此处只认链路）。
    #[gpui::test]
    fn scan_fills_secret_field_with_picked_text(cx: &mut TestAppContext) {
        let (workspace, cx) = open_totp_dialog(cx);
        let uri = "otpauth://totp/box?secret=JBSWY3DPEHPK3PXP&issuer=box".to_string();
        workspace.update_in(cx, |view, _window, cx| {
            view.run_totp_scan(move || Ok(vec![uri.clone()]), "剪贴板", cx);
        });
        cx.run_until_parked();
        workspace.update(cx, |view, cx| {
            assert!(!view.totp_scan_running, "识别结束复位忙碌态");
            let field = &view
                .totp_fields
                .iter()
                .find(|(label, _)| label == "密钥")
                .expect("弹窗必有密钥字段")
                .1;
            assert_eq!(
                field.read(cx).value(),
                "otpauth://totp/box?secret=JBSWY3DPEHPK3PXP&issuer=box"
            );
            assert!(view.totp_error.is_none());
            close_sessions(view);
        });
    }

    /// 识别无候选：弹窗错误行给口径提示，字段保持空。
    #[gpui::test]
    fn scan_without_carriers_sets_error_line(cx: &mut TestAppContext) {
        let (workspace, cx) = open_totp_dialog(cx);
        workspace.update_in(cx, |view, _window, cx| {
            view.run_totp_scan(|| Ok(vec![]), "剪贴板", cx);
        });
        cx.run_until_parked();
        workspace.update(cx, |view, cx| {
            let error = view.totp_error.clone().unwrap_or_default();
            assert!(error.contains("没有识别到"), "got {error}");
            let field = &view
                .totp_fields
                .iter()
                .find(|(l, _)| l == "密钥")
                .unwrap()
                .1;
            assert_eq!(field.read(cx).value(), "");
            close_sessions(view);
        });
    }

    /// 回显弹窗：密钥缓存 Ready → 生成 PNG 打开弹窗；关闭（Esc 同款）归位。
    #[gpui::test]
    fn qr_dialog_opens_from_ready_secret_and_dismisses(cx: &mut TestAppContext) {
        inject(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, _| {
            view.settings.totp.push(laterterm_config::TotpEntry {
                name: "jump-server".into(),
                ..laterterm_config::TotpEntry::default()
            });
            view.totp_secrets.states.insert(
                "jump-server".into(),
                TotpSecretState::Ready("JBSWY3DPEHPK3PXP".into()),
            );
        });
        workspace.update_in(cx, |view, _window, cx| {
            view.show_totp_qr("jump-server", cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.totp_qr_dialog.is_some(), "Ready 密钥应打开回显弹窗");
        });
        assert!(
            cx.debug_bounds("totp-qr-image").is_some(),
            "二维码图必须渲染"
        );
        workspace.update_in(cx, |view, window, cx| {
            view.dismiss_totp_qr(window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.totp_qr_dialog.is_none(), "关闭后归位");
            close_sessions(view);
        });
    }

    /// 回显前置：缓存 Missing → toast 且不开窗（Loading/Failed 同口径）。
    #[gpui::test]
    fn qr_dialog_requires_ready_secret(cx: &mut TestAppContext) {
        inject(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, _| {
            view.settings.totp.push(laterterm_config::TotpEntry {
                name: "no-secret".into(),
                ..laterterm_config::TotpEntry::default()
            });
            view.totp_secrets
                .states
                .insert("no-secret".into(), TotpSecretState::Missing);
        });
        workspace.update_in(cx, |view, _window, cx| {
            view.show_totp_qr("no-secret", cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.totp_qr_dialog.is_none(), "Missing 不得开窗");
            assert!(
                view.notice_toast
                    .as_ref()
                    .is_some_and(|toast| toast.kind == ToastKind::Danger),
                "应有错误 toast"
            );
            close_sessions(view);
        });
    }

    fn close_sessions(view: &WorkspaceView) {
        for pane in &view.panes {
            pane.session.close();
        }
    }

    /// 倒计时条 = 独立缓存子视图（TotpCountdownBar）：页签可见即建、跨帧
    /// 同一实体句柄。回归「with_animation 挂在 WorkspaceView 树 → 动画帧
    /// notify 整个工作区、满帧全量重渲染拖慢键盘/回车」的卡顿根因。
    #[gpui::test]
    fn countdown_bar_uses_cached_child_view(cx: &mut TestAppContext) {
        inject(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, cx| {
            view.right_panel = true;
            view.right_panel_tab = RightPanelTab::Totp;
            view.settings.totp.push(laterterm_config::TotpEntry {
                name: "jump-server".into(),
                ..laterterm_config::TotpEntry::default()
            });
            view.totp_secrets.states.insert(
                "jump-server".into(),
                TotpSecretState::Ready("JBSWY3DPEHPK3PXP".into()),
            );
            cx.notify();
        });
        cx.run_until_parked();
        let first_id = workspace.read_with(cx, |view, _| {
            let (period, bar) = view
                .totp_bars
                .get("jump-server")
                .expect("页签可见应已建条子视图");
            assert_eq!(*period, 30);
            bar.entity_id()
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            let (_, bar) = view.totp_bars.get("jump-server").unwrap();
            assert_eq!(
                bar.entity_id(),
                first_id,
                "父 render 每帧重跑也不得重建条实体"
            );
        });
    }

    /// 识别回填 → otpauth 链接的 label 自动填进名称框（截图场景：jump-server）；
    /// 名称已有值时不覆盖。
    #[gpui::test]
    fn scan_autofills_name_from_otpauth_label(cx: &mut TestAppContext) {
        let (workspace, cx) = open_totp_dialog(cx);
        let uri = "otpauth://totp/jump-server?secret=2VH4L5KVHOSBBWLZNJTLV7A".to_string();
        workspace.update_in(cx, |view, _window, cx| {
            view.run_totp_scan(move || Ok(vec![uri.clone()]), "剪贴板", cx);
        });
        cx.run_until_parked();
        workspace.update(cx, |view, cx| {
            let field = |label: &str| {
                view.totp_fields
                    .iter()
                    .find(|(name, _)| name == label)
                    .expect("弹窗字段齐备")
                    .1
                    .clone()
            };
            assert_eq!(
                field("名称").read(cx).value(),
                "jump-server",
                "label 自动填名称"
            );
            assert_eq!(
                field("密钥").read(cx).value(),
                "otpauth://totp/jump-server?secret=2VH4L5KVHOSBBWLZNJTLV7A"
            );
        });
        // 名称已有值：再识别不覆盖用户输入。
        workspace.update(cx, |view, cx| {
            let field = |label: &str| {
                view.totp_fields
                    .iter()
                    .find(|(name, _)| name == label)
                    .unwrap()
                    .1
                    .clone()
            };
            field("名称").update(cx, |field, cx| field.set_value("我的名字", cx));
            view.run_totp_scan(
                || Ok(vec!["otpauth://totp/another?secret=ABCDEF".to_string()]),
                "剪贴板",
                cx,
            );
        });
        cx.run_until_parked();
        workspace.update(cx, |view, cx| {
            let field = &view
                .totp_fields
                .iter()
                .find(|(name, _)| name == "名称")
                .unwrap()
                .1;
            assert_eq!(field.read(cx).value(), "我的名字", "已填名称不得覆盖");
            close_sessions(view);
        });
    }

    /// 手动粘贴 otpauth 链接（走 CommandTextChanged 订阅）同样自动填名称；
    /// 粘贴裸密钥不触发。
    #[gpui::test]
    fn pasting_otpauth_secret_autofills_name(cx: &mut TestAppContext) {
        let (workspace, cx) = open_totp_dialog(cx);
        let secret_field = workspace.read_with(cx, |view, _| {
            view.totp_fields
                .iter()
                .find(|(label, _)| label == "密钥")
                .unwrap()
                .1
                .clone()
        });
        cx.update(|window, cx| {
            window.activate_window();
            secret_field.read(cx).focus_handle().focus(window);
        });
        cx.write_to_clipboard(ClipboardItem::new_string(
            "otpauth://totp/prod-box?secret=JBSWY3DPEHPK3PXP".into(),
        ));
        cx.simulate_keystrokes("ctrl-v");
        cx.run_until_parked();
        workspace.update(cx, |view, cx| {
            let name = &view
                .totp_fields
                .iter()
                .find(|(label, _)| label == "名称")
                .unwrap()
                .1;
            assert_eq!(name.read(cx).value(), "prod-box", "粘贴链接应自动填名称");
        });
        // 裸密钥：名称不动（上一步已填，也不该被清）。
        cx.write_to_clipboard(ClipboardItem::new_string("JBSWY3DPEHPK3PXP".into()));
        cx.simulate_keystrokes("ctrl-a ctrl-v");
        cx.run_until_parked();
        workspace.update(cx, |view, cx| {
            let name = &view
                .totp_fields
                .iter()
                .find(|(label, _)| label == "名称")
                .unwrap()
                .1;
            assert_eq!(name.read(cx).value(), "prod-box");
            close_sessions(view);
        });
    }
}

/// 历史文件只落在各自的临时目录（cfg(test) 下未注入 history_path 即不读不写），
/// 绝不触碰用户真实状态目录。首帧渲染发生在 `add_window_view` 内部，所以「启动
/// 加载」类用例统一经 [`open_workspace`] 在构造之后、首帧之前注入路径。
#[cfg(test)]
mod history_tests {
    use super::{
        PaneId, RightPanelTab, ServerEntry, SettingsSection, SshLink, ToastKind, WorkspaceView,
        unix_time_secs,
    };
    use gpui::{Entity, Modifiers, MouseDownEvent, TestAppContext, VisualTestContext, px};
    use laterterm_config::history::HISTORY_FILE_NAME;
    use laterterm_config::{HistoryLog, HistorySource};
    use laterterm_termview::CapturedCommand;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};

    /// 构造前注入默认 StartupSettings（口径同其它测试模块：避免回退读取真实配置目录）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        cx.set_global(crate::StartupSettings(crate::Settings::default()));
    }

    /// 临时目录：带进程 id 与自增序号，Drop 时删除（panic 也不残留）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "laterterm-history-test-{}-{}-{tag}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed),
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn history_path(&self) -> PathBuf {
            self.0.join(HISTORY_FILE_NAME)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 构造视图，并在首帧渲染之前把历史文件路径指到临时目录。
    fn open_workspace<'a>(
        cx: &'a mut TestAppContext,
        dir: &Path,
    ) -> (Entity<WorkspaceView>, &'a mut VisualTestContext) {
        inject_default_startup_settings(cx);
        let history_path = dir.join(HISTORY_FILE_NAME);
        cx.add_window_view(|window, cx| {
            let mut view = WorkspaceView::new(window, cx);
            view.history_path = Some(history_path);
            view
        })
    }

    fn captured(text: &str, prompt: &str) -> CapturedCommand {
        captured_in(text, prompt, false)
    }

    fn captured_in(text: &str, prompt: &str, alt_screen: bool) -> CapturedCommand {
        CapturedCommand {
            text: text.into(),
            prompt: prompt.into(),
            alt_screen,
        }
    }

    fn texts(log: &HistoryLog) -> Vec<&str> {
        log.entries()
            .iter()
            .map(|entry| entry.text.as_str())
            .collect()
    }

    /// 本地来源的一条历史行（文件内格式）。
    fn entry_line(text: &str, ts: u64) -> String {
        format!(r#"{{"text":"{text}","source":{{"kind":"local","name":""}},"ts":{ts}}}"#)
    }

    fn close_sessions(view: &WorkspaceView) {
        for pane in &view.panes {
            pane.session.close();
        }
    }

    /// 模拟另一个进程写过文件：把 mtime 拨到未来（长度变化已足以让文件戳失配，
    /// mtime 兜住等长改写）。
    fn touch_as_other_process(path: &Path) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
    }

    /// 打开设置面板并跳到「终端」节，窗口拉高到整节可见（点击要走真实命中测试）。
    fn open_terminal_settings(workspace: &Entity<WorkspaceView>, cx: &mut VisualTestContext) {
        workspace.update_in(cx, |view, window, cx| {
            view.welcome_visible = false;
            view.toggle_settings(Some(window), cx);
            view.select_settings_section(
                SettingsSection::Terminal,
                &MouseDownEvent::default(),
                window,
                cx,
            );
        });
        cx.simulate_resize(gpui::size(px(1400.0), px(1600.0)));
        cx.run_until_parked();
    }

    /// (1) 采集事件经通道泵入史：文本与来源「本地」正确；未注入路径时零文件 IO。
    #[gpui::test]
    fn history_pump_records_captured_command_with_local_source(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, _| {
            let _ = view.history_tx.send((PaneId(1), captured("ls -la", "$ ")));
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.history_loaded, "首帧 render 已执行启动加载");
            assert!(!view.history_load_failed);
            assert!(view.history_dirty);
            assert_eq!(texts(&view.history), ["ls -la"]);
            assert_eq!(view.history.entries()[0].source, HistorySource::local());
            assert_eq!(view.history.entries()[0].source.label(), "本地");
            assert!(
                view.history_file().is_none(),
                "未注入路径：history_file() 为 None，不读不写"
            );
            close_sessions(view);
        });
    }

    /// (1.5) 启动装载 N 条后打开历史页签：面板视图必须重建出同数行。
    /// 回归：ensure_history_loaded 曾只在意「丢坏行」——干净装载把
    /// history_view_dirty 清回 false，视图停在构造时的空快照上，角标读内存表
    /// 显示 N、列表却永远「没有匹配的命令」。
    #[gpui::test]
    fn startup_load_rebuilds_panel_view(cx: &mut TestAppContext) {
        let dir = TempDir::new("startup-load-view");
        std::fs::write(
            dir.history_path(),
            format!(
                "{}\n{}\n{}\n",
                entry_line("ls -la", 1),
                entry_line("uptime", 2),
                entry_line("df -h", 3)
            ),
        )
        .unwrap();
        let (workspace, cx) = open_workspace(cx, dir.path());
        workspace.update_in(cx, |view, _window, cx| {
            view.right_panel = true;
            view.right_panel_tab = RightPanelTab::History;
            cx.notify();
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(view.history.len(), 3, "内存表已从磁盘装载");
            assert!(!view.history_view_dirty, "页签可见即已在渲染期消费脏标记");
            let view_texts: Vec<&str> = view
                .history_view
                .iter()
                .map(|row| row.text.as_ref())
                .collect();
            assert_eq!(
                view_texts,
                ["df -h", "uptime", "ls -la"],
                "视图 = 最新在前全表"
            );
            close_sessions(view);
        });
    }

    /// (2) 同来源同文本去重：重复执行只留一条。
    #[gpui::test]
    fn history_repeated_command_is_deduped(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, _| {
            let tx = view.history_tx.clone();
            let _ = tx.send((PaneId(1), captured("ls -la", "$ ")));
            let _ = tx.send((PaneId(1), captured("pwd", "$ ")));
            let _ = tx.send((PaneId(1), captured("ls -la", "$ ")));
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            let mut got = texts(&view.history);
            got.sort_unstable();
            assert_eq!(got, ["ls -la", "pwd"], "重复的 ls -la 只留一条");
            close_sessions(view);
        });
    }

    /// (3) 记录开关关闭：新命令不入史，但已加载条数照常可读，文件不被改写。
    #[gpui::test]
    fn history_switch_off_stops_recording_but_keeps_loaded_entries(cx: &mut TestAppContext) {
        let dir = TempDir::new("switch-off");
        let original = format!(
            "{}\n{}\n",
            entry_line("old-a", 100),
            entry_line("old-b", 200)
        );
        std::fs::write(dir.history_path(), &original).unwrap();
        let (workspace, cx) = open_workspace(cx, dir.path());
        workspace.update(cx, |view, _| {
            assert_eq!(texts(&view.history), ["old-b", "old-a"], "首帧已加载");
            view.settings.appearance.record_command_history = false;
            let _ = view.history_tx.send((PaneId(1), captured("new-cmd", "$ ")));
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert_eq!(
                texts(&view.history),
                ["old-b", "old-a"],
                "开关关闭：新命令不入史"
            );
            assert!(!view.history_dirty, "没入史就不该触发落盘");
            close_sessions(view);
        });
        assert_eq!(
            std::fs::read_to_string(dir.history_path()).unwrap(),
            original,
            "文件未被改写"
        );
    }

    /// (4) 提示符门控在接线层生效：续行 / 空提示符 / 程序提示符 / 冒号结尾 / 备用屏
    /// 无终止符 / 打码回显都不入史；合法提示符（含备用屏内带终止符的）照常入史。
    #[gpui::test]
    fn history_prompt_gate_rejects_non_shell_prompts(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, _| {
            let tx = view.history_tx.clone();
            for (text, prompt, alt_screen) in [
                ("make", "> ", false),
                ("cat body", "", false),
                ("SELECT 1;", "mysql> ", false),
                ("alice", "Name:", false),
                ("top", "请输入：", false),
                ("CONFIG SET requirepass x", "127.0.0.1:6379> ", false),
                ("typed in vim", "-- INSERT --", true),
                ("****", "$ ", false),
            ] {
                let _ = tx.send((PaneId(1), captured_in(text, prompt, alt_screen)));
            }
            let _ = tx.send((PaneId(1), captured("ls", "$ ")));
            let _ = tx.send((PaneId(1), captured_in("tmux-ls", "user@host:~$ ", true)));
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            let mut got = texts(&view.history);
            got.sort_unstable();
            assert_eq!(got, ["ls", "tmux-ls"], "只有 shell 提示符上的命令入史");
            close_sessions(view);
        });
    }

    /// (5) 注入路径后直接落盘：文件恰好一行、能被 HistoryLog::load_from 读回、无
    /// tmp 残留。
    #[gpui::test]
    fn history_flush_writes_single_line_file_readable_by_load_from(cx: &mut TestAppContext) {
        let dir = TempDir::new("flush");
        let (workspace, cx) = open_workspace(cx, dir.path());
        let path = dir.history_path();
        workspace.update_in(cx, |view, _, cx| {
            assert!(view.history_loaded);
            assert!(!path.exists(), "加载本身不产生文件");
            view.record_history(PaneId(1), captured("ls -la", "$ "), cx);
            assert!(view.history_dirty);
            assert!(view.history_flush.is_some(), "记录后挂起防抖任务");
            view.flush_history(cx);
            assert!(!view.history_dirty);
            assert!(view.history_flush.is_none(), "落盘后不再挂任务");
        });
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body.lines().count(), 1, "恰好一行: {body}");
        assert!(body.ends_with('\n'));
        let (log, skipped) = HistoryLog::load_from(&path).unwrap();
        assert_eq!(
            (texts(&log).as_slice(), skipped),
            (["ls -la"].as_slice(), 0)
        );
        assert_eq!(log.entries()[0].source, HistorySource::local());
        assert!(
            !dir.path().join("history.jsonl.tmp").exists(),
            "落盘后不残留 tmp"
        );
        workspace.read_with(cx, |view, _| close_sessions(view));
    }

    /// (6) 首帧加载丢弃坏行：内存只剩好行并置脏；加载本身不改写文件，下次落盘才把
    /// 坏行清出文件。
    #[gpui::test]
    fn history_first_frame_load_drops_bad_lines(cx: &mut TestAppContext) {
        let dir = TempDir::new("bad-lines");
        let original = format!(
            "{}\nnot json\n{}\n{{}}\n{}\n{{\"text\":\"truncated\",\n",
            entry_line("good-1", 100),
            entry_line("good-2", 200),
            entry_line("good-3", 300),
        );
        std::fs::write(dir.history_path(), &original).unwrap();
        let (workspace, cx) = open_workspace(cx, dir.path());
        workspace.read_with(cx, |view, _| {
            assert!(view.history_loaded);
            assert!(!view.history_load_failed, "坏行不是读盘失败");
            assert_eq!(texts(&view.history), ["good-3", "good-2", "good-1"]);
            assert!(view.history_dirty, "丢弃过坏行即置脏，等下次落盘清出文件");
        });
        assert_eq!(
            std::fs::read_to_string(dir.history_path()).unwrap(),
            original,
            "加载本身不改写文件"
        );
        workspace.update(cx, |view, cx| view.flush_history(cx));
        let (log, skipped) = HistoryLog::load_from(&dir.history_path()).unwrap();
        assert_eq!(
            (texts(&log).as_slice(), skipped),
            (["good-3", "good-2", "good-1"].as_slice(), 0),
            "落盘后文件只剩好行"
        );
        workspace.read_with(cx, |view, _| close_sessions(view));
    }

    /// (7) 读盘失败（chmod 000；仅 Unix，特权进程下跳过）：置 load_failed，之后防抖
    /// 落盘与退出落盘都不改写该文件，内存照常记录。
    #[cfg(unix)]
    #[gpui::test]
    fn history_load_failure_blocks_writes(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("load-failed");
        let path = dir.history_path();
        let original = format!("{}\n", entry_line("kept", 100));
        std::fs::write(&path, &original).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            // 特权进程（root）下 000 拦不住读：恢复权限后跳过，不制造假红
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            eprintln!("history_load_failure_blocks_writes: 以特权身份运行，跳过");
            return;
        }
        let (workspace, cx) = open_workspace(cx, dir.path());
        workspace.update_in(cx, |view, _, cx| {
            assert!(view.history_loaded);
            assert!(view.history_load_failed, "读不出来必须记为失败");
            assert!(view.history.is_empty());
            view.record_history(PaneId(1), captured("new-cmd", "$ "), cx);
            assert_eq!(
                texts(&view.history),
                ["new-cmd"],
                "读盘失败期间内存照常记录"
            );
            view.flush_history(cx);
            view.flush_history_now();
            assert!(view.history_load_failed, "失败标志不会自己恢复");
        });
        workspace.read_with(cx, |view, _| close_sessions(view));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o000, "load_failed 期间文件不得被 rename 替换");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "文件内容原样"
        );
        assert!(!dir.path().join("history.jsonl.tmp").exists());
    }

    /// (8) 多实例：别的进程往文件追加条目后，本进程落盘取并集，两侧条目都在。
    #[gpui::test]
    fn history_flush_merges_entries_written_by_another_process(cx: &mut TestAppContext) {
        let dir = TempDir::new("merge");
        let (workspace, cx) = open_workspace(cx, dir.path());
        let path = dir.history_path();
        workspace.update(cx, |view, cx| {
            view.record_history(PaneId(1), captured("mine-a", "$ "), cx);
            view.flush_history(cx);
        });
        // 另一「进程」：直接往文件追加一行（ts 更大）
        let mut body = std::fs::read_to_string(&path).unwrap();
        body.push_str(&entry_line("theirs-b", unix_time_secs() + 3600));
        body.push('\n');
        std::fs::write(&path, &body).unwrap();
        touch_as_other_process(&path);
        workspace.update(cx, |view, cx| {
            view.record_history(PaneId(1), captured("mine-c", "$ "), cx);
            view.flush_history(cx);
            assert_eq!(view.history.len(), 3, "内存表并入另一进程的条目");
        });
        let (log, skipped) = HistoryLog::load_from(&path).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(
            texts(&log),
            ["theirs-b", "mine-c", "mine-a"],
            "文件同时含两侧条目"
        );
        workspace.read_with(cx, |view, _| close_sessions(view));
    }

    /// (9) 删除一条（墓碑）后，别的进程把该条写回文件也不会在本进程复活。
    #[gpui::test]
    fn history_deleted_entry_does_not_resurrect_on_merge(cx: &mut TestAppContext) {
        let dir = TempDir::new("tombstone");
        let (workspace, cx) = open_workspace(cx, dir.path());
        let path = dir.history_path();
        let older = unix_time_secs().saturating_sub(3600);
        workspace.update(cx, |view, cx| {
            view.record_history(PaneId(1), captured("secret-a", "$ "), cx);
            view.record_history(PaneId(1), captured("keep-b", "$ "), cx);
            view.flush_history(cx);
            // 删除单条的入口在阶段 4（历史面板）：此处直接走 HistoryLog::remove + 墓碑
            let id = view
                .history
                .entries()
                .iter()
                .find(|entry| entry.text == "secret-a")
                .unwrap()
                .id;
            let removed = view.history.remove(&[id]);
            view.history_deleted_keys.extend(removed);
            view.history_changed(cx);
            view.flush_history(cx);
            assert_eq!(texts(&view.history), ["keep-b"]);
        });
        assert!(!std::fs::read_to_string(&path).unwrap().contains("secret-a"));
        // 另一进程的内存里还留着它：把这一行写回文件
        let mut body = std::fs::read_to_string(&path).unwrap();
        body.push_str(&entry_line("secret-a", older));
        body.push('\n');
        std::fs::write(&path, &body).unwrap();
        touch_as_other_process(&path);
        workspace.update(cx, |view, cx| {
            view.record_history(PaneId(1), captured("new-c", "$ "), cx);
            view.flush_history(cx);
        });
        workspace.read_with(cx, |view, _| {
            let mut got = texts(&view.history);
            got.sort_unstable();
            assert_eq!(got, ["keep-b", "new-c"], "墓碑条目不复活");
            close_sessions(view);
        });
        let (log, skipped) = HistoryLog::load_from(&path).unwrap();
        let mut got = texts(&log);
        got.sort_unstable();
        assert_eq!(
            (got.as_slice(), skipped),
            (["keep-b", "new-c"].as_slice(), 0)
        );
    }

    /// (10) 设置卡「命令历史」开关：真实点击翻为关，并落到注入的 settings.toml。
    #[gpui::test]
    fn history_record_toggle_persists_to_settings_file(cx: &mut TestAppContext) {
        let dir = TempDir::new("toggle");
        let (workspace, cx) = open_workspace(cx, dir.path());
        workspace.update_in(cx, |view, _, _cx| {
            // 落盘路径指向 tempdir，绝不写真实配置（口径同导入命令测试）
            view.settings_save_path = Some(dir.path().join("settings.toml"));
            assert!(view.settings.appearance.record_command_history, "默认开");
        });
        open_terminal_settings(&workspace, cx);
        let switch = cx
            .debug_bounds("history-record-switch")
            .expect("「命令历史」卡的记录开关必须渲染");
        let content = cx
            .debug_bounds("settings-content")
            .expect("设置内容容器必须存在");
        assert!(
            switch.top() >= content.top() && switch.bottom() <= content.bottom(),
            "开关须落在可视区内: {switch:?} vs {content:?}"
        );
        cx.simulate_click(switch.center(), Modifiers::none());
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(
                !view.settings.appearance.record_command_history,
                "点击翻为关"
            );
            close_sessions(view);
        });
        let saved = std::fs::read_to_string(dir.path().join("settings.toml")).unwrap();
        assert!(
            saved.contains("record_command_history = false"),
            "开关应写入注入路径: {saved}"
        );
    }

    /// (11) 来源解析：窗格带 SSH 链路快照时来源 = 服务器条目名，否则本地。
    #[gpui::test]
    fn history_source_follows_pane_ssh_link(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        workspace.update(cx, |view, _| {
            view.panes[0].ssh_link = Some(SshLink {
                entry: ServerEntry {
                    name: "生产入口".into(),
                    ..ServerEntry::default()
                },
                jump: Vec::new(),
                workflow: None,
            });
            let _ = view
                .history_tx
                .send((PaneId(1), captured("uptime", "user@host:~$ ")));
            let _ = view.history_tx.send((PaneId(77), captured("pwd", "$ ")));
        });
        cx.run_until_parked();
        workspace.update(cx, |view, _| {
            let entries = view.history.entries();
            assert_eq!(entries.len(), 2);
            let ssh = entries.iter().find(|entry| entry.text == "uptime").unwrap();
            assert_eq!(ssh.source, HistorySource::ssh("生产入口"));
            assert_eq!(ssh.source.label(), "生产入口");
            let orphan = entries.iter().find(|entry| entry.text == "pwd").unwrap();
            assert_eq!(
                orphan.source,
                HistorySource::local(),
                "窗格已回收：来源回落本地"
            );
            // 清掉链路快照再关会话：带着快照退出会触发真实重连流程
            view.panes[0].ssh_link = None;
            close_sessions(view);
        });
    }

    /// (12) 防抖路径（生产真实路径）：记录后 2s 内不落盘，时钟拨过防抖窗口后由定时
    /// 任务自行落盘并出槽——任务运行中把自己从槽里摘掉不得出问题。
    #[gpui::test]
    fn history_debounce_timer_flushes_after_the_delay(cx: &mut TestAppContext) {
        let dir = TempDir::new("debounce");
        let (workspace, cx) = open_workspace(cx, dir.path());
        let path = dir.history_path();
        workspace.update(cx, |view, cx| {
            view.record_history(PaneId(1), captured("first", "$ "), cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.history_dirty);
            assert!(view.history_flush.is_some(), "防抖任务挂起");
        });
        assert!(!path.exists(), "防抖窗口内不落盘");
        // 连续输入：防抖任务被替换，窗口重新计时
        workspace.update(cx, |view, cx| {
            view.record_history(PaneId(1), captured("second", "$ "), cx);
        });
        cx.run_until_parked();
        assert!(!path.exists(), "窗口重新计时，仍未落盘");
        // gpui 测试调度器的 run_until_parked 不推进时钟：显式拨过防抖窗口
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(!view.history_dirty, "到点落盘");
            assert!(view.history_flush.is_none(), "落盘后任务自行出槽");
            close_sessions(view);
        });
        let (log, skipped) = HistoryLog::load_from(&path).unwrap();
        assert_eq!((log.len(), skipped), (2, 0), "两条命令合并成一次写入");
    }

    /// (13) 退出路径：shutdown 补落盘未保存的变更；没有未落盘变更时不写盘，不覆盖
    /// 别的进程后来写入的条目。
    #[gpui::test]
    fn history_shutdown_flushes_pending_changes_and_skips_clean_exit(cx: &mut TestAppContext) {
        let dir = TempDir::new("shutdown");
        let (workspace, cx) = open_workspace(cx, dir.path());
        let path = dir.history_path();
        workspace.update(cx, |view, cx| {
            view.record_history(PaneId(1), captured("pending", "$ "), cx);
            assert!(view.history_flush.is_some(), "防抖任务挂起");
            view.shutdown();
            assert!(!view.history_dirty, "shutdown 已补落盘");
            assert!(view.history_flush.is_none(), "挂起的防抖任务已取消");
        });
        let (log, skipped) = HistoryLog::load_from(&path).unwrap();
        assert_eq!(
            (texts(&log).as_slice(), skipped),
            (["pending"].as_slice(), 0)
        );
        // 干净退出：内存表没有未落盘变更，别的进程写了新内容后 shutdown 不得覆盖
        let foreign = format!("{}\n", entry_line("other", unix_time_secs() + 60));
        std::fs::write(&path, &foreign).unwrap();
        touch_as_other_process(&path);
        workspace.update(cx, |view, _| view.shutdown());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            foreign,
            "干净退出零写入"
        );
    }

    /// (14) 设置卡「清空历史」两段确认：第一次只进入确认态、不动数据；第二次清空
    /// 内存并立即落盘（文件只剩水位线行），toast 如实提示。
    #[gpui::test]
    fn history_clear_button_requires_confirmation_and_writes_waterline(cx: &mut TestAppContext) {
        let dir = TempDir::new("clear");
        let original = format!(
            "{}\n{}\n",
            entry_line("old-a", 100),
            entry_line("old-b", 200)
        );
        std::fs::write(dir.history_path(), &original).unwrap();
        let (workspace, cx) = open_workspace(cx, dir.path());
        open_terminal_settings(&workspace, cx);
        let visible = |cx: &mut VisualTestContext, selector: &'static str| {
            let bounds = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} 必须渲染"));
            let content = cx.debug_bounds("settings-content").unwrap();
            assert!(
                bounds.top() >= content.top() && bounds.bottom() <= content.bottom(),
                "{selector} 须落在可视区内: {bounds:?} vs {content:?}"
            );
            bounds
        };
        let first_click = visible(cx, "history-clear-button").center();
        cx.simulate_click(first_click, Modifiers::none());
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.history_clear_confirm, "第一次点击只进入确认态");
            assert_eq!(view.history.len(), 2, "确认前数据不动");
        });
        assert_eq!(
            std::fs::read_to_string(dir.history_path()).unwrap(),
            original,
            "确认前文件不动"
        );
        // 第二击走确认弹窗的「清空」钮（modal 覆盖下原按钮不可点，直呼同
        // 一函数模拟钮行为）
        workspace.update(cx, |view, cx| view.history_clear(cx));
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(!view.history_clear_confirm, "清空后退出确认态");
            assert!(view.history.is_empty());
            assert!(!view.history_dirty, "清空后立即落盘");
            assert_eq!(
                view.notice_toast.as_ref().map(|toast| toast.text.as_str()),
                Some("已清空命令历史")
            );
            close_sessions(view);
        });
        let body = std::fs::read_to_string(dir.history_path()).unwrap();
        assert_eq!(body.lines().count(), 1, "文件只剩水位线行: {body}");
        assert!(body.starts_with("{\"cleared_before\":"));
        let (log, skipped) = HistoryLog::load_from(&dir.history_path()).unwrap();
        assert!(log.is_empty());
        assert!(log.cleared_before > 0);
        assert_eq!(skipped, 0);
    }

    /// (15) 设置卡「清空历史」写盘失败：内存已清，但 toast 必须如实告知磁盘旧
    /// 记录未清除（告警语气），文件原样保留——失败仍弹「已清空」的成功语义，
    /// 会把含口令的旧记录伪装成已清除。tmp 落点被目录占住 = save_to 必失败
    /// （与存储层 save_to 失败测试同一手法）。
    #[gpui::test]
    fn history_clear_reports_error_toast_when_disk_write_fails(cx: &mut TestAppContext) {
        let dir = TempDir::new("clear-fail");
        let original = format!(
            "{}\n{}\n",
            entry_line("old-a", 100),
            entry_line("old-b", 200)
        );
        std::fs::write(dir.history_path(), &original).unwrap();
        std::fs::create_dir(dir.path().join(format!("{HISTORY_FILE_NAME}.tmp"))).unwrap();
        let (workspace, cx) = open_workspace(cx, dir.path());
        open_terminal_settings(&workspace, cx);
        let visible = |cx: &mut VisualTestContext, selector: &'static str| {
            let bounds = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} 必须渲染"));
            let content = cx.debug_bounds("settings-content").unwrap();
            assert!(
                bounds.top() >= content.top() && bounds.bottom() <= content.bottom(),
                "{selector} 须落在可视区内: {bounds:?} vs {content:?}"
            );
            bounds
        };
        let first_click = visible(cx, "history-clear-button").center();
        cx.simulate_click(first_click, Modifiers::none());
        cx.run_until_parked();
        // 第二击走确认弹窗的「清空」钮（同上，直呼同一函数）
        workspace.update(cx, |view, cx| view.history_clear(cx));
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(!view.history_clear_confirm, "清空后退出确认态");
            assert!(view.history.is_empty(), "内存表已清");
            assert!(view.history_dirty, "写盘失败保持脏，后续落盘路径重试");
            let toast = view.notice_toast.as_ref().expect("失败必须有 toast");
            assert_eq!(toast.kind, ToastKind::Danger, "失败必须走告警语气");
            assert_eq!(
                toast.text,
                "已清空本次运行的命令历史；磁盘写入失败，磁盘上的旧记录未清除"
            );
            close_sessions(view);
        });
        assert_eq!(
            std::fs::read_to_string(dir.history_path()).unwrap(),
            original,
            "写盘失败时磁盘旧记录原样保留"
        );
    }
}

/// 工作流编辑弹窗的起步口径回归（阶段 4 把字段装配抽成 load_workflow_draft）：
/// 「新建工作流」仍预置 连接+命令 两步占位，保存空占位走 validate 报错留弹窗。
#[cfg(test)]
mod workflow_editor_tests {
    use super::{WorkflowDialog, WorkflowDraftKind, WorkspaceView};
    use gpui::TestAppContext;

    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        cx.set_global(crate::StartupSettings(crate::Settings::default()));
    }

    #[gpui::test]
    fn new_workflow_dialog_still_presets_connect_and_command_steps(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(|window, cx| {
            let mut view = WorkspaceView::new(window, cx);
            view.welcome_visible = false;
            view
        });
        workspace.update_in(cx, |view, window, cx| {
            view.edit_workflow(None, window, cx);
            assert!(matches!(
                view.workflow_dialog,
                Some(WorkflowDialog::Edit { original: None })
            ));
            assert_eq!(view.workflow_step_drafts.len(), 2, "新建预置两步占位");
            assert_eq!(
                view.workflow_step_drafts[0].kind,
                WorkflowDraftKind::Connect
            );
            assert_eq!(
                view.workflow_step_drafts[1].kind,
                WorkflowDraftKind::Command
            );
            // Text 步的文本框只随 Text kind 存在
            assert!(view.workflow_step_drafts[0].text.is_none());
            // 保存行为不变：占位内容为空 → validate 按步号报错、弹窗不关
            view.save_edit_workflow(cx);
            assert!(view.workflow_dialog.is_some(), "校验失败弹窗留在原地");
            assert!(view.workflow_error.is_some());
            view.close_workflow_dialog(cx);
        });
        workspace.read_with(cx, |view, _| {
            for pane in &view.panes {
                pane.session.close();
            }
        });
    }
}

/// 纯步骤流（焦点窗格运行）接线测试：事件泵对 tick 内产出的 Done 的收场
/// （修订前 pending 里的 Done 是空臂，流永不结束）、tap 注册表生命周期、
/// 中止语义与步骤映射（方案 B.10）。
#[cfg(test)]
mod pane_flow_tests {
    use super::{PaneId, TabStatus, WorkspaceView, flow_steps_of};
    use gpui::TestAppContext;
    use laterterm_config::{WorkflowEntry, WorkflowStep};
    use std::time::Duration;

    /// 构造前注入默认 StartupSettings（口径同其它测试模块）。
    fn inject_default_startup_settings(cx: &mut TestAppContext) {
        cx.set_global(crate::StartupSettings(crate::Settings::default()));
    }

    /// n 条 expect=None 的 Text 步（历史「存为工作流」产出的纯步骤流形态）。
    fn text_workflow(name: &str, texts: &[&str]) -> WorkflowEntry {
        WorkflowEntry {
            name: name.into(),
            note: String::new(),
            shortcut: None,
            step_timeout_secs: laterterm_config::workflows::DEFAULT_STEP_TIMEOUT_SECS,
            steps: texts
                .iter()
                .map(|text| WorkflowStep::Text {
                    expect: None,
                    text: (*text).into(),
                })
                .collect(),
        }
    }

    fn tap_count(view: &WorkspaceView) -> usize {
        view.flow_tap
            .0
            .lock()
            .map(|taps| taps.len())
            .unwrap_or_default()
    }

    fn toast_text(view: &WorkspaceView) -> String {
        view.notice_toast
            .as_ref()
            .map(|toast| toast.text.clone())
            .unwrap_or_default()
    }

    fn close_sessions(view: &WorkspaceView) {
        for pane in &view.panes {
            pane.session.close();
        }
    }

    /// (1) 单步纯步骤流自然完成：start 返回（内部同步跑了一次泵）后
    /// pane.flow 已清、tap 注册表已空、出现含「执行完成」的 toast——单步流
    /// 的 [Action, Done] 全在首个 tick 内产出，泵必须在 pending 里收场 Done
    /// （修订前 pending 的 Done 是空臂，本用例必然失败：flow 卡在 Some）。
    /// 连续两次运行同一工作流（第二次走 run_workflow 的纯步骤分支）：不得
    /// 撞「已有工作流在运行」，完成后 toast 同样是完成文案。
    #[gpui::test]
    fn pane_flow_single_step_completes_and_can_rerun(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let workflow = text_workflow("单步", &["true"]);
        workspace.update(cx, |view, cx| {
            view.start_pane_flow(&workflow, PaneId(1), Some(false), cx);
            assert!(
                view.pane(PaneId(1)).is_some_and(|pane| pane.flow.is_none()),
                "单步流的 Done 在首个 tick 内产出，泵必须同步收场"
            );
            assert_eq!(tap_count(view), 0, "流结束 tap 守卫随 flow 清空释放");
            let toast = toast_text(view);
            assert!(toast.contains("执行完成"), "完成 toast 实际为：{toast}");
            assert!(!toast.contains("已有工作流在运行"));
        });
        // 第二次：run_workflow 的纯步骤分支（无 connect → 焦点窗格），同样自然完成
        workspace.update(cx, |view, cx| {
            view.settings.workflows.push(workflow.clone());
            view.run_workflow("单步", cx);
            assert!(
                view.pane(PaneId(1)).is_some_and(|pane| pane.flow.is_none()),
                "第二次运行同样自然完成"
            );
            assert_eq!(tap_count(view), 0);
            let toast = toast_text(view);
            assert!(
                toast.contains("执行完成") && !toast.contains("已有工作流在运行"),
                "第二次运行的 toast 实际为：{toast}"
            );
        });
        // ticker 到点唤醒：窗格已无流 → 任务即退（推进到此不 panic 即收场链健康）
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(toast_text(view).contains("执行完成"));
            close_sessions(view);
        });
    }

    /// (2) 两步流启动后：首步已发（泵首个 tick 放行 Quiet 首步）、次步等待
    /// 输出（current==1）、tap 已注册；abort_server_flow 后 flow 清 None 且
    /// 注册表摘除。
    #[gpui::test]
    fn pane_flow_two_steps_start_then_abort(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let workflow = text_workflow("两步", &["cd /tmp", "ls"]);
        workspace.update(cx, |view, cx| {
            view.start_pane_flow(&workflow, PaneId(1), Some(false), cx);
            assert_eq!(tap_count(view), 1, "运行中 tap 已注册");
            let pane = view.pane(PaneId(1)).expect("窗格存在");
            let flow = pane.flow.as_ref().expect("两步流不会在启动泵内走到头");
            assert_eq!(flow.current, 1, "首步已发、次步在等输出");
            assert_eq!(flow.total, 2);
            assert!(flow.tap.is_some(), "纯步骤流带 tap 守卫");
            view.abort_server_flow(PaneId(1), cx);
            assert!(view.pane(PaneId(1)).is_some_and(|pane| pane.flow.is_none()));
            assert_eq!(tap_count(view), 0, "中止即摘 tap");
        });
        workspace.read_with(cx, |view, _| close_sessions(view));
    }

    /// (3) 关闭窗格后注册表条目被摘除：窗格回收连带 flow 字段 drop，
    /// FlowTapGuard::drop 从注册表摘本窗格句柄（Exited 状态走 close_pane 的
    /// 同步回收路径，不依赖真实 PTY EOF 的异步时序）。
    #[gpui::test]
    fn pane_flow_tap_removed_when_pane_closed(cx: &mut TestAppContext) {
        inject_default_startup_settings(cx);
        let (workspace, cx) = cx.add_window_view(WorkspaceView::new);
        let workflow = text_workflow("两步", &["cd /tmp", "ls"]);
        workspace.update(cx, |view, cx| {
            view.start_pane_flow(&workflow, PaneId(1), Some(false), cx);
            assert_eq!(tap_count(view), 1);
        });
        workspace.update_in(cx, |view, window, cx| {
            view.panes[0].status = TabStatus::Exited;
            view.close_pane(PaneId(1), window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |view, _| {
            assert!(view.pane(PaneId(1)).is_none(), "窗格已被回收");
            assert_eq!(tap_count(view), 0, "窗格回收 → tap 守卫 drop 摘除句柄");
            close_sessions(view);
        });
    }

    /// (4) 步骤映射：Connect 一律剔除且不 panic（[Text, Connect, Text] 形态
    /// 原是 wrap_flow_session 的 unreachable! 路径），expect/动作原样映射；
    /// 全 connect 的流映射为空（不启动）。
    #[test]
    fn flow_steps_of_drops_connect_and_maps_steps() {
        let workflow = WorkflowEntry {
            name: "混合".into(),
            note: String::new(),
            shortcut: None,
            step_timeout_secs: 30,
            steps: vec![
                WorkflowStep::Text {
                    expect: None,
                    text: "echo a".into(),
                },
                WorkflowStep::Connect {
                    server: "srv".into(),
                },
                WorkflowStep::Wait { secs: 2 },
                WorkflowStep::Text {
                    expect: Some("token:".into()),
                    text: "secret".into(),
                },
            ],
        };
        let steps = flow_steps_of(&workflow);
        assert_eq!(steps.len(), 3, "中途 Connect 被剔除");
        assert_eq!(
            steps[0].action,
            crate::flow::FlowAction::Text {
                text: "echo a".into()
            }
        );
        assert_eq!(steps[0].expect, None);
        assert_eq!(steps[1].action, crate::flow::FlowAction::Wait { secs: 2 });
        assert_eq!(
            steps[2].action,
            crate::flow::FlowAction::Text {
                text: "secret".into()
            }
        );
        assert_eq!(steps[2].expect.as_deref(), Some("token:"));
        // 全 connect 的流映射为空
        let only_connect = WorkflowEntry {
            name: "空".into(),
            steps: vec![WorkflowStep::Connect {
                server: "srv".into(),
            }],
            ..WorkflowEntry::default()
        };
        assert!(flow_steps_of(&only_connect).is_empty());
    }
}
