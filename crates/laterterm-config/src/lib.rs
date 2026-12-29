//! laterterm-config — LaterTerm 设置持久化。
//!
//! 设置以 TOML 存于用户配置目录（Linux 为 `~/.config/laterterm/settings.toml`）。
//! 设计取舍：
//! - 字段全部 `#[serde(default)]`：文件缺字段或旧版本文件都能读到完整设置；
//! - 加载后做数值钳制：被手改坏的文件不至于让渲染层拿到 0 号字或负行高；
//! - 保存走「临时文件 + rename」原子替换，进程中途被杀不会留下半截配置。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub mod ai;
pub mod ai_tools;
pub mod commands;
pub mod history;
pub mod importers;
pub mod servers;
pub mod session;
pub mod sync;
pub mod theme;
pub mod totp;
pub mod triggers;
pub mod workflows;

pub use ai::{AiConfig, AiProvider};
pub use ai_tools::AiToolsSettings;
pub use commands::{CommandTemplate, normalize_shortcut, shortcut_conflicts};
pub use history::{HistoryEntry, HistoryLog, HistorySource, HistorySourceKind, history_path};
pub use importers::{
    deepin_commands_default_path, deepin_default_path, load_deepin_commands, load_deepin_servers,
    load_xshell_sessions,
};
pub use servers::{
    ServerAuthKind, ServerEntry, ServerTunnel, ServersFile, TunnelKind, clear_broken_jump_refs,
    normalize_group, resolve_jump_chain, servers_referencing_jump,
};
// WebDAV 同步元数据类型最常用，随手 re-export；其余走 sync:: 路径。
pub use sync::WebdavSyncSettings;
pub use theme::{DEFAULT_THEME, Theme, ThemeRegistry, themes_dir};
pub use totp::{
    TotpAlgorithm, TotpConfig, TotpEntry, generate_code, parse_secret_input, remaining_ratio,
};
pub use triggers::{TriggerAction, TriggerRule};
pub use workflows::{WorkflowEntry, WorkflowStep};

pub const APP_DIR: &str = "laterterm";
pub const SETTINGS_FILE: &str = "settings.toml";

/// 终端外观与行为设置，对应工作台「设置」面板可调项。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    /// 内置面板快捷键覆盖；缺字段时沿用现有默认绑定。
    #[serde(default)]
    pub shortcuts: PanelShortcuts,
    /// 密钥存储（keyring / file）。
    pub secrets: SecretsSettings,
    /// 用户自定义快捷命令模板；缺字段的旧配置自动为空。
    #[serde(default)]
    pub commands: Vec<CommandTemplate>,
    /// TOTP 动态码条目元数据；密钥本体在系统密钥环（laterterm-secrets），绝不落盘。
    #[serde(default)]
    pub totp: Vec<totp::TotpEntry>,
    /// 服务器连接元数据；凭据同样只在密钥环。
    #[serde(default)]
    pub servers: Vec<servers::ServerEntry>,
    /// 工作流：独立于服务器的自动化编排（引用服务器/命令/动态码名组合），
    /// 右面板第 4 页签 CRUD 与运行。
    #[serde(default)]
    pub workflows: Vec<workflows::WorkflowEntry>,
    /// 输出触发器规则（正则命中 → 通知/高亮）；正则语法在 app 侧编译期校验，
    /// 本 crate 保持零 regex 依赖（见 triggers.rs 模块头注记）。
    #[serde(default)]
    pub triggers: Vec<triggers::TriggerRule>,
    /// AI 助手配置元数据（多提供商条目）。本列表全是无凭据元数据：API Key
    /// 只写密钥环封装（laterterm-secrets `ai/{名称}`；生产后端为本机 0600
    /// secrets.json），绝不进 settings.toml / WebDAV 同步，故随整体同步天然
    /// 无凭据；代理地址按各机网络环境自改，不做同步特判（见 ai.rs 模块头）。
    #[serde(default)]
    pub ai: Vec<ai::AiConfig>,
    /// AI 代理模式（工具调用回路）配置。默认关（关 = 聊天请求不带 tools，
    /// 与一期行为逐字节一致）；黑名单内置清单恒生效不可关，deny_patterns
    /// 只能追加。见 ai_tools.rs 模块头。
    #[serde(default)]
    pub ai_tools: ai_tools::AiToolsSettings,
    /// Quake 下拉模式设置；热键本体由桌面端 portal 存储与改绑，
    /// 应用侧不持有键位文本，避免与桌面端真实绑定漂移。
    #[serde(default)]
    pub quake: QuakeSettings,
    /// SSH 断线自动重连设置（设置→服务器页「自动重连」卡片）。
    #[serde(default)]
    pub reconnect: ReconnectSettings,
    /// 右侧工具面板可选页签可见性（命令/服务器常驻，其余勾选才显示；
    /// 设置→外观页「工具面板」卡片）。
    #[serde(default)]
    pub tool_tabs: ToolTabsSettings,
    /// 串口连接设置（打开超时 + 常用连接模板）。全部为设备参数，无任何
    /// 密钥类内容：明文节、不涉密钥环、可随 WebDAV 同步（servers 明文节
    /// 同口径，docs/serial-design.md §6.1）。
    #[serde(default)]
    pub serial: SerialSettings,
    /// 启动时恢复上次会话的标签列表（默认关——避免测试环境误触发）。
    #[serde(default)]
    pub restore_session: bool,
    /// 旧主线 servers.toml 只迁移一次，避免已删除条目重启后复活。
    #[serde(default)]
    pub legacy_servers_migrated: bool,
    /// 本地终端 shell 可执行文件路径；None = 跟随 $SHELL / 平台默认（动态解析，
    /// 用户日后改登录 shell 应用自动跟随）。首启引导可将其固化为具体路径。
    #[serde(default)]
    pub shell: Option<String>,
    /// WebDAV 配置同步账户元数据（地址 + 账号）。密码只进系统密钥环，
    /// 本段是明文同步元数据，合并期恒取本地（sync::LOCAL_ONLY_PATHS）。
    #[serde(default)]
    pub sync: sync::WebdavSyncSettings,
}

/// Quake 下拉模式设置（设置→快捷键页「系统级热键」卡片）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuakeSettings {
    /// 是否启用系统级全局热键（Linux 走 xdg-desktop-portal GlobalShortcuts）。
    pub enabled: bool,
    /// 窗口失焦时自动最小化收起（Quake 惯例默认开）。
    pub auto_hide_on_blur: bool,
}

impl Default for QuakeSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_hide_on_blur: true,
        }
    }
}

impl QuakeSettings {
    /// 载入期钳制。当前全为布尔字段无可钳制范围，保留入口与外观项对齐，
    /// 后续新增数值字段（如宽限期）时在此收紧。
    pub fn sanitize(&mut self) {}
}

/// SSH 断线自动重连设置（设置→服务器页「自动重连」卡片）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReconnectSettings {
    /// 断线自动重连开关。默认开——断线自动重拨是终端的常规预期；
    /// 密钥环命中免补输，缺失才弹既有补输对话框。
    pub enabled: bool,
    /// 最大自动尝试次数（指数退避 1s/2s/4s…）；0 = 只提示不自动重试。
    pub max_attempts: u32,
}

impl Default for ReconnectSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_attempts: 3,
        }
    }
}

impl ReconnectSettings {
    /// 载入期钳制：次数封顶 10，防手改出天文数字拖垮后台
    /// （Appearance::sanitize 先例；容器级 serde(default) 覆盖缺字段）。
    pub fn sanitize(&mut self) {
        self.max_attempts = self.max_attempts.clamp(0, 10);
    }
}

/// 右侧工具面板页签可见性：命令/服务器常驻不配置，其余页签勾选才显示。
/// 默认全关——新装与升级用户的面板不被一排低频页签占满（旧默认六页签
/// 挤在 240px 里每片只余三四个字）；要用再进「设置→外观→工具面板」开。
/// 右侧工具面板页签可见性：命令/服务器常驻不配置，其余页签勾选才显示。
/// 默认全关（bool 派生 Default 即 false）——新装与升级用户的面板不被一排
/// 低频页签占满（旧默认六页签挤在 240px 里每片只余三四个字）；要用再进
/// 「设置→外观→工具面板」开。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolTabsSettings {
    /// 动态码（TOTP）页签。
    pub totp: bool,
    /// 工作流页签。
    pub workflows: bool,
    /// 历史页签。
    pub history: bool,
    /// AI 助手页签。
    pub ai: bool,
}

impl ToolTabsSettings {
    /// 载入期钳制。当前全为布尔字段无可钳制范围，保留入口与外观项对齐。
    pub fn sanitize(&mut self) {}
}

/// 串口连接设置（settings.toml `[serial]` 节，docs/serial-design.md §6）。
///
/// 默认 115200 8N1 无流控 = 业界事实标准（Arduino/树莓派/多数调试口，
/// picocom/Termius/Tabby 同款）。容器级 `#[serde(default)]`：旧文件缺整节
/// 全默认，不缺字段报错（ReconnectSettings 同款）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SerialSettings {
    /// 打开设备超时（秒）；载入期钳制 1..=30。
    pub open_timeout_secs: u64,
    /// 常用连接（`[[serial.connections]]`）；`name` 为唯一键，同名覆盖
    /// （upsert_command 先例，UI 侧接线在切片 4）。
    pub connections: Vec<SerialConnection>,
}

impl Default for SerialSettings {
    fn default() -> Self {
        Self {
            open_timeout_secs: 3,
            connections: Vec::new(),
        }
    }
}

impl SerialSettings {
    /// 载入期钳制（Appearance::sanitize 先例）：超时拉回 1..=30 防手改出
    /// 0（立刻超时）或天文数字（假死）；常用连接逐条 sanitize，空名条目
    /// 丢弃（name 是唯一键，无键条目 upsert/删除都不可寻址，sanitize_totp
    /// 丢空名先例）。
    pub fn sanitize(&mut self) {
        self.open_timeout_secs = self.open_timeout_secs.clamp(1, 30);
        self.connections.retain_mut(SerialConnection::sanitize);
    }
}

/// 串口连接模板（settings.toml `[[serial.connections]]` 条目）。
///
/// 设备参数模板，非活动会话；凭据纪律：无任何密钥内容，明文节（§6.1）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SerialConnection {
    /// 展示名（列表唯一键，同名覆盖）。
    pub name: String,
    /// 设备路径（Linux `/dev/ttyUSB0`、`/dev/ttyACM0`；macOS `/dev/cu.*`）。
    pub device: String,
    /// 波特率。非标值（250000/921600 等）是真实需求，不做白名单硬卡，
    /// sanitize 仅挡 0（0 = 回退默认 115200；真非标打开失败由设备层如实报错）。
    pub baud_rate: u32,
    /// 数据位（TOML 字符串枚举）。
    pub data_bits: SerialDataBits,
    /// 校验位（TOML 字符串枚举）。
    pub parity: SerialParity,
    /// 停止位（TOML 字符串枚举）。
    pub stop_bits: SerialStopBits,
    /// 流控（TOML 字符串枚举）。
    pub flow_control: SerialFlowControl,
}

impl Default for SerialConnection {
    fn default() -> Self {
        Self {
            name: String::new(),
            device: String::new(),
            baud_rate: 115_200,
            data_bits: SerialDataBits::Eight,
            parity: SerialParity::None,
            stop_bits: SerialStopBits::One,
            flow_control: SerialFlowControl::None,
        }
    }
}

impl SerialConnection {
    /// 载入期归一化：trim 名称/设备路径、波特率 0 回退默认、坏枚举值归位
    /// 默认——照「被手改坏的文件不至于让渲染层拿到 0 号字」的载入期钳制
    /// 口径（lib.rs:6），坏值活不到连接期。返回是否存活（空名条目丢弃，
    /// name 是唯一键、无键即不可寻址；ai::sanitize_config 先例）。
    pub fn sanitize(&mut self) -> bool {
        self.name = self.name.trim().to_string();
        self.device = self.device.trim().to_string();
        if self.baud_rate == 0 {
            self.baud_rate = 115_200;
        }
        // serde(other) 兜底变体在载入期归位默认：文件下次保存即自愈，
        // Unknown 不外泄给消费方（laterterm-serial 切片 2 只见合法枚举）。
        if self.data_bits == SerialDataBits::Unknown {
            self.data_bits = SerialDataBits::default();
        }
        if self.parity == SerialParity::Unknown {
            self.parity = SerialParity::default();
        }
        if self.stop_bits == SerialStopBits::Unknown {
            self.stop_bits = SerialStopBits::default();
        }
        if self.flow_control == SerialFlowControl::Unknown {
            self.flow_control = SerialFlowControl::default();
        }
        !self.name.is_empty()
    }
}

/// 串口数据位。TOML 存小写字符串；坏值落 `Unknown` 兜底变体，载入期
/// sanitize 归位默认 `Eight`（AiProvider 的 `#[serde(other)]` 先例）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerialDataBits {
    #[serde(rename = "five")]
    Five,
    #[serde(rename = "six")]
    Six,
    #[serde(rename = "seven")]
    Seven,
    #[default]
    #[serde(rename = "eight")]
    Eight,
    /// 手改坏值兜底；不参与序列化输出（sanitize 归位后即消失）。
    #[serde(other)]
    Unknown,
}

/// 串口校验位。默认无校验（8N1）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerialParity {
    #[default]
    #[serde(rename = "none")]
    None,
    #[serde(rename = "odd")]
    Odd,
    #[serde(rename = "even")]
    Even,
    /// 手改坏值兜底；同 [`SerialDataBits::Unknown`]。
    #[serde(other)]
    Unknown,
}

/// 串口停止位。默认 1 位。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerialStopBits {
    #[default]
    #[serde(rename = "one")]
    One,
    #[serde(rename = "two")]
    Two,
    /// 手改坏值兜底；同 [`SerialDataBits::Unknown`]。
    #[serde(other)]
    Unknown,
}

/// 串口流控。默认无流控；「hardware」需线缆含 RTS/CTS 线，缺线会导致
/// 发送停摆（UI 侧选硬件时旁注提示，切片 4；写路径已线程化不冻结 UI）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SerialFlowControl {
    #[default]
    #[serde(rename = "none")]
    None,
    #[serde(rename = "software")]
    Software,
    #[serde(rename = "hardware")]
    Hardware,
    /// 手改坏值兜底；同 [`SerialDataBits::Unknown`]。
    #[serde(other)]
    Unknown,
}

/// 内置面板、窗格与终端动作的快捷键覆盖；`None` 表示使用默认绑定，原始文本
/// 保持不变。内置动作（缩放/新建标签/分屏等）永远有生效键，「清空」语义即
/// 恢复默认，与命令/服务器面板的「清空 = 真解绑」不同——区分口径见设置页
/// 行文案与编辑弹窗说明。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelShortcuts {
    pub commands_panel: Option<String>,
    pub servers_panel: Option<String>,
    /// 窗格缩放（放大/还原焦点窗格）；`None` = 默认 `ctrl+shift+z`。
    pub zoom_pane: Option<String>,
    /// 新建标签；`None` = 默认 `ctrl+t`。
    pub new_tab: Option<String>,
    /// 关闭焦点窗格 / 标签；`None` = 默认 `ctrl+w`。
    pub close_pane: Option<String>,
    /// 左右分屏；`None` = 默认 `ctrl+j`。
    pub split_horizontal: Option<String>,
    /// 上下分屏；`None` = 默认 `ctrl+k`。
    pub split_vertical: Option<String>,
    /// 上一个窗格；`None` = 默认 `ctrl+shift+[`。
    pub pane_previous: Option<String>,
    /// 下一个窗格；`None` = 默认 `ctrl+shift+]`。
    pub pane_next: Option<String>,
    /// 搜索；`None` = 默认 `ctrl+shift+f`。
    pub search: Option<String>,
    /// 广播输入开关；`None` = 默认 `ctrl+shift+b`。
    pub broadcast: Option<String>,
    /// 左侧导航开关；`None` = 默认 `ctrl+b`。
    pub left_panel: Option<String>,
    /// AI 助手面板开关；`None` = 未绑定（与命令/服务器面板不同，AI 页签
    /// 不占默认键，避免挤压终端侧 Ctrl 系约定，需要时再在设置页改绑）。
    pub ai_panel: Option<String>,
}

impl PanelShortcuts {
    /// 保存前复用统一快捷键校验；不归一化或清空已保存的绑定。
    pub fn validate(&self) -> Result<()> {
        for (panel, shortcut) in [
            ("快捷命令面板", &self.commands_panel),
            ("服务器面板", &self.servers_panel),
            ("窗格缩放", &self.zoom_pane),
            ("新建标签", &self.new_tab),
            ("关闭窗格", &self.close_pane),
            ("左右分屏", &self.split_horizontal),
            ("上下分屏", &self.split_vertical),
            ("上一个窗格", &self.pane_previous),
            ("下一个窗格", &self.pane_next),
            ("搜索", &self.search),
            ("广播输入", &self.broadcast),
            ("左侧导航", &self.left_panel),
            ("AI 助手面板", &self.ai_panel),
        ] {
            if let Some(shortcut) = shortcut {
                normalize_shortcut(shortcut).with_context(|| format!("{panel}快捷键格式不合法"))?;
            }
        }
        Ok(())
    }
}

/// 密钥存储设置（`[secrets]` 段）。存储后端定为本机 0600 文件（免系统
/// 授权弹窗）；本标记只负责「旧版 keyring 存量密钥」的一次性迁移——迁移
/// 完成后不再触碰系统密钥环，杜绝重复授权弹窗。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecretsSettings {
    /// 旧版 keyring 密钥是否已迁移到本机文件。
    pub migrated_from_keyring: bool,
}

/// 终端光标形状。TOML 中以小写字符串存储（`cursor_style = "block"`）。
///
/// `Block` 上标 `#[serde(other)]`：手改出未知值时降级为方块，而不是让整份
/// settings.toml 解析失败——否则 `load_or_default` 会静默回退全默认，下次
/// 保存即覆盖用户整个配置文件。serde 要求 `other` 变体必须声明在末位，
/// 故 Block 物理上排最后；逻辑默认仍为方块（见 `Appearance::default()`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CursorStyle {
    /// 竖线（光标列左缘的细竖条）。
    Bar,
    /// 下划线（贴格底的横条）。
    Underline,
    /// 方块（默认，占满整格）。
    #[serde(other)]
    Block,
}

/// 外观项。数值范围与设置面板的步进按钮一致。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub font_family: String,
    pub font_size: f32,
    pub line_height: f32,
    pub padding: f32,
    pub scrollback: usize,
    pub theme: String,
    /// 是否启用连字（calt）；终端下常有人偏好关闭。
    #[serde(default = "default_true")]
    pub ligatures: bool,
    /// 备选字体链（主字体缺字时按序回退，如 CJK）；空表示用系统默认回退。
    #[serde(default)]
    pub font_fallbacks: Vec<String>,

    /// 光标闪烁。默认开启；关闭后光标常显。
    #[serde(default = "default_true")]
    pub cursor_blink: bool,

    /// 光标形状：方块 / 竖线 / 下划线。默认方块；旧配置缺字段自动得方块。
    pub cursor_style: CursorStyle,

    /// 平滑滚动：滚轮/触控板按像素累积连续滚动。默认开启。
    #[serde(default = "default_true")]
    pub smooth_scrolling: bool,

    /// 选中即复制：拖拽/双击/三击松开自动写入剪贴板。默认开启；旧配置缺字段自动为 true。
    #[serde(default = "default_true")]
    pub copy_on_select: bool,

    /// 多行粘贴确认：剪贴板内容含换行（含单行命令+尾回车）时先弹确认弹窗，
    /// 防误粘贴即执行。默认开启；旧配置缺字段自动为 true。
    #[serde(default = "default_true")]
    pub confirm_multiline_paste: bool,

    /// 粘贴确认弹窗回车键双形态：true（默认）= Enter 直接确认粘贴、
    /// Ctrl/⌘+Enter 换行；false = Enter 换行、Ctrl/⌘+Enter 确认。
    /// Esc 恒为取消，与形态无关；旧配置缺字段自动为 true。
    #[serde(default = "default_true")]
    pub paste_enter_confirm: bool,

    /// 复制提示 toast：选区复制成功后窗口右下角短暂显示「已复制 N 字符」。
    /// 默认开启；旧配置缺字段自动为 true。
    #[serde(default = "default_true")]
    pub copy_toast: bool,

    /// 关闭运行中终端确认：关闭窗格/标签/窗口时若探测到会话内仍有前台或
    /// 子进程在运行（如 sleep/vim/后台 job），先弹确认弹窗再执行关闭。
    /// 默认开启；旧配置缺字段自动为 true。
    #[serde(default = "default_true")]
    pub confirm_close_running: bool,

    /// 终端 bell 时发送系统桌面通知。默认关闭（bell 走视觉提示，测试环境也不外发）。
    #[serde(default)]
    pub bell_notification: bool,

    /// 会话日志全局默认：新会话（标签/分屏/SSH）attach 时读此值作审计 tee 初值。
    /// 默认关闭——PTY 输出含潜在敏感内容（回显型密码提示仍可能入盘），不宜默认落盘；
    /// 运行中窗格的热开/热关在工作区标签右键菜单逐标签进行，不随此处联动。
    #[serde(default)]
    pub session_logging: bool,

    /// 记录命令历史：把用户键入并回车提交的命令行记入右面板「历史」。数据在独立文件
    /// history.jsonl（见 `history` 模块），不进 settings.toml、不随 WebDAV 同步。
    /// 默认开——命令历史是 shell 的默认行为；无回显的密码输入已被结构性排除，文件
    /// 0600、面板对疑似敏感内容默认打码、可随时关闭与清空。与 session_logging（PTY
    /// 全量输出，默认关）不是同一风险等级。
    #[serde(default = "default_true")]
    pub record_command_history: bool,

    /// 历史面板「执行」是否自动回车（true = 发送整行并执行，默认；false =
    /// 只敲入命令，回车交给用户检查后手动提交）。
    #[serde(default = "default_true")]
    pub history_auto_execute: bool,

    /// 左侧导航栏宽度（px）；拖拽侧边分隔条调整，落盘记忆。
    #[serde(default = "default_panel_width")]
    pub left_panel_width: f32,

    /// 右侧工具面板宽度（px，含悬浮态）；同上。
    #[serde(default = "default_panel_width")]
    pub right_panel_width: f32,

    /// kitty keyboard protocol 支持开关（CSI > 1u / CSI ? u 协商）。默认
    /// 关闭：本端编码表是手写风险面，未经真实应用（fish/tmux）验证前不
    /// 默认开启；开启后应用经查询自动启用 disambiguate 层编码（Esc 与
    /// 修饰文本键转 CSI u）。
    #[serde(default)]
    pub kitty_keyboard: bool,

    /// Shell 集成（OSC 133 提示符标记 + OSC 7 cwd）：对本地 bash 会话经环境
    /// 变量注入 PROMPT_COMMAND/PS0 钩子（laterterm-local
    /// `shell_integration_env`）。默认开启——只影响 LaterTerm 内新开的本地
    /// bash 会话，零 rc 文件改动；best-effort：用户 ~/.bashrc 重赋值这两个
    /// 变量即静默失效（设置面板有提示文案，README 有 zsh/fish 自装片段）。
    #[serde(default = "default_true")]
    pub shell_integration: bool,

    /// 右侧工具面板是否图钉固定。默认固定（占布局宽度常驻）；
    /// 取消固定后转为悬浮自动隐藏（点终端收起，快捷键/标题栏按钮唤出）。
    #[serde(default = "default_true")]
    pub right_panel_pinned: bool,

    /// 终端背景不透明度：1.0 = 完全不透明（默认，绘制与旧版逐字节一致）；
    /// 允许 0.15~1.0，载入期 sanitize 钳制。低于 1.0 时窗口走透明合成，
    /// 窗口底色由 app 层根容器以主题 background 原色@不透明度承载。
    #[serde(default = "default_background_opacity")]
    pub background_opacity: f32,

    /// 背景模糊：background_opacity < 1.0 时请求窗口管理器/合成器模糊窗口
    /// 背后内容。Linux 仅 Wayland KDE blur 协议支持；X11 无此路径，按纯
    /// 透明显示（设置页有降级提示）。默认关闭。
    #[serde(default)]
    pub background_blur: bool,

    /// 接收目录；空 = ~/Downloads。
    pub downloads_dir: String,
}

fn default_true() -> bool {
    true
}

fn default_panel_width() -> f32 {
    240.0
}

fn default_background_opacity() -> f32 {
    1.0
}

/// 平台默认等宽字体：优先系统内置，开箱即用且观感与原生终端一致。
///
/// - macOS：Menlo 系统内置保证存在（SF Mono 家族名不可靠）；
/// - Windows：Cascadia Mono（Win11 内置；缺失时渲染层探测回退 Consolas）；
/// - Linux：`monospace` 别名恒可经 fontconfig 解析到发行版默认等宽。
///
/// 渲染层（laterterm-termview `measure_cell`）另有等宽探测兜底：配置的
/// family 缺失或非等宽时自动回退平台候选，故这里不必选「必然存在」的值。
#[allow(clippy::doc_markdown)] // 平台名按原文书写
pub fn default_font_family() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(target_os = "windows") {
        "Cascadia Mono"
    } else {
        "monospace"
    }
}

/// 0.5.x 前的硬编码默认字体。它依赖用户自装 Nerd Font，未安装时 GPUI 会
/// 静默逐字符回退（非等宽 advance），观感差于原生终端——已被平台内置
/// 默认取代；sanitize 把残留的该值迁移到 [`default_font_family`]。
///
/// 边界：FONT_PRESETS 仍保留 Nerd 字体供显式选择；迁移只覆盖「从未改过
/// 字体设置」的存量文件，显式选过 Nerd 字体的用户需重选一次。
const LEGACY_DEFAULT_FONT_FAMILY: &str = "JetBrainsMono Nerd Font";

impl Default for Appearance {
    fn default() -> Self {
        Self {
            font_family: default_font_family().into(),
            font_size: 13.0,
            // 1.2 行距读长日志更舒适；纯网格对齐不受影响（TUI 按单元格定位）
            line_height: 1.2,
            padding: 8.0,
            scrollback: 100_000,
            theme: DEFAULT_THEME.into(),
            ligatures: true,
            cursor_blink: true,
            cursor_style: CursorStyle::Block,
            smooth_scrolling: true,
            copy_on_select: true,
            confirm_multiline_paste: true,
            paste_enter_confirm: true,
            copy_toast: true,
            confirm_close_running: true,
            bell_notification: false,
            session_logging: false,
            record_command_history: true,
            history_auto_execute: true,
            left_panel_width: 240.0,
            right_panel_width: 240.0,
            kitty_keyboard: false,
            shell_integration: true,
            right_panel_pinned: true,
            background_opacity: 1.0,
            background_blur: false,
            font_fallbacks: Vec::new(),
            downloads_dir: String::new(),
        }
    }
}

impl Settings {
    /// 保留当前同名配置，迁移标记与条目在同一 settings.toml 中原子保存。
    pub fn migrate_legacy_servers(&mut self, legacy: servers::ServerStore) -> bool {
        if self.legacy_servers_migrated {
            return false;
        }
        // 旧 store 有条目才置位 + 落盘：空 store（首次安装/旧文件缺失）零迁移
        // 即不写盘——否则每个用默认 settings 构造视图的测试都会触发一次
        // Settings::save()（写死默认路径），在 XDG 隔离失效的环境里覆盖用户
        // 真实配置（macOS 曾中招，见 config_dir 注释）。置位语义 = 「见过旧
        // 数据」，同名单纯去重也置位，保住「删除后不复活」的原有保障。
        let had_legacy_data = !legacy.servers.is_empty();
        for entry in legacy.servers {
            let entry: servers::ServerEntry = entry.into();
            if let Some(entry) = entry.sanitized()
                && !self
                    .servers
                    .iter()
                    .any(|current| current.name == entry.name)
            {
                self.servers.push(entry);
            }
        }
        if had_legacy_data {
            self.legacy_servers_migrated = true;
        }
        had_legacy_data
    }

    pub fn upsert_command(&mut self, command: CommandTemplate) -> Result<()> {
        command.validate()?;
        if let Some(existing) = self
            .commands
            .iter_mut()
            .find(|item| item.name == command.name)
        {
            *existing = command;
        } else {
            self.commands.push(command);
        }
        Ok(())
    }

    pub fn remove_command(&mut self, name: &str) -> bool {
        let before = self.commands.len();
        self.commands.retain(|command| command.name != name);
        before != self.commands.len()
    }

    /// 新增或按名称替换触发器规则（upsert_command 同款）。
    pub fn upsert_trigger(&mut self, trigger: triggers::TriggerRule) -> Result<()> {
        trigger.validate()?;
        if let Some(existing) = self
            .triggers
            .iter_mut()
            .find(|item| item.name == trigger.name)
        {
            *existing = trigger;
        } else {
            self.triggers.push(trigger);
        }
        Ok(())
    }

    pub fn remove_trigger(&mut self, name: &str) -> bool {
        let before = self.triggers.len();
        self.triggers.retain(|trigger| trigger.name != name);
        before != self.triggers.len()
    }

    /// 新增或按名称替换 AI 配置（upsert_trigger 同款）；API Key 不入本结构，
    /// 由调用方写密钥环（laterterm-secrets `ai/{名称}`）。
    pub fn upsert_ai(&mut self, config: ai::AiConfig) -> Result<()> {
        config.validate()?;
        if let Some(existing) = self.ai.iter_mut().find(|item| item.name == config.name) {
            *existing = config;
        } else {
            self.ai.push(config);
        }
        Ok(())
    }

    pub fn remove_ai(&mut self, name: &str) -> bool {
        let before = self.ai.len();
        self.ai.retain(|config| config.name != name);
        before != self.ai.len()
    }

    /// 新增或按名称替换串口常用连接（upsert_command 同款，serial-design
    /// §6.1：`name` 是 `[[serial.connections]]` 的唯一键，同名原位覆盖）。
    /// 保存前归一化（sanitize 同口径：trim 名称/设备路径），空名拒绝——
    /// name 是唯一键，无键条目 upsert/删除都不可寻址。
    pub fn upsert_serial_connection(&mut self, mut connection: SerialConnection) -> Result<()> {
        connection.name = connection.name.trim().to_string();
        connection.device = connection.device.trim().to_string();
        if connection.name.is_empty() {
            return Err(anyhow::anyhow!("常用连接名称不能为空"));
        }
        if connection.device.is_empty() {
            return Err(anyhow::anyhow!("设备路径不能为空"));
        }
        if let Some(existing) = self
            .serial
            .connections
            .iter_mut()
            .find(|item| item.name == connection.name)
        {
            *existing = connection;
        } else {
            self.serial.connections.push(connection);
        }
        Ok(())
    }

    /// 按名称移除串口常用连接（remove_command 同款）。返回是否有条目被移除。
    pub fn remove_serial_connection(&mut self, name: &str) -> bool {
        let before = self.serial.connections.len();
        self.serial
            .connections
            .retain(|connection| connection.name != name);
        before != self.serial.connections.len()
    }

    pub fn command_shortcut_conflicts(&self) -> Vec<String> {
        commands::shortcut_conflicts(self.commands.iter().filter_map(|command| {
            command
                .shortcut
                .as_deref()
                .map(|shortcut| (command.name.as_str(), shortcut))
        }))
    }

    /// 新增或按名称替换 TOTP 条目；密钥本体由调用方负责写入密钥环。
    pub fn upsert_totp(&mut self, entry: totp::TotpEntry) -> Result<()> {
        entry.validate()?;
        if let Some(existing) = self.totp.iter_mut().find(|item| item.name == entry.name) {
            *existing = entry;
        } else {
            self.totp.push(entry);
        }
        Ok(())
    }

    pub fn remove_totp(&mut self, name: &str) -> bool {
        let before = self.totp.len();
        self.totp.retain(|entry| entry.name != name);
        before != self.totp.len()
    }

    /// 把加载中的 TOTP 条目元数据修正到合法范围；无法挽救的条目直接丢弃。
    fn sanitize_totp(&mut self) {
        self.totp.retain_mut(|entry| {
            entry.name = entry.name.trim().to_string();
            if entry.name.is_empty() {
                return false;
            }
            entry.digits = entry.digits.clamp(6, 8);
            entry.period = entry.period.clamp(1, 3600);
            true
        });
    }

    /// 工作流条目载入期归一化（trim/钳制/坏步骤丢步骤/坏条目丢条目），
    /// 见 workflows::sanitize_workflow。
    fn sanitize_workflows(&mut self) {
        self.workflows.retain_mut(workflows::sanitize_workflow);
    }

    /// AI 配置载入期归一化（trim/钳制 token 上限/丢空名条目与非法自定义头），
    /// 见 ai::sanitize_config。
    fn sanitize_ai(&mut self) {
        self.ai.retain_mut(ai::sanitize_config);
    }

    /// 新增或按名称替换工作流条目。
    pub fn upsert_workflow(&mut self, workflow: workflows::WorkflowEntry) -> Result<()> {
        workflow.validate()?;
        if let Some(existing) = self
            .workflows
            .iter_mut()
            .find(|item| item.name == workflow.name)
        {
            *existing = workflow;
        } else {
            self.workflows.push(workflow);
        }
        Ok(())
    }

    pub fn remove_workflow(&mut self, name: &str) -> bool {
        let before = self.workflows.len();
        self.workflows.retain(|workflow| workflow.name != name);
        before != self.workflows.len()
    }

    /// 新增或按名称替换服务器条目。
    pub fn upsert_server(&mut self, server: servers::ServerEntry) -> Result<()> {
        server.validate()?;
        if let Some(existing) = self
            .servers
            .iter_mut()
            .find(|item| item.name == server.name)
        {
            *existing = server;
        } else {
            self.servers.push(server);
        }
        Ok(())
    }

    pub fn remove_server(&mut self, name: &str) -> bool {
        let before = self.servers.len();
        self.servers.retain(|server| server.name != name);
        before != self.servers.len()
    }

    /// shell 字段载入期校验：非法值归 None（回退动态默认），不让坏值活到
    /// spawn 期才炸（LocalSession::spawn 失败是 .expect panic）。
    ///
    /// 结构性规则与 laterterm-local 的 `is_valid_shell_path` 一致——config
    /// 不依赖 laterterm-local（避免反向引入 portable-pty），谓词在此复制一份，
    /// 两处修改必须同步。残余风险（路径存在但非可执行文件）与 $SHELL 注入
    /// 路径风险相同，v1 不做 exists 校验（测试环境路径不稳定）。
    fn sanitize_shell(&mut self) {
        self.shell = self
            .shell
            .take()
            .map(|shell| shell.trim().to_string())
            .filter(|shell| is_valid_shell_path(shell));
    }

    /// 修正加载中的连接信息；错误快捷键保留原值供用户修正。
    ///
    /// 跳板引用（jump）单独走全表清理：格式非法、悬空、成环、超深一律断链
    /// 保条目——这是载入期兜底，坏引用不会一直存活到连接期才暴露。
    /// 返回被清理引用的条目名清单（供 `Settings::load` 向用户回报）。
    fn sanitize_servers(&mut self) -> Vec<String> {
        self.servers.retain_mut(|server| {
            server.name = server.name.trim().to_string();
            server.host = server.host.trim().to_string();
            server.username = server.username.trim().to_string();
            server.note = server.note.trim().to_string();
            // 分组宽容归一化：坏分组降级 None，绝不因分组丢条目
            server.group = servers::normalize_group(server.group.as_deref());
            // 隧道值级归一化：坏隧道具名 eprintln 丢弃，条目保留
            servers::normalize_tunnels(server);
            if let Some(key_path) = &server.key_path {
                let trimmed = key_path.trim().to_string();
                server.key_path = (!trimmed.is_empty()).then_some(trimmed);
            }
            if server.validate_connection().is_err() {
                return false;
            }
            server.warn_invalid_shortcut();
            true
        });
        servers::clear_broken_jump_refs(&mut self.servers)
    }

    /// 重命名服务器后改写所有指向旧名的跳板引用（按名引用随改名同步，
    /// 跨机器改名断链由导入侧悬空清理兜底）。
    pub fn retarget_jump_refs(&mut self, old: &str, new: &str) {
        for server in &mut self.servers {
            if server.jump.as_deref() == Some(old) {
                server.jump = Some(new.to_string());
            }
        }
    }

    /// 用户配置目录下的设置文件路径。
    pub fn default_path() -> Option<PathBuf> {
        Some(config_dir()?.join(APP_DIR).join(SETTINGS_FILE))
    }
    /// 从指定路径加载设置；文件不存在时返回默认值（首次运行）。
    ///
    /// 解析失败会向上抛错，由调用方决定回退策略——避免把用户手改坏的
    /// 文件在下次保存时无声覆盖。
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("读取设置失败: {}", path.display()))?;
        let mut settings: Settings =
            toml::from_str(&raw).with_context(|| format!("解析设置失败: {}", path.display()))?;
        settings.appearance.sanitize();
        settings.quake.sanitize();
        settings.reconnect.sanitize();
        settings.tool_tabs.sanitize();
        settings.serial.sanitize();
        settings.sanitize_totp();
        settings.sanitize_workflows();
        settings.sanitize_ai();
        settings.ai_tools.sanitize();
        let cleared_jumps = settings.sanitize_servers();
        // 载入期可见回报：措辞与导入侧（workspace「无效跳板引用已清除 N（…）」）
        // 一致。启动早于 UI、无通知通道，沿用 eprintln 先例（解析失败告警、
        // 快捷键无效告警同款）。
        if !cleared_jumps.is_empty() {
            eprintln!(
                "无效跳板引用已清除 {}（{}）",
                cleared_jumps.len(),
                cleared_jumps.join("、")
            );
        }
        settings.sanitize_shell();
        Ok(settings)
    }

    /// 从默认路径加载；任何失败回退默认值并告警（启动路径不能被坏文件卡死）。
    pub fn load_or_default() -> Self {
        match Self::default_path() {
            Some(path) => Self::load(&path).unwrap_or_else(|error| {
                eprintln!("{error}，使用默认设置");
                Self::default()
            }),
            None => {
                eprintln!("无法定位用户配置目录，使用默认设置");
                Self::default()
            }
        }
    }

    /// 原子保存到指定路径（临时文件 + rename），自动创建父目录。
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建配置目录失败: {}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).context("序列化设置失败")?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, body).with_context(|| format!("写入设置失败: {}", tmp.display()))?;
        // Windows 上 rename 不能覆盖已有文件，先移除再改名；Linux rename 本身原子。
        #[cfg(target_os = "windows")]
        if path.exists() {
            std::fs::remove_file(path)
                .with_context(|| format!("移除旧设置失败: {}", path.display()))?;
        }
        std::fs::rename(&tmp, path)
            .with_context(|| format!("替换设置文件失败: {}", path.display()))?;
        Ok(())
    }

    /// 保存到默认路径；失败只告警不打断 UI。
    pub fn save(&self) {
        if let Some(path) = Self::default_path()
            && let Err(error) = self.save_to(&path)
        {
            eprintln!("{error:#}");
        }
    }

    /// 首次运行时生成默认配置文件，方便用户发现并手改。
    ///
    /// 返回是否真正创建（文件已存在则不动，坏文件也不会被覆盖）。
    pub fn ensure_settings_file(&self) -> bool {
        match Self::default_path() {
            Some(path) if !path.exists() => self.save_to(&path).is_ok(),
            _ => false,
        }
    }
}

impl Appearance {
    /// 把越界数值拉回面板允许的范围，防止坏文件产生 0 号字 / 负行高。
    pub fn sanitize(&mut self) {
        self.font_size = self.font_size.clamp(8.0, 32.0);
        self.line_height = self.line_height.clamp(0.8, 2.0);
        self.padding = self.padding.clamp(0.0, 24.0);
        self.scrollback = self.scrollback.clamp(1_000, 1_000_000);
        // 背景不透明度下限 0.15：再低终端内容基本不可读，只留微弱剪影。
        // clamp 不拦 NaN（TOML 规范支持 nan 字面量），先 is_finite 兜底回
        // 默认不透明，否则 NaN 会让下游 <1.0 / >=1.0 判定双双落空、渲染
        // 极性分裂（透明口径画不透明底、alpha 位算出 0）。
        if !self.background_opacity.is_finite() {
            self.background_opacity = 1.0;
        }
        self.background_opacity = self.background_opacity.clamp(0.15, 1.0);
        if self.font_family.trim().is_empty()
            || self.font_family.trim() == LEGACY_DEFAULT_FONT_FAMILY
        {
            // 空值 + 旧硬编码默认值都归位到平台内置字体：旧值依赖用户自装
            // Nerd Font，未装时渲染回退观感差（见 LEGACY_DEFAULT_FONT_FAMILY）。
            self.font_family = Self::default().font_family;
        }
        self.theme = self.theme.trim().to_string();
        if self.theme.is_empty() {
            self.theme = DEFAULT_THEME.into();
        }
        self.font_fallbacks = self
            .font_fallbacks
            .iter()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
    }
}

/// 应用配置目录（`<配置目录>/laterterm`），用于文件监听等。
pub fn app_config_dir() -> Option<PathBuf> {
    Some(config_dir()?.join(APP_DIR))
}

/// 应用状态目录（`<状态目录>/laterterm`），存放会话日志等可再生数据——
/// 与 settings.toml（用户配置、应随备份迁移）区分：状态目录删了可重建。
pub fn app_state_dir() -> Option<PathBuf> {
    Some(state_dir()?.join(APP_DIR))
}

/// 平台状态目录（Linux/macOS 遵循 XDG Base Directory 的 state 规范）。
/// 与 [`config_dir`] 同构：Linux/macOS 读绝对 `XDG_STATE_HOME`（校验同口径），
/// Linux 回落 `~/.local/state`；Windows 无 state 惯例，按配置目录同源处理。
fn state_dir() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        if let Some(xdg) = std::env::var_os("XDG_STATE_HOME")
            && Path::new(&xdg).is_absolute()
        {
            return Some(PathBuf::from(xdg));
        }
        home_dir().map(|home| home.join(".local").join("state"))
    }

    #[cfg(target_os = "macos")]
    {
        // 与 config_dir 的 XDG 隔离口径一致（gate.sh 同时设两个变量）。
        if let Some(xdg) = std::env::var_os("XDG_STATE_HOME")
            && Path::new(&xdg).is_absolute()
        {
            return Some(PathBuf::from(xdg));
        }
        home_dir().map(|home| home.join("Library").join("Application Support"))
    }

    #[cfg(target_os = "windows")]
    {
        return std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// 平台配置目录（Linux/macOS 遵循绝对 `XDG_CONFIG_HOME`，回落各自惯例目录）。
fn config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && Path::new(&xdg).is_absolute()
        {
            return Some(PathBuf::from(xdg));
        }
        home_dir().map(|home| home.join(".config"))
    }

    #[cfg(target_os = "macos")]
    {
        // 显式设置绝对 XDG_CONFIG_HOME 时与 Linux 同口径遵从：script/gate.sh
        // 靠它隔离测试（此前 macOS 不读该变量，隔离空转，测试会读写真实
        // 配置目录并曾把用户 settings.toml 覆盖成默认值）。常规 macOS 运行
        // 不设此变量，仍走 Application Support。
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && Path::new(&xdg).is_absolute()
        {
            return Some(PathBuf::from(xdg));
        }
        home_dir().map(|home| home.join("Library").join("Application Support"))
    }

    #[cfg(target_os = "windows")]
    {
        return std::env::var_os("APPDATA").map(PathBuf::from);
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// shell 路径结构性校验：非空、无控制字符/引号、绝对路径。
/// 与 laterterm-local 的 `is_valid_shell_path` 规则一致（见 sanitize_shell 注释）。
fn is_valid_shell_path(value: &str) -> bool {
    !value.is_empty()
        && !value
            .chars()
            .any(|character| character.is_control() || matches!(character, '\'' | '"'))
        && Path::new(value).is_absolute()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_settings_path(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "laterterm-config-test-{name}-{}.toml",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn partial_file_fills_defaults() {
        let raw = "[appearance]\nfont_size = 15.0\n";
        let settings: Settings = toml::from_str(raw).unwrap();
        assert_eq!(settings.appearance.font_size, 15.0);
        assert_eq!(settings.appearance.font_family, default_font_family());
        assert_eq!(settings.appearance.scrollback, 100_000);
    }

    #[test]
    fn panel_shortcuts_default_when_legacy_settings_omit_them() {
        for raw in ["", "[appearance]\nfont_size = 15.0\n", "[shortcuts]\n"] {
            let settings: Settings = toml::from_str(raw).unwrap();
            assert_eq!(settings.shortcuts, PanelShortcuts::default());
            assert_eq!(settings.shortcuts.commands_panel, None);
            assert_eq!(settings.shortcuts.servers_panel, None);
            settings.shortcuts.validate().unwrap();
            let saved = toml::to_string_pretty(&settings).unwrap();
            assert_eq!(toml::from_str::<Settings>(&saved).unwrap(), settings);
        }
        for raw in [
            "[shortcuts]\ncommands_panel = 'ctrl+shift+k'\n",
            "[shortcuts]\nservers_panel = 'ctrl+shift+s'\n",
            // 内置动作覆盖：反序列化 + 校验 + round-trip
            "[shortcuts]\nsearch = 'ctrl+shift+g'\n",
            "[shortcuts]\nnew_tab = 'ctrl+alt+t'\nclose_pane = 'ctrl+alt+w'\n",
        ] {
            let settings: Settings = toml::from_str(raw).unwrap();
            assert_ne!(settings.shortcuts, PanelShortcuts::default());
            settings.shortcuts.validate().unwrap();
            let saved = toml::to_string_pretty(&settings).unwrap();
            assert_eq!(toml::from_str::<Settings>(&saved).unwrap(), settings);
        }
    }

    /// `[tool_tabs]` 旧文件缺省 → 全关（可选页签默认隐藏，命令/服务器
    /// 常驻不进配置）；显式勾选反序列化 + round-trip。
    #[test]
    fn tool_tabs_default_hidden_and_round_trips() {
        for raw in ["", "[appearance]\nfont_size = 15.0\n"] {
            let settings: Settings = toml::from_str(raw).unwrap();
            assert_eq!(settings.tool_tabs, ToolTabsSettings::default());
            assert!(!settings.tool_tabs.totp && !settings.tool_tabs.history);
        }
        let settings: Settings = toml::from_str("[tool_tabs]\ntotp = true\nai = true\n").unwrap();
        assert!(settings.tool_tabs.totp && settings.tool_tabs.ai);
        assert!(!settings.tool_tabs.workflows && !settings.tool_tabs.history);
        let saved = toml::to_string_pretty(&settings).unwrap();
        assert_eq!(toml::from_str::<Settings>(&saved).unwrap(), settings);
    }

    #[test]
    fn panel_shortcuts_validate_using_normalizer_without_rewriting_text() {
        let shortcuts = PanelShortcuts {
            commands_panel: Some("  Control + Shift + K  ".into()),
            servers_panel: Some(" Super + Alt + S ".into()),
            ..Default::default()
        };
        let original = shortcuts.clone();
        shortcuts.validate().unwrap();
        assert_eq!(shortcuts, original);
        assert_eq!(
            normalize_shortcut(shortcuts.commands_panel.as_deref().unwrap()).unwrap(),
            "ctrl+shift+k"
        );
        assert_eq!(
            normalize_shortcut(shortcuts.servers_panel.as_deref().unwrap()).unwrap(),
            "alt+cmd+s"
        );
    }

    #[test]
    fn panel_shortcuts_reject_each_invalid_override_without_rewriting_it() {
        for shortcut in ["", "   ", "ctrl", "ctrl+control+k", "alt++k", "unknown+k"] {
            for shortcuts in [
                PanelShortcuts {
                    commands_panel: Some(shortcut.into()),
                    ..Default::default()
                },
                PanelShortcuts {
                    servers_panel: Some(shortcut.into()),
                    ..Default::default()
                },
                PanelShortcuts {
                    zoom_pane: Some(shortcut.into()),
                    ..Default::default()
                },
            ] {
                let original = shortcuts.clone();
                assert!(shortcuts.validate().is_err(), "{shortcuts:?}");
                assert_eq!(shortcuts, original);
            }
        }
    }

    // 窗格缩放（zoom_pane）：解析 / 校验 / 默认 None 三例——None = 默认
    // ctrl+shift+z 由 app 层 effective_zoom_shortcut 回落，配置侧只存 override。
    #[test]
    fn zoom_pane_parses_override_and_defaults_to_none() {
        for raw in ["", "[appearance]\nfont_size = 15.0\n", "[shortcuts]\n"] {
            let settings: Settings = toml::from_str(raw).unwrap();
            assert_eq!(settings.shortcuts.zoom_pane, None, "旧配置缺字段 = 默认键");
        }
        let settings: Settings = toml::from_str("[shortcuts]\nzoom_pane = 'ctrl+alt+z'\n").unwrap();
        assert_eq!(settings.shortcuts.zoom_pane.as_deref(), Some("ctrl+alt+z"));
        settings.shortcuts.validate().unwrap();
        // 保存往返：override 原文（含空格大小写）不清洗不丢失
        let saved = toml::to_string_pretty(&settings).unwrap();
        assert_eq!(toml::from_str::<Settings>(&saved).unwrap(), settings);
    }

    #[test]
    fn zoom_pane_validate_uses_normalizer() {
        PanelShortcuts {
            zoom_pane: Some("  Ctrl + Shift + Z  ".into()),
            ..Default::default()
        }
        .validate()
        .unwrap();
        assert_eq!(
            normalize_shortcut("  Ctrl + Shift + Z  ").unwrap(),
            "ctrl+shift+z"
        );
    }

    // AI 助手面板（ai_panel）：默认 None（不占默认键）+ 改绑往返 + 校验
    // 走统一归一化器（非法绑定保存期即拒）。
    #[test]
    fn ai_panel_defaults_unbound_and_roundtrips_override() {
        for raw in ["", "[appearance]\nfont_size = 15.0\n", "[shortcuts]\n"] {
            let settings: Settings = toml::from_str(raw).unwrap();
            assert_eq!(settings.shortcuts.ai_panel, None, "旧配置缺字段 = 未绑定");
        }
        let settings: Settings =
            toml::from_str("[shortcuts]\nai_panel = 'Ctrl + Alt + A'\n").unwrap();
        assert_eq!(
            settings.shortcuts.ai_panel.as_deref(),
            Some("Ctrl + Alt + A")
        );
        settings.shortcuts.validate().unwrap();
        // 保存往返：override 原文（含空格大小写）不清洗不丢失
        let saved = toml::to_string_pretty(&settings).unwrap();
        assert_eq!(toml::from_str::<Settings>(&saved).unwrap(), settings);
        // 非法绑定：validate 拒绝且不清洗原文
        let invalid: Settings = toml::from_str("[shortcuts]\nai_panel = 'ctrl'\n").unwrap();
        assert!(invalid.shortcuts.validate().is_err());
    }

    /// shell_integration：旧配置缺字段自动得 true（serde default），显式
    /// false 保存往返不丢。
    #[test]
    fn shell_integration_defaults_on_and_roundtrips() {
        let settings: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(
            settings.appearance.shell_integration,
            "旧配置缺字段 = 默认开"
        );
        let settings: Settings =
            toml::from_str("[appearance]\nshell_integration = false\n").unwrap();
        assert!(!settings.appearance.shell_integration);
        let saved = toml::to_string_pretty(&settings).unwrap();
        assert_eq!(toml::from_str::<Settings>(&saved).unwrap(), settings);
    }

    #[test]
    fn settings_load_save_preserves_panel_and_legacy_shortcut_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let raw = r#"
[shortcuts]
commands_panel = "  Control + Shift + K  "
servers_panel = "   "

[[commands]]
name = "命令"
template = "pwd"
shortcut = "  Ctrl + Shift + L  "

[[totp]]
name = "动态码"
shortcut = "   "

[[servers]]
name = "服务器"
host = "example.com"
username = "ops"
shortcut = "  legacy shortcut  "
"#;
        std::fs::write(&path, raw).unwrap();
        let settings = Settings::load(&path).unwrap();
        settings.save_to(&path).unwrap();
        let original: toml::Value = toml::from_str(raw).unwrap();
        let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.get("shortcuts"), original.get("shortcuts"));
        for collection in ["commands", "totp", "servers"] {
            assert_eq!(
                saved[collection][0]["shortcut"], original[collection][0]["shortcut"],
                "{collection} 的历史快捷键必须保留原值"
            );
        }
        assert_eq!(Settings::load(&path).unwrap(), settings);
    }

    #[test]
    fn load_missing_file_returns_defaults() {
        let path = temp_settings_path("missing");
        let settings = Settings::load(&path).unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn load_sanitizes_out_of_range_values() {
        let path = temp_settings_path("sanitize");
        std::fs::write(
            &path,
            "[appearance]\nfont_size = 3.0\nline_height = 9.0\npadding = -5.0\nscrollback = 0\nfont_family = \"  \"\n",
        )
        .unwrap();
        let settings = Settings::load(&path).unwrap();
        let appearance = settings.appearance;
        assert_eq!(appearance.font_size, 8.0);
        assert_eq!(appearance.line_height, 2.0);
        assert_eq!(appearance.padding, 0.0);
        assert_eq!(appearance.scrollback, 1_000);
        assert_eq!(appearance.font_family, default_font_family());
    }

    /// 旧硬编码默认值（依赖自装 Nerd Font）在载入期迁移到平台内置字体；
    /// 显式自定义值不受迁移影响。
    #[test]
    fn load_migrates_legacy_default_font_family() {
        let path = temp_settings_path("legacy-font");
        std::fs::write(
            &path,
            format!("[appearance]\nfont_family = \"{LEGACY_DEFAULT_FONT_FAMILY}\"\n"),
        )
        .unwrap();
        let settings = Settings::load(&path).unwrap();
        assert_eq!(settings.appearance.font_family, default_font_family());

        let custom = temp_settings_path("custom-font");
        std::fs::write(
            &custom,
            "[appearance]\nfont_family = \"JetBrainsMono Nerd Font Mono\"\n",
        )
        .unwrap();
        let settings = Settings::load(&custom).unwrap();
        assert_eq!(
            settings.appearance.font_family,
            "JetBrainsMono Nerd Font Mono"
        );
    }

    #[test]
    fn save_then_load_roundtrips() {
        let path = temp_settings_path("roundtrip");
        let mut settings = Settings::default();
        settings.appearance.font_size = 16.0;
        settings.appearance.scrollback = 50_000;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(settings, loaded);
        // 原子写不应留下临时文件
        assert!(!path.with_extension("toml.tmp").exists());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn font_options_roundtrip_and_defaults() {
        // 旧版文件缺 ligatures/font_fallbacks 字段也能读出默认值
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.appearance.ligatures);
        assert!(legacy.appearance.font_fallbacks.is_empty());

        let path = temp_settings_path("font-options");
        let mut settings = Settings::default();
        settings.appearance.ligatures = false;
        settings.appearance.font_fallbacks = vec![
            " Sarasa Mono SC ".into(),
            "".into(),
            "Noto Sans Mono CJK SC".into(),
        ];
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert!(!loaded.appearance.ligatures);
        // sanitize 应去空白、丢空项
        assert_eq!(
            loaded.appearance.font_fallbacks,
            vec!["Sarasa Mono SC", "Noto Sans Mono CJK SC"]
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cursor_and_smooth_scrolling_defaults_and_false_roundtrip() {
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.appearance.cursor_blink);
        assert!(legacy.appearance.smooth_scrolling);

        let path = temp_settings_path("scroll-options");
        let mut settings = Settings::default();
        settings.appearance.cursor_blink = false;
        settings.appearance.smooth_scrolling = false;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert!(!loaded.appearance.cursor_blink);
        assert!(!loaded.appearance.smooth_scrolling);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn copy_on_select_defaults_and_false_roundtrip() {
        // 旧 settings.toml 缺 copy_on_select 字段 → serde 补默认 true
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.appearance.copy_on_select);

        // 显式关闭后 roundtrip 保持 false
        let path = temp_settings_path("copy-on-select");
        let mut settings = Settings::default();
        settings.appearance.copy_on_select = false;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert!(!loaded.appearance.copy_on_select);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn right_panel_pinned_defaults_and_false_roundtrip() {
        // 旧 settings.toml 缺 right_panel_pinned 字段 → serde 补默认 true（固定）
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.appearance.right_panel_pinned);

        // 取消固定（自动隐藏模式）后 roundtrip 保持 false
        let path = temp_settings_path("right-panel-pinned");
        let mut settings = Settings::default();
        settings.appearance.right_panel_pinned = false;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert!(!loaded.appearance.right_panel_pinned);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn background_opacity_and_blur_defaults_roundtrip_and_clamp() {
        // 旧 settings.toml 缺 background_opacity/background_blur 字段
        // → serde 补默认 1.0 / false（与透明功能上线前的绘制逐字节一致）
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert_eq!(legacy.appearance.background_opacity, 1.0);
        assert!(!legacy.appearance.background_blur);

        // 显式值 roundtrip：0.7 + 模糊开，保存/加载相等
        let path = temp_settings_path("background-opacity");
        let mut settings = Settings::default();
        settings.appearance.background_opacity = 0.7;
        settings.appearance.background_blur = true;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.appearance.background_opacity, 0.7);
        assert!(loaded.appearance.background_blur);

        // 越界钳制：手改坏值载入期 sanitize 拉回 0.15~1.0
        std::fs::write(
            &path,
            "[appearance]\nbackground_opacity = 0.01\nbackground_blur = true\n",
        )
        .unwrap();
        let clamped = Settings::load(&path).unwrap();
        assert_eq!(clamped.appearance.background_opacity, 0.15);
        assert!(clamped.appearance.background_blur);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn background_opacity_nan_falls_back_to_opaque() {
        // TOML 规范支持 nan 字面量：clamp 不拦 NaN（比较恒 false），
        // sanitize 必须 is_finite 兜底，否则下游透明判定极性分裂。
        // sanitize 在 load 流程内执行，走临时文件路径验证。
        let path = temp_settings_path("background-opacity-nan");
        std::fs::write(&path, "[appearance]\nbackground_opacity = nan\n").unwrap();
        let nan = Settings::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(nan.appearance.background_opacity.is_finite());
        assert_eq!(nan.appearance.background_opacity, 1.0);
    }

    #[test]
    fn paste_and_toast_flags_default_true_and_false_roundtrip() {
        // 旧 settings.toml 缺 confirm_multiline_paste/copy_toast/paste_enter_confirm
        // 字段 → serde 补默认 true
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.appearance.confirm_multiline_paste);
        assert!(legacy.appearance.copy_toast);
        assert!(legacy.appearance.paste_enter_confirm);

        // 显式关闭后 roundtrip 保持 false（不会被默认值覆盖）
        let path = temp_settings_path("paste-toast-flags");
        let mut settings = Settings::default();
        settings.appearance.confirm_multiline_paste = false;
        settings.appearance.copy_toast = false;
        settings.appearance.paste_enter_confirm = false;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert!(!loaded.appearance.confirm_multiline_paste);
        assert!(!loaded.appearance.copy_toast);
        assert!(!loaded.appearance.paste_enter_confirm);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn confirm_close_running_defaults_true_and_false_roundtrip() {
        // 旧 settings.toml 缺 confirm_close_running 字段 → serde 补默认 true（开启确认）
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.appearance.confirm_close_running);

        // 显式关闭后 roundtrip 保持 false（不会被默认值覆盖）
        let path = temp_settings_path("confirm-close-running");
        let mut settings = Settings::default();
        settings.appearance.confirm_close_running = false;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert!(!loaded.appearance.confirm_close_running);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn session_logging_defaults_off_and_false_roundtrip() {
        // 旧 settings.toml 缺 session_logging 字段 → serde 补默认 false：
        // 日志含终端输出（回显型密码提示可能入盘），全局默认必须收敛在「关」
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(!legacy.appearance.session_logging);

        // 显式开启后 roundtrip 保持 true（不会被默认值覆盖）
        let path = temp_settings_path("session-logging");
        let mut settings = Settings::default();
        settings.appearance.session_logging = true;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert!(loaded.appearance.session_logging);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn record_command_history_defaults_on_and_false_roundtrip() {
        // 旧 settings.toml 缺 record_command_history 字段 → serde 补默认 true：
        // 命令历史是 shell 的默认行为，且无回显输入已被结构性排除、文件 0600
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.appearance.record_command_history);
        assert!(legacy.appearance.history_auto_execute);
        assert!(Appearance::default().record_command_history);

        // 显式关闭后 roundtrip 保持 false（不会被默认值覆盖）
        let path = temp_settings_path("record-command-history");
        let mut settings = Settings::default();
        settings.appearance.record_command_history = false;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert!(!loaded.appearance.record_command_history);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn triggers_crud_upsert_remove_and_toml_roundtrip() {
        // 旧 settings.toml 缺 [[triggers]] 段 → 空表（不缺字段报错）
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.triggers.is_empty());

        // upsert 按名替换 + remove 删除（commands 同款语义）
        let mut settings = Settings::default();
        settings
            .upsert_trigger(triggers::TriggerRule {
                name: "错误".into(),
                pattern: "ERROR".into(),
                action: triggers::TriggerAction::Highlight,
                enabled: true,
            })
            .unwrap();
        settings
            .upsert_trigger(triggers::TriggerRule {
                name: "错误".into(),
                pattern: "FATAL".into(),
                action: triggers::TriggerAction::Notify,
                enabled: false,
            })
            .unwrap();
        assert_eq!(settings.triggers.len(), 1);
        assert_eq!(settings.triggers[0].pattern, "FATAL");
        assert!(!settings.triggers[0].enabled);
        assert!(
            settings
                .upsert_trigger(triggers::TriggerRule::default())
                .is_err()
        );
        assert!(settings.remove_trigger("错误"));
        assert!(!settings.remove_trigger("错误"));

        // TOML roundtrip：动作小写、未知动作兜底 Notify（triggers.rs 内已单测）
        let path = temp_settings_path("triggers");
        settings
            .upsert_trigger(triggers::TriggerRule {
                name: "完成".into(),
                pattern: "构建完成".into(),
                action: triggers::TriggerAction::Notify,
                enabled: true,
            })
            .unwrap();
        settings.save_to(&path).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("[[triggers]]"), "{body}");
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.triggers, settings.triggers);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn ai_crud_upsert_remove_and_toml_roundtrip() {
        // 旧 settings.toml 缺 [[ai]] 段 → 空表（不缺字段报错）
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.ai.is_empty());

        // upsert 按名替换 + remove 删除（triggers 同款语义）
        let mut settings = Settings::default();
        settings
            .upsert_ai(ai::AiConfig {
                name: "主力".into(),
                model: "gpt-4o-mini".into(),
                ..Default::default()
            })
            .unwrap();
        settings
            .upsert_ai(ai::AiConfig {
                name: "主力".into(),
                provider: ai::AiProvider::Anthropic,
                model: "claude-sonnet".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(settings.ai.len(), 1);
        assert_eq!(settings.ai[0].provider, ai::AiProvider::Anthropic);
        assert!(settings.remove_ai("主力"));
        assert!(!settings.remove_ai("主力"));
        // 空名 Default 条目在 upsert 即拒绝（TriggerRule 同款）
        assert!(settings.upsert_ai(ai::AiConfig::default()).is_err());

        // TOML roundtrip：provider 字符串、自定义头二元组数组、无任何密钥字段
        let path = temp_settings_path("ai");
        settings
            .upsert_ai(ai::AiConfig {
                name: "主力".into(),
                provider: ai::AiProvider::Anthropic,
                endpoint: "https://relay.example.com".into(),
                model: "claude-sonnet".into(),
                context_window: 200_000,
                max_output_tokens: 8192,
                proxy: "http://127.0.0.1:7890".into(),
                custom_headers: vec![("X-Team-Route".into(), "cn-north".into())],
                enabled: true,
            })
            .unwrap();
        settings.save_to(&path).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("[[ai]]"), "{body}");
        assert!(body.contains("provider = \"anthropic\""), "{body}");
        assert!(
            !body.contains("api_key") && !body.contains("key ="),
            "密钥不允许进 TOML: {body}"
        );
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.ai, settings.ai);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn ai_load_falls_back_unknown_provider_and_sanitizes_entries() {
        // 手改坏文件：未知 provider 兜底 Unknown；坏条目（空名）整条丢弃；
        // 存活条目 trim + token 钳制 + 保留头/控制字符头剔除
        let path = temp_settings_path("ai-sanitize");
        std::fs::write(
            &path,
            r#"
[[ai]]
name = "  正常  "
provider = "gemini"
model = "  m  "
context_window = 99999999
max_output_tokens = 0
custom_headers = [[" authorization ", "hijack"], ["  ", "empty"], ["X-Ok", "bad\r\n"], ["  X-Trim  ", "kept"]]

[[ai]]
name = "   "

[[ai]]
name = "备胎"
provider = "anthropic"
model = "claude"
"#,
        )
        .unwrap();
        let settings = Settings::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(settings.ai.len(), 2, "空名条目应整条丢弃");
        let first = &settings.ai[0];
        assert_eq!(first.provider, ai::AiProvider::Unknown, "坏 provider 兜底");
        assert_eq!(first.name, "正常");
        assert_eq!(first.model, "m");
        assert_eq!(first.context_window, ai::MAX_TOKEN_LIMIT, "上限钳制");
        assert_eq!(first.max_output_tokens, 1, "0 钳到 1（非合法语义）");
        assert_eq!(first.custom_headers, vec![("X-Trim".into(), "kept".into())]);
        assert_eq!(settings.ai[1].provider, ai::AiProvider::Anthropic);
    }

    #[test]
    fn cursor_style_defaults_roundtrip_and_unknown_falls_back() {
        // 旧文件缺 cursor_style 字段 → 容器级 serde(default) 得 Block
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert_eq!(legacy.appearance.cursor_style, CursorStyle::Block);

        // 合法值 roundtrip：TOML 输出 lowercase，保存/加载相等
        let path = temp_settings_path("cursor-style");
        let mut settings = Settings::default();
        settings.appearance.cursor_style = CursorStyle::Underline;
        settings.save_to(&path).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("cursor_style = \"underline\""), "{body}");
        assert_eq!(Settings::load(&path).unwrap(), settings);

        // 手改坏值：serde(other) 兜底为 Block，整份配置不解析失败
        let patched: Settings = toml::from_str("[appearance]\ncursor_style = \"wave\"\n").unwrap();
        assert_eq!(patched.appearance.cursor_style, CursorStyle::Block);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn reconnect_defaults_true_and_max_attempts_clamped() {
        // 旧 settings.toml 缺 [reconnect] 段 → 默认开 + 3 次（重连开关默认开）
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(legacy.reconnect.enabled);
        assert_eq!(legacy.reconnect.max_attempts, 3);

        // 显式值 roundtrip
        let path = temp_settings_path("reconnect");
        let mut settings = Settings::default();
        settings.reconnect.enabled = false;
        settings.reconnect.max_attempts = 7;
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert!(!loaded.reconnect.enabled);
        assert_eq!(loaded.reconnect.max_attempts, 7);

        // 越界钳制：0 保留（只提示不重试的合法语义），天文数字拉回 10
        std::fs::write(&path, "[reconnect]\nenabled = true\nmax_attempts = 999\n").unwrap();
        let clamped = Settings::load(&path).unwrap();
        assert!(clamped.reconnect.enabled);
        assert_eq!(clamped.reconnect.max_attempts, 10);
        std::fs::write(&path, "[reconnect]\nmax_attempts = 0\n").unwrap();
        let zero = Settings::load(&path).unwrap();
        assert_eq!(zero.reconnect.max_attempts, 0);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn quake_defaults_roundtrip_and_unknown_fields_tolerated() {
        // 旧文件缺 [quake] 段 → Quake 惯例默认：未启用、失焦自动收起
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert!(!legacy.quake.enabled);
        assert!(legacy.quake.auto_hide_on_blur);

        // 显式 false 值保存/加载相等（不会被默认值覆盖）
        let path = temp_settings_path("quake");
        let mut settings = Settings::default();
        settings.quake.enabled = true;
        settings.quake.auto_hide_on_blur = false;
        settings.save_to(&path).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("[quake]"), "{body}");
        assert!(body.contains("auto_hide_on_blur = false"), "{body}");
        assert_eq!(Settings::load(&path).unwrap(), settings);

        // [quake] 内出现未知字段（未来版本新增）不破坏整份文件解析
        let forward: Settings =
            toml::from_str("[quake]\nenabled = true\nfuture_field = 42\n").unwrap();
        assert!(forward.quake.enabled);
        assert!(forward.quake.auto_hide_on_blur);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn shell_defaults_roundtrip_and_bad_values_sanitize_to_none() {
        // 旧文件缺 shell 字段 → 容器级 serde(default) 得 None（跟随 $SHELL 动态解析）
        let legacy: Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert_eq!(legacy.shell, None);

        // 合法值 roundtrip：TOML 输出顶层 shell 行，保存/加载相等
        let path = temp_settings_path("shell");
        let settings = Settings {
            shell: Some("/usr/bin/fish".into()),
            ..Default::default()
        };
        settings.save_to(&path).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("shell = \"/usr/bin/fish\""), "{body}");
        assert_eq!(Settings::load(&path).unwrap(), settings);
        // 原子写不应留下临时文件
        assert!(!path.with_extension("toml.tmp").exists());

        // 手改坏值：raw 写在 [appearance] 之前的顶层键（若拼进表内会被 serde
        // 当未知字段忽略，断言恒真——2026-11-06 修正）。from_str 不跑 sanitize
        // （只在 Settings::load 调用），故分两步：先钉坏值确实解析进顶层
        // shell 字段（防测试与 sanitize 路径脱钩），再走完整 load 钉 sanitize 生效。
        for (raw, value) in [
            ("shell = \"bash -l\"\n", "bash -l"), // 带参数——不是纯路径
            ("shell = \"\"\n", ""),               // 空串
            ("shell = \"relative/sh\"\n", "relative/sh"), // 相对路径
            ("shell = \"/bin/sh' -x\"\n", "/bin/sh' -x"), // 引号注入
        ] {
            let body = format!("{raw}[appearance]\nfont_size = 14.0\n");
            let parsed: Settings = toml::from_str(&body).unwrap();
            assert_eq!(
                parsed.shell.as_deref(),
                Some(value),
                "坏值应落在顶层 shell 键: {raw}"
            );
            std::fs::write(&path, &body).unwrap();
            let loaded = Settings::load(&path).unwrap();
            assert_eq!(loaded.shell, None, "载入期 sanitize 应归 None: {raw}");
            assert_eq!(
                loaded.appearance.font_size, 14.0,
                "[appearance] 不受坏值影响"
            );
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn parse_error_is_reported_not_swallowed() {
        let path = temp_settings_path("broken");
        std::fs::write(&path, "not a toml file [[").unwrap();
        assert!(Settings::load(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    // ---- 串口节（docs/serial-design.md 切片 1）----

    /// 旧 settings.toml 缺 `[serial]` 节 → 全默认：超时 3s、零常用连接、
    /// 连接模板默认 115200 8N1 无流控；默认值 save→load 往返不变。
    #[test]
    fn serial_section_defaults_when_missing_and_round_trips() {
        for raw in ["", "[appearance]\nfont_size = 14.0\n"] {
            let settings: Settings = toml::from_str(raw).unwrap();
            assert_eq!(settings.serial, SerialSettings::default());
            assert_eq!(settings.serial.open_timeout_secs, 3);
            assert!(settings.serial.connections.is_empty());
        }
        assert_eq!(SerialConnection::default().baud_rate, 115_200);
        assert_eq!(SerialConnection::default().data_bits, SerialDataBits::Eight);
        assert_eq!(SerialConnection::default().parity, SerialParity::None);
        assert_eq!(SerialConnection::default().stop_bits, SerialStopBits::One);
        assert_eq!(
            SerialConnection::default().flow_control,
            SerialFlowControl::None
        );

        let path = temp_settings_path("serial-default-roundtrip");
        let settings = Settings::default();
        settings.save_to(&path).unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.serial, settings.serial);
        std::fs::remove_file(&path).unwrap();
    }

    /// 切片 1 验收标准：手写 `[serial]` + `[[serial.connections]]` 的显式
    /// 参数 save→load 逐字段相等；非标波特率（250000，设计 §6.1 明言合法）
    /// 原样存活不被白名单卡掉；落盘为字符串枚举形态。
    #[test]
    fn serial_section_explicit_values_round_trip() {
        let mut settings = Settings::default();
        settings.serial.open_timeout_secs = 10;
        settings.serial.connections = vec![
            SerialConnection {
                name: "开发板".into(),
                device: "/dev/ttyUSB0".into(),
                baud_rate: 921_600,
                data_bits: SerialDataBits::Seven,
                parity: SerialParity::Even,
                stop_bits: SerialStopBits::Two,
                flow_control: SerialFlowControl::Hardware,
            },
            SerialConnection {
                name: "PLC".into(),
                device: "/dev/ttyACM0".into(),
                // 非标波特率是真实需求，sanitize 只挡 0 不做白名单
                baud_rate: 250_000,
                ..Default::default()
            },
        ];
        let path = temp_settings_path("serial-roundtrip");
        settings.save_to(&path).unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("[serial]"), "{body}");
        assert!(body.contains("[[serial.connections]]"), "{body}");
        assert!(body.contains("data_bits = \"seven\""), "{body}");
        assert!(body.contains("flow_control = \"hardware\""), "{body}");
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.serial, settings.serial);
        std::fs::remove_file(&path).unwrap();
    }

    /// 手改坏文件：坏枚举值（serde(other) 兜底）载入期归位默认 8N1 无流控、
    /// 波特率 0 回退 115200、超时 99 钳到 30、名称/设备 trim、空名条目丢弃
    /// ——坏值不活到连接期（Appearance::sanitize 同口径）。
    #[test]
    fn serial_load_falls_back_bad_values_and_drops_unnamed() {
        let path = temp_settings_path("serial-sanitize");
        std::fs::write(
            &path,
            r#"
[serial]
open_timeout_secs = 99

[[serial.connections]]
name = "  板子  "
device = "  /dev/ttyUSB0 "
baud_rate = 0
data_bits = "nine"
parity = "weird"
stop_bits = "three"
flow_control = "magic"

[[serial.connections]]
name = "   "
device = "/dev/ttyUSB1"
"#,
        )
        .unwrap();
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.serial.open_timeout_secs, 30);
        assert_eq!(loaded.serial.connections.len(), 1, "空名条目应被丢弃");
        let connection = &loaded.serial.connections[0];
        assert_eq!(connection.name, "板子");
        assert_eq!(connection.device, "/dev/ttyUSB0");
        assert_eq!(connection.baud_rate, 115_200);
        assert_eq!(connection.data_bits, SerialDataBits::Eight);
        assert_eq!(connection.parity, SerialParity::None);
        assert_eq!(connection.stop_bits, SerialStopBits::One);
        assert_eq!(connection.flow_control, SerialFlowControl::None);
        // 自愈后的文件再读一遍：归位值合法，状态稳定（不反复震荡）
        loaded.save_to(&path).unwrap();
        let reloaded = Settings::load(&path).unwrap();
        assert_eq!(reloaded.serial, loaded.serial);
        std::fs::remove_file(&path).unwrap();
    }

    /// open_timeout_secs 钳制边界：0→1、99→30、默认 3 不动（设计 §6.1：
    /// 0 = 立刻超时、大值 = 假死，两端都要拦）。
    #[test]
    fn serial_sanitize_clamps_open_timeout() {
        let mut high = SerialSettings {
            open_timeout_secs: 99,
            ..Default::default()
        };
        high.sanitize();
        assert_eq!(high.open_timeout_secs, 30);
        let mut low = SerialSettings {
            open_timeout_secs: 0,
            ..Default::default()
        };
        low.sanitize();
        assert_eq!(low.open_timeout_secs, 1);
        let mut default = SerialSettings::default();
        default.sanitize();
        assert_eq!(default.open_timeout_secs, 3);
    }
}
