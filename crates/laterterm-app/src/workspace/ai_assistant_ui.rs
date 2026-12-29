//! 右面板「AI 助手」页签：配置芯片行、消息列表与输入行。
//!
//! 挂为 workspace 子模块的原因同 history_ui / settings_ui：渲染要访问
//! WorkspaceView 私有字段/方法与 workspace.rs 的私有面板件（sidebar_empty /
//! settings_ui::setting_button_keyed）。
//!
//! 职责分界：本文件持有会话数据模型（AiMessage 等，全内存态、设计 §3.3
//! 不落盘）、组装/消毒纯函数与整页渲染；发送/停止/切换配置与 flume 流式泵
//! （非阻塞排空批量 notify，watch_config_files 同款）在 workspace.rs——
//! 它们要改 WorkspaceView 多个字段并起主线程任务。

use gpui::{
    Context, Div, Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    Stateful, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder, px, svg,
};
use laterterm_ai::{ChatImage, ChatMessage, ToolCallRequest};
use laterterm_config::AiProvider;
use laterterm_ui::UiPalette;
use laterterm_ui::tokens::mono_family;
use laterterm_ui::{ButtonKind, tint_hsla, ui_button};
use std::path::PathBuf;

use super::PaneId;
use super::TabStatus;
use super::WorkspaceView;
use super::dialog_error_line;
use super::dialog_footer;
use super::settings_ui::setting_button_keyed;
use super::sidebar_empty;
use super::sidebar_icon_button;

// ---------------------------------------------------------------- 数据模型

/// 单块上下文字符上限（§5.3：24 000 字符；超限截断并标注）。pub(crate)：
/// 工具输出钳制（workspace.rs clamp_tool_output）与 workspace_tests 共用同值。
pub(crate) const MAX_CONTEXT_CHARS: usize = 24_000;

/// 附加文件的原始大小上限（2 MiB）：先挡住明显不该整读的文件（真超大的
/// 文本也过不了 [`MAX_CONTEXT_CHARS`]，但整读 100 MiB 再截是浪费）。
pub(super) const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// 图片附件原始字节上限（3.5 MiB）：Anthropic 的单图 5 MB 限额按 base64
/// **编码后**计（原始 5 MiB 编码后约 6.7 MB 必触顶、每回合 400）；3.5 MiB
/// 编码后约 4.7 MB，留余量。勿按原始字节口径上调。
pub(super) const MAX_IMAGE_BYTES: u64 = 7 * 1024 * 1024 / 2;

/// 「+ 图片」：按扩展名定 IANA 类型，读字节 + base64（原始字节上限见
/// [`MAX_IMAGE_BYTES`]）。仅支持 PNG / JPEG / WebP / GIF——视觉模型通吃
/// 的四类。
pub(super) fn read_image_file(path: &std::path::Path) -> Result<(String, String), String> {
    let meta = std::fs::metadata(path).map_err(|error| format!("读取图片失败：{error}"))?;
    if meta.len() > MAX_IMAGE_BYTES {
        // 上限非整 MiB（3.5），整除会显示成 3，按浮点保留一位
        return Err(format!(
            "图片超过 {:.1} MiB 上限",
            MAX_IMAGE_BYTES as f64 / (1024.0 * 1024.0)
        ));
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    let media_type = match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => return Err("仅支持 PNG / JPEG / WebP / GIF 图片".to_string()),
    };
    let bytes = std::fs::read(path).map_err(|error| format!("读取图片失败：{error}"))?;
    use base64::Engine as _;
    Ok((
        media_type.to_string(),
        base64::engine::general_purpose::STANDARD.encode(bytes),
    ))
}

/// 附加载荷（「+ 附件」统一入口按扩展名分流的产物）。
#[derive(Clone, Debug)]
pub(super) enum AttachmentPayload {
    Text(String),
    Image {
        media_type: String,
        data_base64: String,
    },
}

/// 「+ 附件」统一读取：按扩展名分流——图片走多模态编码，其余走文本
/// 解码链；错误统一可读。
pub(super) fn read_attachment_file(path: &std::path::Path) -> Result<AttachmentPayload, String> {
    let is_image = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif"
            )
        })
        .unwrap_or(false);
    if is_image {
        return read_image_file(path).map(|(media_type, data_base64)| AttachmentPayload::Image {
            media_type,
            data_base64,
        });
    }
    read_context_file(path).map(AttachmentPayload::Text)
}

/// 读取附加文件（「+ 文件」后台步）：限 [`MAX_FILE_BYTES`]、按编码链解码
/// （见 [`decode_context_bytes`]）。错误返回面向用户的原因（不带路径——
/// toast 场景用户刚选完文件）。
pub(super) fn read_context_file(path: &std::path::Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|error| format!("读取文件失败：{error}"))?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!(
            "文件超过 {} MiB 上限，不整读进对话",
            MAX_FILE_BYTES / 1024 / 1024
        ));
    }
    let bytes = std::fs::read(path).map_err(|error| format!("读取文件失败：{error}"))?;
    decode_context_bytes(&bytes).map_err(|reason| format!("{reason}，无法附加"))
}

/// 附加文件解码链（现实文本不都是 UTF-8：Windows 记事本旧文件/Excel 导出
/// 常见 UTF-16 与 GBK，只认 UTF-8 会把正常中文文本拒之门外）：
/// ① UTF-8 严格（成功即最优，编码不对绝不静默降级）；
/// ② UTF-16 LE/BE（按 BOM 识别，无 BOM 不猜）；
/// ③ GB18030（GBK/GB2312 超集，解码器报错说明大概率是二进制而非文本，
///    如实拒绝——宁可拒也不给模型喂乱码）。
/// 成功文本里的 UTF-8 BOM（U+FEFF）由入库消毒剔除，此处不处理。
pub(super) fn decode_context_bytes(bytes: &[u8]) -> Result<String, String> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(text.to_string());
    }
    if let (Some(&first), Some(&second)) = (bytes.first(), bytes.get(1)) {
        let encoding = match (first, second) {
            (0xFF, 0xFE) => Some(encoding_rs::UTF_16LE),
            (0xFE, 0xFF) => Some(encoding_rs::UTF_16BE),
            _ => None,
        };
        if let Some(encoding) = encoding {
            // decode() 按 BOM 剥前导标记；解码器报错说明内容残缺，如实拒绝
            let (text, _, had_errors) = encoding.decode(bytes);
            return if had_errors {
                Err("文件是 UTF-16 但内容残缺".to_string())
            } else {
                Ok(text.into_owned())
            };
        }
    }
    let (text, _, had_errors) = encoding_rs::GB18030.decode(bytes);
    if had_errors {
        return Err("无法识别的文本编码（已尝试 UTF-8 / UTF-16 / GB18030）".to_string());
    }
    Ok(text.into_owned())
}

/// 附加块来源（§5.3）：终端可见区或本地文本文件。终端块带 `pane_id`
/// 回指——§5.4 确认弹窗默认目标与 §6 回流一律按它推导；文件块无窗格
/// 可回指，不参与目标推导。窗格标题是动态值且可重复（auto_title 取焦点
/// 窗格标题、分屏同名），回指键一律用 id，标题仅作展示。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum AiContextKind {
    Terminal {
        pane_id: PaneId,
    },
    File {
        path: PathBuf,
    },
    /// 图片附件（多模态视觉输入）：base64 随用户消息以图像块发送
    /// （OpenAI image_url data URL / Anthropic image base64 块）。
    Image {
        media_type: String,
        data_base64: String,
    },
}

/// 待发送上下文块（§5.3）：来源见 [`AiContextKind`]。`title` 仅作展示
/// （终端 = 窗格标题、文件 = 文件名）。`truncated` = 抓取时超出
/// [`MAX_CONTEXT_CHARS`] 已按字符截断（chip 与消息卡摘要据此标注「已截断」）。
///
/// 可见性 pub(crate)：workspace_tests.rs（平级模块）测试要按名构造。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct AiContextBlock {
    pub(crate) kind: AiContextKind,
    pub(crate) title: String,
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

/// 「+ 选择会话」候选项（panes 平表一行）：仅 Running；`ssh` 角标按
/// `ssh_link.is_some()` 口径（§5.3）。
pub(crate) struct AiPaneOption {
    pub(crate) pane_id: PaneId,
    pub(crate) title: String,
    pub(crate) ssh: bool,
}

/// 命令确认弹窗的目标会话候选（§5.4）：全部窗格照列，`running` 决定可选
/// 性——非 Running 禁选但可见（退出事实如实呈现，与 Running-only 的
/// [`AiPaneOption`] 附加选单口径不同）。
#[derive(Clone, Debug)]
pub(crate) struct AiCmdTargetOption {
    pub(crate) pane_id: PaneId,
    pub(crate) title: String,
    pub(crate) ssh: bool,
    pub(crate) running: bool,
}

/// 一条会话消息（§3.3）。
///
/// 可见性 pub(crate)：workspace_tests.rs（平级模块）测试要按名构造。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) enum AiMessage {
    User {
        text: String,
        attachments: Vec<AiContextBlock>,
    },
    Assistant {
        text: String,
        thinking: String,
        /// 失败/停止原因。渲染口径（§4.5 / laterterm-ai Failed 注记）：
        /// 正文与思考段皆空 → 红边错误卡；有部分内容 → 尾部灰色「（…）」。
        /// 代理模式的工具活动卡非空时**不算空回合**（审计轨迹优先，§6.2）。
        error: Option<String>,
        /// 命令卡（§5.4）：回合封板时由围栏切分一次性提取；None = 回合仍在
        /// 途（渲染流式原文 + 光标），Some = 已封板（渲染按
        /// [`split_fenced_segments`] 分段，第 i 个命令段对应本表第 i 项）。
        commands: Option<Vec<AiCommand>>,
        /// 本回合模型发起的工具调用记录（代理模式，§6.2）：活动卡数据源 +
        /// 双侧投影源（assistant 侧 arguments_json、Tool 侧
        /// result_text/result_error）。
        tool_calls: Vec<AiToolActivity>,
    },
}

/// 工具活动卡状态（§6.2 投影表七终态 + Running）。Running 不产投影消息
/// （防御兜底按 Stopped 同口径配对，见 [`tool_result_projection`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum AiToolStatus {
    /// 执行中（写入 PTY 等待输出 / 等待确认弹窗，§6.5 在途子态）。
    Running,
    /// 已完成（result_text = 截取输出，is_error=false）。
    Done,
    /// 失败/超时（result_text = 失败说明，is_error=true）。
    Failed,
    /// 用户在确认弹窗中拒绝（定案文案 [`TOOL_DENIED_RESULT_TEXT`]）。
    Denied,
    /// 用户停止（定案文案 [`TOOL_STOPPED_RESULT_TEXT`]；停止封板时同步置卡，
    /// §6.4 S9）。
    Stopped,
    /// 非代理模式收到 tool_calls 的防御收口（[`TOOL_IGNORED_RESULT_TEXT`]）。
    Ignored,
    /// 步数上限耗尽未执行（[`TOOL_OVERFLOW_RESULT_TEXT`]，§6.4 熔断）。
    Overflow,
}

/// 一条工具调用的活动卡（§6.2）。`result_text` 是 **Tool 侧投影源**（会话
/// 内存态不落盘、声明不修剪——修剪会让同一 call_id 两轮回放内容不同）；
/// `output_excerpt` 仅展示、**永不进 wire**。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AiToolActivity {
    /// 配对键（wire 上 tool_use.id ↔ tool.tool_call_id）。
    pub(crate) call_id: String,
    /// run_command / read_terminal / list_panes（工具名是协议线形与执行
    /// 分派的双重键）。
    pub(crate) name: String,
    /// 模型原始入参 JSON：落账时存入 Done.tool_calls 携带的已验证
    /// arguments_json 原文（读线程聚合期已整体 parse 校验，§3.4）。
    /// assistant 侧 tool_use 投影**只认它**——summary 是展示文本，用它
    /// 反推参数会静默改写模型自己的调用记录。
    pub(crate) arguments_json: String,
    /// 展示摘要：命令文本（run_command）/ 目标标题（read_terminal）/
    /// 「列出会话」（list_panes）。
    pub(crate) summary: String,
    /// 解析出的目标窗格（展示用，标题渲染时现查——标题动态可重复不作键）。
    pub(crate) target: Option<super::PaneId>,
    pub(crate) status: AiToolStatus,
    /// 统一结果文本（终态定案）：Done = 已消毒 + 24k 钳制的截取输出；
    /// Failed/超时 = 失败/超时说明；Denied/Stopped 等定案见投影表
    /// （[`tool_result_projection`]）。
    pub(crate) result_text: Option<String>,
    /// 终态 is_error 标记（与 result_text 同步落）：Done=false，其余 true。
    pub(crate) result_error: bool,
    /// UI 摘要（≤3 行，定态后回填）：仅展示，永不进 wire。
    pub(crate) output_excerpt: Option<String>,
}

/// 一张命令卡（§5.4）：一条命令一张卡、一次弹窗一条命令。`executed_on` =
/// 确认后的目标与形态（按 pane_id 回指）——Some 后卡变「把终端输出作为
/// 上下文」回流入口（§6），不再二次发起执行。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AiCommand {
    pub(crate) command: String,
    pub(crate) executed_on: Option<AiCommandRun>,
}

/// 命令卡的一次送达记录：`submitted` = true 已执行（补回车）、false 仅填入
/// （回车权在用户，§7.2）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AiCommandRun {
    pub(crate) pane_id: PaneId,
    pub(crate) submitted: bool,
}

/// 围栏切分段（§5.4）：围栏外文本 / 围栏内一条命令。渲染分段与命令提取
/// 同源于 [`split_fenced_segments`]，序天然一致。pub(crate) 供
/// workspace_tests.rs 断言段序。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AiTextSegment {
    Text(String),
    Command(String),
}

/// 在途回合（§3.3）。config_name 供密钥异步加载完成后的在途校验——停止/
/// 切换配置后迟到的 Key 不再发起请求。started_at 暂无消费者未加（需要
/// 耗时展示时再补，不留占位字段）。
#[derive(Clone, Debug)]
pub(crate) struct AiStreamState {
    pub(crate) config_name: String,
    /// 代理模式快照（发送时刻 `ai_tools.agent_enabled`）：在途回合的 tools
    /// 已随请求发出，流式中的开关切换不影响本回合（§6.1「下一回合生效」）。
    pub(crate) agent_mode: bool,
    /// 本回合已发出的工具调用步数（一次多工具调用按条数计；上限
    /// `ai_tools.max_steps`，§6.4 熔断口径）。
    pub(crate) tool_steps: u32,
    /// 正在等待用户确认的工具调用 id：活动卡在途子态「等待确认弹窗…」的
    /// 渲染源（§6.5/§6.6）——含「确认槽被围栏卡占用、驱动器排队等槽」的
    /// 阶段（弹窗尚未落到本调用上）。
    pub(crate) awaiting_confirm: Option<String>,
}

/// 确认弹窗的来源（§6.6）：围栏命令卡（一期路径）或代理模式工具调用
/// （二期）。二击后的回写分流以此为键——FenceCard 回写卡 `executed_on`，
/// ToolCall 不回写卡、由回路驱动器经确认结论槽收结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AiConfirmSource {
    /// 围栏命令卡：卡位（消息序号 + 卡序号）——确认后回写 `executed_on`。
    FenceCard {
        message_index: usize,
        command_index: usize,
    },
    /// 代理模式工具调用：按 call_id 与回路驱动器对账。
    ToolCall { call_id: String },
}

impl AiConfirmSource {
    /// 是否为指定工具调用的确认（驱动器等待环与渲染子态共用）。
    pub(crate) fn is_tool_call(&self, call_id: &str) -> bool {
        matches!(self, Self::ToolCall { call_id: id } if id == call_id)
    }
}

/// 命令确认弹窗态（§5.4/§6.6，command_delete_confirm 同款两段式）：首击
/// 只置本态弹窗，二击（执行钮）才写终端。一次弹窗只对应一条命令 +
/// 一个目标窗格（按 pane_id 回指，非标题）。
#[derive(Clone, Debug)]
pub(crate) struct AiCmdConfirm {
    /// 来源（决定二击回写分流与「仅填入」钮的有无，§6.6）。
    pub(crate) source: AiConfirmSource,
    pub(crate) command: String,
    /// 当前选中的目标窗格（弹窗内可改选；默认按附加块 pane_id 回指 >
    /// 焦点窗格推导，§5.4）。
    pub(crate) pane_id: PaneId,
    /// 弹窗内就地错误（如确认瞬间目标会话已退出——不执行、如实报错）。
    /// 独立字段，不与 [`Self::deny_reason`] 混用——两者语义与出现时机不同。
    pub(crate) error: Option<String>,
    /// 黑名单命中原因（仅工具调用确认有值）：红字行「命中高危命令保护：
    /// {原因}」的数据源（§6.6 渲染层次）。
    pub(crate) deny_reason: Option<String>,
}

// ---------------------------------------------------------------- 纯函数

// §6.2 投影表定案文案（集中一处）。执行期另有两类定案文本常量在 workspace.rs
// 定义处（TOOL_COMMAND_MULTILINE_RESULT / ALT_SCREEN_RESULT_TEXT），随
// ToolExecution 落 result_text 走 Failed/Done 通路，不经本表。
/// Denied 终态投影内容（用户在确认弹窗拒绝）。
pub(crate) const TOOL_DENIED_RESULT_TEXT: &str = "用户在确认弹窗中拒绝执行该命令";
/// Stopped 终态投影内容（含 Running 兜底——兜底与正常定态恒同串，§6.4 S9）。
pub(crate) const TOOL_STOPPED_RESULT_TEXT: &str = "用户已停止，未获结果";
/// Ignored 终态投影内容（非代理模式收到 tool_calls 的防御收口）。
pub(crate) const TOOL_IGNORED_RESULT_TEXT: &str = "代理模式未开启，该调用已忽略";
/// Overflow 终态投影内容（步数上限耗尽未执行，§6.4）。
pub(crate) const TOOL_OVERFLOW_RESULT_TEXT: &str = "回合工具调用步数达到上限，未执行";
/// 目标窗格缺失/中途退出的定案（attach_ai_context_from_pane「会话不存在/
/// 已退出」拒绝口径同串方向）。
pub(crate) const TOOL_PANE_GONE_RESULT_TEXT: &str = "会话不存在/已退出";

/// 系统提示模板（§5.2/§5.4 + 二期 §4.1 模式化）：侧栏顾问/代理模式两种
/// 定位 + 「命令放独立围栏块」约束。一块一条命令是硬约束——多命令同块会
/// 在「仅填入」形态一次落进终端（目标不在括号粘贴模式时换行即回车），
/// 逐条确认的不变量靠它守住。代理模式追加工具通路说明（run_command 是
/// 执行通道，围栏仍是纯建议通道；破坏性操作优先围栏块走人工确认——与
/// 黑名单「纵深防御一层」的定位声明配套）。
pub(super) fn system_prompt(agent_mode: bool) -> String {
    let mut lines = vec![
        if agent_mode {
            "你是终端应用里的 AI 助手（代理模式）：可以通过提供的工具在用户指定的终端会话里执行操作；高危命令会被强制人工确认，控制权始终在用户手中。"
        } else {
            "你是终端应用里的 AI 助手（侧栏顾问）：只提供建议，不执行任何操作，终端控制权始终在用户手中。"
        },
        "使用与用户一致的语言（默认中文）回答，简洁直接；解释性文字放在代码围栏之外。",
        "建议用户执行的 shell 命令必须放进独立的 ``` 围栏代码块，并且一个围栏块只放一条命令：",
        "不要把多条命令合并进同一个围栏块，不要在围栏块外书写命令，也不要假设命令会被自动执行。",
    ];
    if agent_mode {
        lines.push(
            "需要执行操作时调用 run_command 工具（command 必须是单行命令）；读取当前终端画面用 read_terminal；查询会话列表用 list_panes。纯文字建议仍可用围栏块；破坏性操作优先改用围栏块建议，交给用户确认执行。",
        );
    }
    lines
        .push("用户附带的终端上下文仅供理解现状；与问题无关时不要引用，也不要臆造其中没有的内容。");
    lines.join("\n")
}

/// user 内容组装（§5.3）：正文在前，附加块以明确分隔的引用段拼入（双协议
/// 通用，不用任何特殊 API 特性）。来源标注按块类型：终端 = 窗格标题，
/// 文件 = 完整路径（模型需要知道上下文出处）。发送后附加区清空由调用方负责。
pub(super) fn compose_user_content(text: &str, attachments: &[AiContextBlock]) -> String {
    if attachments.is_empty() {
        return text.to_string();
    }
    let mut content = String::from(text);
    for block in attachments {
        let source = match &block.kind {
            AiContextKind::Terminal { .. } => block.title.clone(),
            AiContextKind::File { path } => format!("文件 {}", path.display()),
            AiContextKind::Image { .. } => format!("图片 {}", block.title),
        };
        content.push_str("\n\n--- 附加上下文（来源：");
        content.push_str(&source);
        content.push_str("）---\n");
        if matches!(block.kind, AiContextKind::Image { .. }) {
            // 图片本体走多模态图像块（见 build_request_messages），文本段
            // 只留一句说明让模型知道来源对位
            content.push_str("（此附件为图片，已随本条消息以图像形式发送）");
        } else {
            content.push_str(&block.text);
        }
        content.push_str("\n--- 附加上下文结束 ---");
    }
    content
}

/// 组装 wire 消息：system 首位，其后按会话顺序**全量重发**（两协议都是
/// 无状态接口，Anthropic 亦无会话句柄——每回合把完整历史重新上送）。
/// 失败/停止的空助手回合不回发（空 content 不构成合法回合），**带工具
/// 活动卡的除外**（§6.2 空回合判定三处之一：assistant 带 tool_calls 必须
/// 回发，否则下一轮 tool 配对断裂）；跳过后出现的相邻同角色消息合并为
/// 一条（Anthropic 对 messages 有角色交替要求，合并后双协议形状都安全）。
///
/// `agent_mode` 只影响 system 提示的模式化拼装（§4.1）；工具消息的双侧
/// 投影（assistant 侧 arguments_json 原文 + Tool 侧终态全覆盖配对）与
/// 模式无关——Ignored 卡也必须配对回发，否则被忽略的 tool_use 无响应。
pub(super) fn build_request_messages(messages: &[AiMessage], agent_mode: bool) -> Vec<ChatMessage> {
    let mut out = vec![ChatMessage::system(system_prompt(agent_mode))];
    for message in messages {
        match message {
            AiMessage::User { text, attachments } => {
                let content = compose_user_content(text, attachments);
                let images: Vec<ChatImage> = attachments
                    .iter()
                    .filter_map(|block| match &block.kind {
                        AiContextKind::Image {
                            media_type,
                            data_base64,
                        } => Some(ChatImage {
                            media_type: media_type.clone(),
                            data_base64: data_base64.clone(),
                        }),
                        _ => None,
                    })
                    .collect();
                // 纯图片无正文也是合法回合（多模态），不再按空内容跳过
                if content.trim().is_empty() && images.is_empty() {
                    continue;
                }
                let wire = if images.is_empty() {
                    ChatMessage::user(content)
                } else {
                    ChatMessage::user_with_images(content, images)
                };
                merge_same_role(&mut out, wire);
            }
            AiMessage::Assistant {
                text, tool_calls, ..
            } => {
                if text.trim().is_empty() && tool_calls.is_empty() {
                    continue;
                }
                let mut wire = ChatMessage::assistant(text.clone());
                // assistant 侧投影：arguments_json **原文**（§6.2——summary
                // 是展示文本，绝不反推参数改写模型调用记录）
                wire.tool_calls = tool_calls
                    .iter()
                    .map(|activity| ToolCallRequest {
                        id: activity.call_id.clone(),
                        name: activity.name.clone(),
                        arguments_json: activity.arguments_json.clone(),
                    })
                    .collect();
                merge_same_role(&mut out, wire);
                // Tool 侧投影：每个非 Running（终态）活动卡产出恰好一条
                // 配对消息（终态全覆盖，OpenAI 对缺失 tool 响应直接 400、
                // Anthropic 要求 tool_result 紧随 tool_use，§3.3）
                for activity in tool_calls {
                    let (content, is_error) = tool_result_projection(activity);
                    out.push(ChatMessage::tool(
                        activity.call_id.clone(),
                        content,
                        is_error,
                    ));
                }
            }
        }
    }
    out
}

/// Tool 侧投影（§6.2 投影表）：每张卡恰一条 (content, is_error)。
/// is_error 仅由 Anthropic 组装落为 tool_result.is_error；OpenAI 线形恒
/// 省略（§3.1 R7，失败语义由 content 承载）。pub(super)：workspace 的
/// cfg(test) 透传（workspace_tests 投影表断言）。
pub(super) fn tool_result_projection(activity: &AiToolActivity) -> (String, bool) {
    match activity.status {
        AiToolStatus::Done => (activity.result_text.clone().unwrap_or_default(), false),
        AiToolStatus::Failed => (activity.result_text.clone().unwrap_or_default(), true),
        AiToolStatus::Denied => (TOOL_DENIED_RESULT_TEXT.to_string(), true),
        // Running 不应出现在重发时点（发送互斥挡新回合、续发在全部定态
        // 之后）；防御兜底按 Stopped 同口径配对且文案取 Stopped 定案常量
        // 同一串——兜底与正常定态投影恒同串，杜绝同 call_id 两轮文案漂移
        //（§6.4 停止同步置卡后该兜底不可达）。
        AiToolStatus::Stopped | AiToolStatus::Running => {
            (TOOL_STOPPED_RESULT_TEXT.to_string(), true)
        }
        AiToolStatus::Ignored => (TOOL_IGNORED_RESULT_TEXT.to_string(), true),
        AiToolStatus::Overflow => (TOOL_OVERFLOW_RESULT_TEXT.to_string(), true),
    }
}

/// 相邻同角色合并（空行连接）；system 恒在首位不受影响。**任一侧
/// tool_calls 或 images 非空即跳过合并、直接 push**（§6.2 顺手防御：合并
/// 只拼 content 会静默丢 tool_calls / images——配对断裂、图片凭空消失。
/// 当前会话流中带图回合相邻不可达——投影按消息逐条生成——同一行成本防
/// 未来改动，与 tool_calls 同一防御行）。
fn merge_same_role(out: &mut Vec<ChatMessage>, message: ChatMessage) {
    if let Some(last) = out.last_mut()
        && last.role == message.role
        && last.tool_calls.is_empty()
        && message.tool_calls.is_empty()
        && last.images.is_empty()
        && message.images.is_empty()
    {
        last.content.push_str("\n\n");
        last.content.push_str(&message.content);
    } else {
        out.push(message);
    }
}

/// 活动卡 UI 摘要（§6.5：≤3 行，灰字小号）：完整结果 `result_text` 只
/// 回发投影、不进 UI；摘要在定态后由驱动器回填。取首个非空行至多 3 行，
/// 单行再截 120 字符（防 24k 单行输出撑爆卡片），截断以「…」示意。
pub(crate) fn tool_output_excerpt(result: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in result.lines().map(str::trim_end) {
        if line.is_empty() {
            continue;
        }
        let line: String = if line.chars().count() > 120 {
            let head: String = line.chars().take(120).collect();
            format!("{head}…")
        } else {
            line.to_string()
        };
        lines.push(line);
        if lines.len() == 3 {
            break;
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

/// 回显消毒：剔除 C0/C1 控制字符（保留 \n \t）与双向控制符（U+202A..E
/// 覆盖、U+2066..9 隔离、LRM/RLM）及零宽 BOM/软连字符。模型输出可夹带
/// U+202E 扭曲显示形态——「确认所见 = 所发字节」要求回显前先消毒；终端
/// 粘贴侧已有同类防御先例（strip_paste_end）。user 输入与流式增量入库前
/// 同过一遍，入库后渲染与回发天然一致。
pub(super) fn sanitize_chat_text(text: &str) -> String {
    text.chars()
        .filter(|ch| match ch {
            '\n' | '\t' => true,
            ch if ch.is_control() => false,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => false,
            '\u{200E}' | '\u{200F}' | '\u{FEFF}' | '\u{00AD}' => false,
            _ => true,
        })
        .collect()
}

/// 附加块截断（§5.3 单块上限 24 000 字符）：按字符截（不劈 UTF-8 序列），
/// 返回（截后文本，是否发生截断）——调用方把后者记进
/// [`AiContextBlock::truncated`] 供 chip 标注。
pub(super) fn clamp_context_text(text: &str) -> (String, bool) {
    if text.chars().count() <= MAX_CONTEXT_CHARS {
        return (text.to_string(), false);
    }
    (text.chars().take(MAX_CONTEXT_CHARS).collect(), true)
}

/// 围栏切分（§5.4 提取段，纯函数）：把助手输出按 ``` 围栏切成有序段——
/// 围栏外文本原样保留，围栏内每个非空行 = 一条命令。
///
/// 系统提示已软约束「一块一条命令」；此处按行拆卡是客户端硬防线（设计
/// 复审修订项 1）：多命令同块若整块成卡，「仅填入」形态会一次落进终端
/// （目标未开括号粘贴时换行即回车），「一次弹窗一条命令」「回车权在用户」
/// 两条不变量双双失守。行续写（`foo \` 接续行）会被拆开——首行执行可见
/// 失败，好过一次落多条。
///
/// 规则：
/// - trim 后以 \u{60}\u{60}\u{60}（三反引号）开头的行为围栏标记行，开/关切换；
///   \u{60}\u{60}\u{60}bash 一类语言标记忽略，命令卡只回显命令本体；
/// - 栏内命令行 trim 收边、跳过空行（显示与发送同串，「所见 = 所发」）；
/// - **未闭合围栏**（流被停止/中断）整段按纯文本原样保留——不完整输出诚实
///   显示（与流式期所见一致），绝不给可执行卡。
///
/// 输入是入库前已消毒（[`sanitize_chat_text`]：C0/C1 控制符与双向符已剔）
/// 的文本，围栏内不会出现 CR/ESC 等不可见字符。
pub(crate) fn split_fenced_segments(text: &str) -> Vec<AiTextSegment> {
    const FENCE: &str = "```";
    let mut segments: Vec<AiTextSegment> = Vec::new();
    let mut pending_text: Vec<&str> = Vec::new();
    // 当前围栏的原始行（含开栏标记行）——未闭合时按原样回填纯文本
    let mut fence_buf: Vec<&str> = Vec::new();
    let mut in_fence = false;
    for line in text.split('\n') {
        if line.trim_start().starts_with(FENCE) {
            if in_fence {
                // 关栏：栏内每个非空行一条命令（评审修订项 1 拆行分卡）
                let commands = fence_buf
                    .iter()
                    .skip(1)
                    .map(|line| line.trim())
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .map(AiTextSegment::Command);
                segments.extend(commands);
            } else {
                flush_text(&mut segments, &mut pending_text);
            }
            fence_buf.clear();
            fence_buf.push(line);
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            fence_buf.push(line);
        } else {
            pending_text.push(line);
        }
    }
    if in_fence {
        // 未闭合围栏：整段（含开栏标记）按纯文本保留
        pending_text.append(&mut fence_buf);
    }
    flush_text(&mut segments, &mut pending_text);
    segments
}

/// 落账围栏外文本段（非空才落，避免空段打乱「第 i 个命令段 ↔ 第 i 张卡」
/// 的对位）。
fn flush_text(segments: &mut Vec<AiTextSegment>, pending: &mut Vec<&str>) {
    if !pending.is_empty() {
        segments.push(AiTextSegment::Text(pending.join("\n")));
        pending.clear();
    }
}

/// 命令提取（回合封板期一次性调用）：[`split_fenced_segments`] 的命令投影
/// ——渲染分段与执行提取同源，提取序即卡序。
pub(crate) fn extract_commands(text: &str) -> Vec<String> {
    split_fenced_segments(text)
        .into_iter()
        .filter_map(|segment| match segment {
            AiTextSegment::Command(command) => Some(command),
            AiTextSegment::Text(_) => None,
        })
        .collect()
}

/// 确认弹窗默认目标推导（§5.4，纯函数）：终端附加块 pane_id 回指 > 焦点
/// 窗格 > 首个 Running 窗格 > None。
///
/// - `up_to`：命令卡所在消息下标（含）——就近向更早回扫各 user 消息的
///   附加块，命中第一个仍 Running 的终端块即返回（块 PaneId 存活 = 该
///   会话正是上下文来源；已退出/已回收的旧块跳过继续向前找）。文件块
///   没有窗格可回指，直接跳过；
/// - 窗格标题动态可重复，**绝不参与推导**——候选一律 pane_id；
/// - 附加块全灭时取焦点窗格（需 Running），再退到首个 Running 窗格；
///   全无 Running 会话返回 None（调用方不弹窗，toast 说明）。
pub(crate) fn default_cmd_target(
    messages: &[AiMessage],
    up_to: usize,
    is_running: impl Fn(PaneId) -> bool,
    focused: Option<PaneId>,
    running_panes: &[PaneId],
) -> Option<PaneId> {
    let end = up_to.min(messages.len().saturating_sub(1));
    for index in (0..=end).rev() {
        if let AiMessage::User { attachments, .. } = &messages[index]
            && let Some(pane_id) = attachments.iter().find_map(|block| match &block.kind {
                AiContextKind::Terminal { pane_id } if is_running(*pane_id) => Some(*pane_id),
                _ => None,
            })
        {
            return Some(pane_id);
        }
    }
    if let Some(focused) = focused
        && is_running(focused)
    {
        return Some(focused);
    }
    running_panes.first().copied()
}

// ---------------------------------------------------------------- 会话持久化

/// 历史会话文件（app_state_dir/ai_sessions/{id}.json）：标题取首条用户
/// 正文截断；messages 全量存档（含工具活动卡，serde 链见各类型 derive）。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct AiSessionFile {
    pub(crate) id: String,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    pub(crate) messages: Vec<AiMessage>,
}

/// 会话目录：app_state_dir/ai_sessions（XDG 隔离测试自动生效）。
pub(super) fn ai_sessions_dir() -> Option<std::path::PathBuf> {
    laterterm_config::app_state_dir().map(|dir| dir.join("ai_sessions"))
}

/// 当前 epoch 毫秒（会话 id 与列表排序时间戳）。
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// 会话标题：首条非空用户正文的首行截 24 字符；无用户回合 → 未命名会话。
pub(crate) fn session_title(messages: &[AiMessage]) -> String {
    let first = messages.iter().find_map(|message| match message {
        AiMessage::User { text, .. } if !text.trim().is_empty() => Some(text.trim().to_string()),
        _ => None,
    });
    match first {
        Some(text) => {
            let first_line = text.lines().next().unwrap_or(&text);
            let mut title: String = first_line.chars().take(24).collect();
            if first_line.chars().count() > 24 {
                title.push('…');
            }
            title
        }
        None => "未命名会话".to_string(),
    }
}

/// 会话是否含用户回合（落盘门槛）：正文非空，或带任何附件——纯图片回合
/// （空正文 + 图片附件）是 [`crate::workspace`].send_ai_message 放行的合法
/// 发送，同样算用户回合，否则纯图片会话每次封板早退、永不落盘。
pub(crate) fn has_user_turn(messages: &[AiMessage]) -> bool {
    messages.iter().any(|message| {
        matches!(message, AiMessage::User { text, attachments }
            if !text.trim().is_empty() || !attachments.is_empty())
    })
}

/// 相对时间（历史列表展示）：刚刚 / N 分钟前 / N 小时前 / N 天前。
pub(super) fn relative_time(now_ms: u64, then_ms: u64) -> String {
    let diff = now_ms.saturating_sub(then_ms) / 1000;
    match diff {
        0..=59 => "刚刚".to_string(),
        60..=3599 => format!("{} 分钟前", diff / 60),
        3600..=86_399 => format!("{} 小时前", diff / 3600),
        _ => format!("{} 天前", diff / 86_400),
    }
}

/// 原子写会话（tmp + rename）：半截文件绝不进列表。
pub(super) fn save_session_in(
    dir: &std::path::Path,
    session: &AiSessionFile,
) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| format!("创建会话目录失败：{error}"))?;
    let json =
        serde_json::to_vec_pretty(session).map_err(|error| format!("序列化失败：{error}"))?;
    let tmp = dir.join(format!("{}.tmp", session.id));
    std::fs::write(&tmp, json).map_err(|error| format!("写临时文件失败：{error}"))?;
    std::fs::rename(&tmp, dir.join(format!("{}.json", session.id)))
        .map_err(|error| format!("落盘失败：{error}"))
}

/// 历史列表条目摘要：只取列表要展示的四个字段。serde 默认忽略未知字段，
/// 反序列化时 `messages`（含每图数 MiB 的 base64）被流式跳过、不物化。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct AiSessionSummary {
    pub(crate) id: String,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
}

/// 列出会话摘要（updated 降序，最多 50 条；解析失败的单个文件跳过不炸
/// 列表）。列表只需「标题·时间」（ai_history_list），故按摘要流式解析
/// （from_reader 逐 token 读、跳过 messages 大字段），避免整读整解析全部
/// base64 后才 truncate。
pub(super) fn list_sessions_in(dir: &std::path::Path) -> Vec<AiSessionSummary> {
    let mut sessions: Vec<AiSessionSummary> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                .filter_map(|entry| {
                    let file = std::fs::File::open(entry.path()).ok()?;
                    serde_json::from_reader::<std::io::BufReader<std::fs::File>, AiSessionSummary>(
                        std::io::BufReader::new(file),
                    )
                    .ok()
                })
                .collect()
        })
        .unwrap_or_default();
    sessions.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    sessions.truncate(50);
    sessions
}

/// 会话 id → 文件名段的防御校验（id 来自列表项，仍拒绝路径穿越）。
fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && !id.contains('\\') && !id.contains("..")
}

/// 加载单个会话。
pub(super) fn load_session_in(dir: &std::path::Path, id: &str) -> Result<AiSessionFile, String> {
    if !valid_session_id(id) {
        return Err("非法会话标识".to_string());
    }
    let bytes =
        std::fs::read(dir.join(format!("{id}.json"))).map_err(|error| format!("{error}"))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("会话文件损坏：{error}"))
}

/// 删除单个会话。
pub(super) fn delete_session_in(dir: &std::path::Path, id: &str) -> Result<(), String> {
    if !valid_session_id(id) {
        return Err("非法会话标识".to_string());
    }
    std::fs::remove_file(dir.join(format!("{id}.json"))).map_err(|error| format!("{error}"))
}

// ---------------------------------------------------------------- 整页渲染

/// AI 页签整页（绕开 quick_panel 公共滚动容器，理由同 history_section：
/// 消息列表需要 flex_1 独立滚动、输入行钉底）。自上而下：配置芯片行 →
/// 消息列表 → 输入行（发送/停止互斥）。
pub(super) fn ai_section(
    workspace: &mut WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    // 输入框随页签首帧懒建（装配在 workspace.rs ensure_ai_input：测试也要
    // 不经渲染建框，收拢一处）；发送（Enter / 框内 ↑ 钮）与停止（框内 ■ 钮）
    // 两条事件订阅存 WorkspaceView（Subscription 析构即退订），history_search
    // 同款。分开成两个事件的原因：流式期间 Enter 不得变成「停止」。
    workspace.ensure_ai_input(cx);

    let streaming = workspace.ai_streaming.is_some();
    let ui = *ui;

    div()
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .px_2()
        .pb_3()
        .child(ai_toolbar(workspace, &ui, cx))
        .when(workspace.ai_history_open, |column| {
            column.child(ai_history_list(workspace, &ui, cx))
        })
        .child(message_list(workspace, &ui, cx))
        .when(!workspace.ai_attachments.is_empty(), |column| {
            column.child(attachment_area(workspace, &ui, cx))
        })
        .when(workspace.ai_pane_picker_open, |column| {
            column.child(ai_pane_picker_section(workspace, &ui, cx))
        })
        .when(workspace.ai_config_picker_open, |column| {
            column.child(ai_config_picker_list(workspace, &ui, cx))
        })
        .child(input_row(workspace, streaming, cx))
}

/// 顶部工具行（单行合并，用户实测反馈）：模型选择器（深色描边下拉，蓝色
/// 只留给发送/激活态）+ 新建会话 + 历史 + 代理模式 Switch。提供商等低优
/// 信息收进选择器下拉行小字。
fn ai_toolbar(
    workspace: &mut WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    let ui = *ui;
    div()
        .flex()
        .items_center()
        .gap_1()
        .pt_2()
        // pb_2 兜住与下方内容的间距：message_list 是滚动容器，其 pt_2 属于
        // 滚动内边距——列表一旦滚动，消息卡会滑进这条带里贴上工具行下缘
        // （裁剪框含 padding 带），间距必须落在工具行自身（不参与滚动）。
        .pb_2()
        .child(setting_button_keyed(
            &ui,
            "ai-new-session",
            "新建",
            false,
            cx.listener(|this, _event, _window, cx| this.start_ai_new_session(cx)),
        ))
        .child(setting_button_keyed(
            &ui,
            "ai-history",
            "历史",
            workspace.ai_history_open,
            cx.listener(|this, _event, _window, cx| this.toggle_ai_history(cx)),
        ))
        .child(div().flex_1())
        .child(ai_agent_switch(workspace, &ui, cx))
}

/// 代理模式 Switch（§6.1）：轨道 + 旋钮，开 = accent；点击持久化
/// `[ai_tools].agent_enabled`（在途回合 tools 快照已发出，下一回合生效）。
fn ai_agent_switch(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Stateful<Div> {
    let on = workspace.settings.ai_tools.agent_enabled;
    div()
        .id("ai-agent-switch")
        .flex()
        .items_center()
        .gap_1()
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _event, _window, cx| this.toggle_ai_agent_mode(cx)),
        )
        .child(
            div()
                .w(px(26.0))
                .h(px(15.0))
                .rounded_full()
                .bg(if on { ui.accent } else { ui.border_strong })
                .relative()
                .child(
                    div()
                        .absolute()
                        .top(px(1.5))
                        .left(if on { px(12.5) } else { px(1.5) })
                        .size(px(12.0))
                        .rounded_full()
                        .bg(ui.base_bg),
                ),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(ui.text_secondary)
                .child("代理"),
        )
}

/// 历史会话列表：标题 · 相对时间（点选加载为当前会话，可继续对话）+
/// 两段确认删除。空目录给轻引导。
fn ai_history_list(
    workspace: &mut WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    let ui = *ui;
    if workspace.ai_sessions.is_empty() {
        return div().px_1().pb_1().child(sidebar_empty(
            "还没有历史会话",
            "完成一次对话后会自动保存",
            &ui,
        ));
    }
    let now = now_ms();
    let mut list = div().flex().flex_col().gap_0p5().px_1().pb_1();
    for session in &workspace.ai_sessions {
        let armed = workspace.ai_history_delete_arm.as_deref() == Some(session.id.as_str());
        let label: SharedString = format!(
            "{} · {}",
            session.title,
            relative_time(now, session.updated_at_ms)
        )
        .into();
        // move 闭包按值捕获：两个钮各持一份 id（Fn 调用处再克隆）
        let load_id = session.id.clone();
        let delete_id = session.id.clone();
        let (delete_label, delete_key) = if armed {
            (
                "确认删除",
                format!("ai-history-del-confirm-{id}", id = session.id),
            )
        } else {
            ("删除", format!("ai-history-del-{id}", id = session.id))
        };
        let mut row = div()
            .flex()
            .items_center()
            .gap_1()
            .child(setting_button_keyed(
                &ui,
                format!("ai-history-open-{id}", id = session.id),
                label,
                false,
                cx.listener(move |this, _event, _window, cx| {
                    this.load_ai_session(load_id.clone(), cx)
                }),
            ));
        row = row.child(div().flex_shrink_0().child(setting_button_keyed(
            &ui,
            delete_key,
            delete_label,
            armed,
            cx.listener(move |this, _event, _window, cx| {
                this.delete_ai_session(delete_id.clone(), cx)
            }),
        )));
        list = list.child(row);
    }
    list
}

/// 模型选择器下拉列表：启用中的配置（名称 · 模型 + 提供商小字），点选
/// 切换（切配置 = 上一会话落盘后开新）。空配置给设置页引导。
fn ai_config_picker_list(
    workspace: &mut WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    let ui = *ui;
    let active = workspace.effective_ai_config().map(|config| config.name);
    let usable: Vec<_> = workspace
        .settings
        .ai
        .iter()
        .filter(|config| config.enabled && config.provider != AiProvider::Unknown)
        .collect();
    if usable.is_empty() {
        return div().px_1().pb_1().child(sidebar_empty(
            "还没有可用的 AI 配置",
            "先到 设置 → AI 助手 新建并启用配置",
            &ui,
        ));
    }
    let mut list = div().flex().flex_col().gap_0p5().px_1().pb_1();
    for (index, config) in usable.into_iter().enumerate() {
        let selected = active.as_deref() == Some(config.name.as_str());
        let model_line: SharedString = if config.model.is_empty() {
            config.name.clone().into()
        } else {
            format!("{} · {}", config.name, config.model).into()
        };
        let name = config.name.clone();
        list = list.child(
            div()
                .id(("ai-config-row", index))
                .flex()
                .items_center()
                .justify_between()
                .gap_1()
                .px_1p5()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .bg(if selected {
                    tint_hsla(ui.accent, 0x2E)
                } else {
                    ui.card_bg
                })
                .hover(|style| style.bg(ui.hover_bg))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _event, _window, cx| {
                        this.ai_config_picker_open = false;
                        this.switch_ai_config(name.clone(), cx)
                    }),
                )
                .child(
                    div()
                        .min_w(px(0.0))
                        .text_size(px(11.5))
                        .text_color(if selected { ui.accent } else { ui.text })
                        .truncate()
                        .child(model_line),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.0))
                        .text_color(ui.text_muted)
                        .child(config.provider.label()),
                ),
        );
    }
    list
}

/// 空状态（居中，用户实测反馈）：AI 徽标 + 引导语 + 快捷 Prompt 卡
/// （点击预填输入框；「解释报错」顺带附加当前终端可见区）。
fn ai_empty_state(ui: &UiPalette, cx: &mut Context<WorkspaceView>) -> Div {
    let ui = *ui;
    let quick = |id: &'static str,
                 title: &'static str,
                 hint: &'static str,
                 index: usize,
                 ui: &UiPalette,
                 cx: &mut Context<WorkspaceView>| {
        div()
            .id(id)
            .flex_1()
            .flex()
            .flex_col()
            .gap_0p5()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(ui.border_strong)
            .bg(ui.card_bg)
            .cursor_pointer()
            .hover(|style| style.bg(ui.hover_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _event, _window, cx| this.apply_quick_prompt(index, cx)),
            )
            .child(div().text_size(px(11.5)).text_color(ui.text).child(title))
            .child(
                div()
                    .text_size(px(10.5))
                    .text_color(ui.text_muted)
                    .child(hint),
            )
    };
    div()
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .px_4()
        .child(
            div()
                .size(px(44.0))
                .rounded_lg()
                .bg(tint_hsla(ui.accent, 0x2E))
                .flex()
                .items_center()
                .justify_center()
                .child(div().text_size(px(17.0)).text_color(ui.accent).child("AI")),
        )
        .child(
            div()
                .text_size(px(13.0))
                .text_color(ui.text)
                .child("开始与 AI 对话"),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(ui.text_muted)
                .child("Enter 发送 · Shift+Enter 换行 · 支持附加终端/会话/附件（自动识别图片）"),
        )
        .child(
            div()
                .flex()
                .gap_1()
                .w_full()
                .max_w(px(360.0))
                .child(quick(
                    "ai-quick-errors",
                    "解释当前终端报错",
                    "附加终端可见区并分析",
                    0,
                    &ui,
                    cx,
                ))
                .child(quick(
                    "ai-quick-shell",
                    "生成 Shell 命令",
                    "描述需求，命令放独立围栏",
                    1,
                    &ui,
                    cx,
                )),
        )
}

/// 消息列表（MVP 普通滚动 div，不上虚拟化——设计 §5.2；History 的
/// uniform_list 先例留给后续里程碑）。空会话给轻引导。
fn message_list(
    workspace: &mut WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Stateful<Div> {
    let streaming = workspace.ai_streaming.is_some();
    let list = div()
        .flex_1()
        .min_h(px(0.0))
        .flex()
        .flex_col()
        .gap_2()
        .pt_2()
        .id("ai-messages")
        .overflow_y_scroll();
    if workspace.ai_messages.is_empty() {
        return list.child(ai_empty_state(ui, cx));
    }
    let last_index = workspace.ai_messages.len() - 1;
    list.children(
        workspace
            .ai_messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                message_card(
                    workspace,
                    index,
                    message,
                    index == last_index && streaming,
                    ui,
                    cx,
                )
                .into_any_element()
            }),
    )
}

/// 单条消息卡：用户浅底卡 / 助手卡（思考段灰字小号、正文、流式尾「▍」，
/// 以及错误就地：无正文红边卡、有正文灰色尾注——laterterm-ai Failed 事件
/// 注记的双分展示口径，设计 §4.5）。助手卡封板后按围栏分段交错渲染命令卡。
fn message_card(
    workspace: &WorkspaceView,
    message_index: usize,
    message: &AiMessage,
    streaming: bool,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    match message {
        AiMessage::User { text, attachments } => {
            let mut card = div()
                .p_2()
                .rounded_md()
                .bg(ui.card_bg)
                .text_size(px(12.0))
                .text_color(ui.text);
            // 附加块摘要：来源标题 + 字符数（截断块带「已截断」标注——
            // 已发出去的内容被截过要如实可见）。图片块正文恒空，按附件区
            // 同一口径标「· 图片」，不显示误导性的「0 字符」
            for block in attachments {
                let count = block.text.chars().count();
                let is_image = matches!(block.kind, AiContextKind::Image { .. });
                let summary: SharedString = if is_image {
                    format!("附加上下文：{} · 图片", block.title).into()
                } else if block.truncated {
                    format!("附加上下文：{} · {count} 字符 · 已截断", block.title).into()
                } else {
                    format!("附加上下文：{} · {count} 字符", block.title).into()
                };
                card = card.child(
                    div()
                        .pb_1()
                        .text_size(px(11.0))
                        .text_color(ui.text_secondary)
                        .child(summary),
                );
            }
            card.child(multiline_text(text, ui.text, 12.0))
                .child(copy_message_button(message_index, ui, cx))
        }
        AiMessage::Assistant {
            text,
            thinking,
            error,
            commands,
            tool_calls,
        } => {
            // 无正文回合的红边错误卡仅限「真无内容」：活动卡非空时走完整
            // 卡片路径（活动卡是审计轨迹，§6.2/§6.4——被错误行顶掉的卡 =
            // 停止/熔断回合的执行事实不可见）
            let failed_empty =
                error.is_some() && text.is_empty() && thinking.is_empty() && tool_calls.is_empty();
            if failed_empty {
                // 红边错误卡就地显示（无正文回合；§4.5「错误就地渲染在该
                // 回合的气泡上」，不弹 toast 抢焦点）
                let mut card = div()
                    .p_2()
                    .rounded_md()
                    .bg(ui.card_bg)
                    .border_1()
                    .border_color(ui.danger)
                    .text_size(px(12.0))
                    .text_color(ui.danger);
                if let Some(reason) = error {
                    card = card.child(multiline_text(reason, ui.danger, 12.0));
                }
                return card;
            }
            let mut card = div()
                .p_2()
                .rounded_md()
                .bg(ui.card_bg)
                .border_1()
                .border_color(ui.card_bg);
            if !thinking.is_empty() {
                // 思考段折叠（用户实测要求）：三角点击开合。默认收起；流式
                // 思考阶段（尚无正文）自动展开，正文开始/回合结束自动收起
                // ——用户点过则以显式选择为准（manual 记住，覆盖自动规则）。
                let auto_open = streaming && text.is_empty();
                let expanded = workspace
                    .ai_thinking_manual
                    .get(&message_index)
                    .copied()
                    .unwrap_or(auto_open);
                let (icon, label) = if expanded {
                    ("icons/chevron-down.svg", "思考过程")
                } else if auto_open {
                    ("icons/chevron-right.svg", "思考中…")
                } else {
                    ("icons/chevron-right.svg", "思考过程")
                };
                card = card.child(
                    div()
                        .id(("ai-thinking", message_index))
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_1()
                        .py_0p5()
                        .mb_0p5()
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(|style| style.bg(ui.hover_bg))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |workspace, _event, _window, cx| {
                                workspace.toggle_ai_thinking(message_index, cx)
                            }),
                        )
                        .child(
                            svg()
                                .path(icon)
                                .size(px(10.0))
                                .text_color(ui.text_secondary),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(ui.text_secondary)
                                .child(label),
                        ),
                );
                if expanded {
                    card = card
                        .child(multiline_text(thinking, ui.text_secondary, 11.0))
                        .child(div().pt_1());
                }
            }
            // 工具活动卡（§6.5）：助手卡思考段之后、正文之前，每条一行块。
            // 简化承诺：执行中只显示状态与命令，输出摘要在定态后回填。
            for activity in tool_calls {
                card = card.child(tool_activity_card(workspace, activity, ui));
            }
            match commands {
                // 已封板：按围栏分段交错渲染（文本段 + 命令卡）。命令段与
                // 卡表同源切分（extract_commands），第 i 个命令段即卡 i；
                // 失配（防御，不应发生）按占位文本显示——绝不把未知内容
                // 显示成可执行卡。
                Some(cards) => {
                    let mut next_command = 0usize;
                    for segment in split_fenced_segments(text) {
                        match segment {
                            AiTextSegment::Text(segment_text) => {
                                card = card.child(multiline_text(&segment_text, ui.text, 12.0));
                            }
                            AiTextSegment::Command(_) => {
                                let command_index = next_command;
                                next_command += 1;
                                card = match cards.get(command_index) {
                                    Some(entry) => card.child(command_card(
                                        workspace,
                                        message_index,
                                        command_index,
                                        entry,
                                        ui,
                                        cx,
                                    )),
                                    None => card.child(
                                        div()
                                            .mt_1()
                                            .text_size(px(11.0))
                                            .text_color(ui.text_muted)
                                            .child("（命令卡状态异常，请重新发起提问）"),
                                    ),
                                };
                            }
                        }
                    }
                }
                // 在途：流式原文 + 尾「▍」（封板后才切分段渲染，避免半截
                // 围栏闪烁成卡）
                None => {
                    let body: SharedString = if streaming {
                        format!("{text}▍").into()
                    } else {
                        text.clone().into()
                    };
                    if !text.is_empty() {
                        card = card.child(multiline_text(&body, ui.text, 12.0));
                    }
                }
            }
            if let Some(reason) = error {
                // 有部分内容的失败：尾部灰色尾注（如「（流中断：…）」「（已停止）」）
                card = card.child(
                    div()
                        .pt_1()
                        .text_size(px(11.0))
                        .text_color(ui.text_secondary)
                        .child(format!("（{reason}）")),
                );
            }
            if !text.is_empty() {
                card = card.child(copy_message_button(message_index, ui, cx));
            }
            card
        }
    }
}

/// 消息复制钮（卡片底部右对齐小图标）：复制正文原文（思考段/工具活动
/// 不含）。sidebar_icon_button 自带悬停提示。
fn copy_message_button(
    message_index: usize,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    div().flex().justify_end().pt_1().child(
        sidebar_icon_button(
            format!("ai-copy-{message_index}"),
            "icons/copy.svg",
            ui.text_secondary,
            Some("ai-copy-message"),
            ui,
            "复制消息",
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |workspace, _event, _window, cx| {
                workspace.copy_ai_message(message_index, cx)
            }),
        ),
    )
}

/// 工具活动卡行块（§6.5）：`⟳ run_command · <摘要>`（等宽单行截断）+
/// 状态行 + 定态后的输出摘要（灰字小号 ≤3 行）。完整结果 `result_text`
/// 不进 UI（仅回发投影）；目标标题按 pane_id 现查（动态值仅展示）。
fn tool_activity_card(workspace: &WorkspaceView, activity: &AiToolActivity, ui: &UiPalette) -> Div {
    let (glyph, color) = match activity.status {
        AiToolStatus::Running => ("⟳", ui.text_secondary),
        AiToolStatus::Done => ("✓", ui.text_secondary),
        AiToolStatus::Failed => ("✗", ui.danger),
        AiToolStatus::Denied => ("✗", ui.danger),
        AiToolStatus::Stopped => ("⏹", ui.text_secondary),
        AiToolStatus::Ignored => ("⊘", ui.text_muted),
        AiToolStatus::Overflow => ("⊘", ui.text_muted),
    };
    let summary = if activity.name == "run_command" {
        // run_command 的摘要本身是命令文本，直接等宽展示
        activity.summary.clone()
    } else {
        // 只读工具：目标标题现查（动态值仅展示），窗格已关回退落账摘要
        activity
            .target
            .and_then(|pane_id| workspace.pane(pane_id))
            .map(|pane| pane.title.clone())
            .or_else(|| (!activity.summary.is_empty()).then(|| activity.summary.clone()))
            .unwrap_or_else(|| "会话已关闭".to_string())
    };
    let line: SharedString = format!("{glyph} {} · {}", activity.name, summary).into();
    let mut card = div()
        .mt_1()
        .max_w_full()
        .min_w(px(0.0))
        .child(
            div()
                .font_family(mono_family(&workspace.settings.appearance.font_family))
                .text_size(px(11.0))
                .text_color(color)
                .truncate()
                .child(line),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(ui.text_secondary)
                .child(tool_status_caption(workspace, activity)),
        );
    if let Some(excerpt) = &activity.output_excerpt {
        card = card.child(
            div()
                .pt_0p5()
                .max_w_full()
                .min_w(px(0.0))
                .text_size(px(11.0))
                .text_color(ui.text_muted)
                .child(multiline_text(excerpt, ui.text_muted, 11.0)),
        );
    }
    card
}

/// 活动卡状态行文案（§6.5 七种 + Running 的两种在途子态，§6.6 单槽互斥：
/// 「等待确认弹窗…」涵盖槽被占用排队与弹窗已落两种等待）。
fn tool_status_caption(workspace: &WorkspaceView, activity: &AiToolActivity) -> SharedString {
    match activity.status {
        AiToolStatus::Running => {
            // 在途子态（§6.6）：确认弹窗已落到本调用，或驱动器还在等槽
            // （弹窗被围栏卡确认占用）——两者都呈「等待确认弹窗…」
            let dialog_open = matches!(&workspace.ai_cmd_confirm, Some(confirm) if confirm.source.is_tool_call(&activity.call_id));
            let queued = workspace
                .ai_streaming
                .as_ref()
                .and_then(|state| state.awaiting_confirm.as_deref())
                == Some(activity.call_id.as_str());
            let waiting_confirm = dialog_open || queued;
            if waiting_confirm {
                "等待确认弹窗…".into()
            } else {
                match activity.name.as_str() {
                    "run_command" => "正在等待输出…".into(),
                    "read_terminal" => "正在读取…".into(),
                    _ => "正在列出…".into(),
                }
            }
        }
        AiToolStatus::Done => "完成".into(),
        AiToolStatus::Failed => {
            let timed_out = activity
                .result_text
                .as_deref()
                .is_some_and(|text| text.starts_with("等待输出超时"));
            if timed_out {
                "已超时".into()
            } else {
                "失败".into()
            }
        }
        AiToolStatus::Denied => "已拒绝".into(),
        AiToolStatus::Stopped => "已停止".into(),
        AiToolStatus::Ignored => "已忽略（代理模式未开启）".into(),
        AiToolStatus::Overflow => "已达步数上限（未执行）".into(),
    }
}

/// 命令卡（§5.4）：等宽完整回显不截断（与 danger 弹窗同口径，「确认所见 =
/// 所发字节」）+「执行…」（两段确认首击，只弹窗不执行）。执行/仅填入确认
/// 后变「把终端输出作为上下文」回流入口（§6 手动制：点击才按确认时目标
/// pane_id 抓取可见区挂附加区，复用 §5.3 同一通路与拒绝口径）。
fn command_card(
    workspace: &WorkspaceView,
    message_index: usize,
    command_index: usize,
    entry: &AiCommand,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    let mut card = div()
        .mt_1()
        .p_2()
        .rounded_md()
        .bg(ui.base_bg)
        .border_1()
        .border_color(ui.border_strong)
        .text_size(px(12.0))
        .child(
            // 命令本体：终端同源等宽字体（A7 口径，mono 取自 appearance）
            div()
                .font_family(mono_family(&workspace.settings.appearance.font_family))
                .child(multiline_text(&entry.command, ui.text, 12.0)),
        );
    match &entry.executed_on {
        None => {
            card = card.child(div().pt_1().child(setting_button_keyed(
                ui,
                format!("ai-cmd-run-{message_index}-{command_index}"),
                "执行…",
                false,
                cx.listener(move |this, _event, _window, cx| {
                    this.begin_ai_cmd_confirm(message_index, command_index, cx)
                }),
            )));
        }
        Some(run) => {
            // 送达状态如实标注（执行/仅填入两种形态语义不同，不得混同）；
            // 目标题按 pane_id 现查——标题动态可重复，仅作展示不作键
            let pane_title = workspace
                .pane(run.pane_id)
                .map(|pane| pane.title.clone())
                .unwrap_or_else(|| "会话已关闭".to_string());
            let status: SharedString = if run.submitted {
                format!("已执行 · {pane_title}").into()
            } else {
                format!("已填入 {pane_title}（回车未按）").into()
            };
            let pane_id = run.pane_id;
            card = card
                .child(
                    div()
                        .pt_1()
                        .text_size(px(11.0))
                        .text_color(ui.text_secondary)
                        .child(status),
                )
                .child(div().pt_1().child(setting_button_keyed(
                    ui,
                    format!("ai-cmd-reflow-{message_index}-{command_index}"),
                    "把终端输出作为上下文",
                    false,
                    cx.listener(move |this, _event, _window, cx| {
                        this.attach_ai_context_from_pane(pane_id, cx)
                    }),
                )));
        }
    }
    card
}

/// 已挂附加块 chip 列表（入口钮已移入输入框底栏）：标题 + 字符数 + 截断
/// 标注 + 移除钮（按 kind 回指——终端块 pane_id、文件块路径、图片块路径
/// 同源键，与落账 retain 同键）。无附加块返回空占位。
fn attachment_area(
    workspace: &mut WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    let ui = *ui;
    let mut area = div().flex().flex_col().gap_1();
    // 已挂块 chip：标题 + 字符数 + 截断标注 + 移除（按 kind 回指）
    for (attach_index, block) in workspace.ai_attachments.iter().enumerate() {
        let is_image = matches!(block.kind, AiContextKind::Image { .. });
        let count = block.text.chars().count();
        let label: SharedString = if is_image {
            format!("{} · 图片", block.title).into()
        } else if block.truncated {
            format!("{} · {count} 字符 · 已截断", block.title).into()
        } else {
            format!("{} · {count} 字符", block.title).into()
        };
        let kind = block.kind.clone();
        let remove_key = match &kind {
            AiContextKind::Terminal { pane_id } => format!("ai-attach-remove-{}", pane_id.0),
            AiContextKind::File { path } => {
                format!("ai-attach-remove-file-{}", path.display())
            }
            // 图片块按列表下标作元素键：base64 长度不唯一（同尺寸截图字节
            // 数常相同，键相撞会串扰 hover 态），移除本身仍按 kind 全等精确
            AiContextKind::Image { .. } => {
                format!("ai-attach-remove-img-{attach_index}")
            }
        };
        area = area.child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .px_1()
                .py_0p5()
                .rounded_md()
                .bg(ui.card_bg)
                .child(
                    div()
                        .min_w(px(0.0))
                        .max_w(px(220.0))
                        .text_size(px(11.0))
                        .text_color(ui.text_secondary)
                        .truncate()
                        .child(label),
                )
                .child(
                    sidebar_icon_button(
                        remove_key,
                        "icons/close.svg",
                        ui.danger,
                        Some("ai-attach-remove"),
                        &ui,
                        "移除",
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _event, _window, cx| {
                            this.remove_ai_attachment(kind.clone(), cx)
                        }),
                    ),
                ),
        );
    }
    area
}

/// 「+ 选择会话」浮层（入口在输入框底栏，列表渲染在输入框上方）：
/// Running 窗格平表，点选即附加并收起。
fn ai_pane_picker_section(
    workspace: &mut WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    let ui = *ui;
    let options = workspace.ai_pane_options();
    if options.is_empty() {
        return div()
            .px_1()
            .pb_1()
            .text_size(px(11.0))
            .text_color(ui.text_muted)
            .child("没有运行中的会话");
    }
    let mut chips = div().flex().flex_wrap().items_center().gap_1();
    for option in options {
        let label: SharedString = if option.ssh {
            format!("{} · SSH", option.title).into()
        } else {
            option.title.clone().into()
        };
        chips = chips.child(setting_button_keyed(
            &ui,
            format!("ai-pick-pane-{}", option.pane_id.0),
            label,
            false,
            cx.listener(move |this, _event, _window, cx| {
                this.attach_ai_context_pane(option.pane_id, cx)
            }),
        ));
    }
    chips
}
/// 输入行：多行输入框吃满整行——发送/停止图标钮在框内右下角（渲染见
/// [`AiChatInput`]），互斥由框内形态承担；发送守卫双保险在 send_ai_message。
/// 在途状态与附件在挂状态每帧同步给输入框（仅变化时 notify）——有附加块
/// （图片/终端/文件）发送钮即点亮，与守卫放行同口径。
fn input_row(workspace: &WorkspaceView, streaming: bool, cx: &mut Context<WorkspaceView>) -> Div {
    let has_attachments = !workspace.ai_attachments.is_empty();
    let model_label = match workspace.effective_ai_config() {
        Some(config) if config.model.is_empty() => config.name.clone(),
        Some(config) => format!("{} · {}", config.name, config.model),
        None => "选择模型".to_string(),
    };
    div()
        .pt_2()
        .when_some(workspace.ai_input.clone(), |row, field| {
            field.update(cx, |input, cx| {
                input.set_streaming(streaming, cx);
                input.set_has_attachments(has_attachments, cx);
                input.set_model_label(&model_label, cx);
            });
            row.child(div().w_full().child(field))
        })
}

/// 命令执行确认弹窗体（§5.4 danger 形态，render_active_dialog 包 modal_dialog
/// 外壳）：完整命令等宽回显 + 目标会话选择（Running 可选芯片 / 非 Running
/// 照列禁选）+ 红色警示行。两段式第二段 = 「执行」（补回车立即运行）或
/// 「仅填入」（括号粘贴、回车权在用户）；危险动作不绑 Enter（条目删除确认
/// 同口径），Esc/遮罩/取消只清确认态不写任何字节。
pub(super) fn ai_cmd_confirm_dialog(
    workspace: &WorkspaceView,
    ui: &UiPalette,
    cx: &mut Context<WorkspaceView>,
) -> Div {
    let Some(confirm) = workspace.ai_cmd_confirm.as_ref() else {
        // 调用方（render_active_dialog）保证 Some；防御分支给空体即可
        return div();
    };
    let mono = mono_family(&workspace.settings.appearance.font_family);
    // 目标可选性现查（渲染与点击之间窗格可能退出/回收）：无效时执行/仅填入
    // 双钮禁用，红字错误行就地说明
    let target_valid = workspace
        .pane(confirm.pane_id)
        .is_some_and(|pane| pane.status == TabStatus::Running);
    let mut body = div().flex().flex_col().p_4().text_color(ui.text);
    body = body
        .child(
            div()
                .text_color(ui.text_secondary)
                .child("将在以下会话执行这条命令："),
        )
        .child(
            // 命令完整回显（等宽、不截断）——所见即所发
            div()
                .mt_1()
                .p_2()
                .rounded_sm()
                .bg(ui.base_bg)
                .border_1()
                .border_color(ui.border_strong)
                .text_size(px(12.0))
                .font_family(mono)
                .child(multiline_text(&confirm.command, ui.text, 12.0)),
        )
        .child(div().pt_2().text_color(ui.text_secondary).child("目标会话"));
    let options = workspace.ai_cmd_target_options();
    if options.is_empty() {
        body = body.child(
            div()
                .pt_1()
                .text_size(px(11.0))
                .text_color(ui.text_muted)
                .child("没有会话"),
        );
    }
    for option in options {
        if option.running {
            let label: SharedString = if option.ssh {
                format!("{} · SSH", option.title).into()
            } else {
                option.title.clone().into()
            };
            body = body.child(setting_button_keyed(
                ui,
                format!("ai-cmd-target-{}", option.pane_id.0),
                label,
                option.pane_id == confirm.pane_id,
                cx.listener(move |this, _event, _window, cx| {
                    this.set_ai_cmd_target(option.pane_id, cx)
                }),
            ));
        } else {
            // 非 Running：照列禁选（muted 文本行，无交互）——退出事实可见，
            // 与「可选目标」一眼可分。状态标记放最前：长标题单行省略从尾
            // 截断，「已退出」这一禁选原因不能被吃掉。
            let label: SharedString = format!("已退出（不可选）· {}", option.title).into();
            body = body.child(
                div()
                    .pt_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(ui.text_disabled)
                    .child(label),
            );
        }
    }
    body = body
        // 红字渲染层次（§6.6 固定顺序，不堆两行红字）：1) 固定警示行（恒显）
        .child(
            div()
                .pt_2()
                .text_color(ui.danger)
                .child("命令将在目标会话中立即执行，无法撤回。"),
        )
        // 2) 黑名单命中原因行（仅 deny_reason 有值；黑名单命中不禁用执行钮
        //    ——用户确认后允许执行，这正是强制确认而非拒绝的语义）
        .when_some(confirm.deny_reason.clone(), |body, reason| {
            body.child(
                div()
                    .pt_1()
                    .text_color(ui.danger)
                    .child(format!("命中高危命令保护：{reason}")),
            )
        })
        // 3) 就地错误行（仅目标失效等场景）
        .when_some(confirm.error.clone(), |body, error| {
            body.child(dialog_error_line(ui, error))
        })
        .child(dialog_footer(ui, {
            let mut buttons = vec![ui_button(
                "ai-cmd-exec",
                "执行",
                ButtonKind::Primary,
                ui,
                !target_valid,
                cx.listener(|this, _event, window, cx| this.confirm_ai_command(true, window, cx)),
            )];
            // 「仅填入」只属于围栏卡（§6.6）：工具调用确认没有「填了不跑」
            // 的出路——回路必须收一个结论（执行或拒绝），填入半途会让活动卡
            // 悬在 Running。工具调用取消 = 拒绝（回 Denied 配对结果）。
            if matches!(confirm.source, AiConfirmSource::FenceCard { .. }) {
                buttons.push(ui_button(
                    "ai-cmd-fill",
                    "仅填入",
                    ButtonKind::Secondary,
                    ui,
                    !target_valid,
                    cx.listener(|this, _event, window, cx| {
                        this.confirm_ai_command(false, window, cx)
                    }),
                ));
            }
            buttons.push(ui_button(
                "ai-cmd-cancel",
                if matches!(confirm.source, AiConfirmSource::ToolCall { .. }) {
                    "拒绝"
                } else {
                    "取消"
                },
                ButtonKind::Secondary,
                ui,
                false,
                cx.listener(|this, _event, window, cx| this.dismiss_ai_cmd_confirm(window, cx)),
            ));
            buttons
        }));
    body
}

/// 多行文本块：按 \n 拆行逐行 div（PasteTextArea 同款拆行口径），长行由
/// 布局自然折行；空行渲染单个空格占位，保持段落间距可见。
fn multiline_text(text: &str, color: Hsla, size: f32) -> Div {
    let mut block = div().flex().flex_col();
    for line in text.split('\n') {
        let line: SharedString = if line.is_empty() {
            " ".into()
        } else {
            line.to_owned().into()
        };
        block = block.child(div().text_size(px(size)).text_color(color).child(line));
    }
    block
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use super::*;

    /// 多轮会话样例：user → 助手正文 → user（含附加块）→ 失败的空助手回合。
    fn sample_messages() -> Vec<AiMessage> {
        vec![
            AiMessage::User {
                text: "查看端口占用".into(),
                attachments: Vec::new(),
            },
            AiMessage::Assistant {
                text: "可以用：".into(),
                thinking: "先想 lsof".into(),
                error: None,
                commands: None,
                tool_calls: Vec::new(),
            },
            AiMessage::User {
                text: "换个方式".into(),
                attachments: vec![AiContextBlock {
                    kind: AiContextKind::Terminal { pane_id: PaneId(7) },
                    title: "zsh".into(),
                    text: " PORT   STATE \n 8080  LISTEN".into(),
                    truncated: false,
                }],
            },
            // 失败/停止的空回合（不应回发）
            AiMessage::Assistant {
                text: String::new(),
                thinking: String::new(),
                error: Some("流中断：读取失败".into()),
                commands: Some(Vec::new()),
                tool_calls: Vec::new(),
            },
        ]
    }

    #[test]
    fn system_prompt_requires_one_command_per_fence_block() {
        for agent_mode in [false, true] {
            let prompt = system_prompt(agent_mode);
            assert!(prompt.contains("围栏"), "{prompt}");
            assert!(prompt.contains("一个围栏块只放一条命令"), "{prompt}");
        }
        // 模式化（§4.1）：代理模式追加工具通路说明；顾问模式维持一期文案、
        // 不提工具（围栏是唯一通道）
        assert!(system_prompt(true).contains("run_command"));
        assert!(!system_prompt(false).contains("run_command"));
        assert!(system_prompt(false).contains("只提供建议"));
    }

    #[test]
    fn sanitize_keeps_visible_text_and_strips_control_and_bidi() {
        let sanitized = sanitize_chat_text("行一\n行二\t缩进 正文🚀");
        assert_eq!(sanitized, "行一\n行二\t缩进 正文🚀");
        // C0 控制（除 \n\t）/DEL/C1 全剔
        assert_eq!(sanitize_chat_text("a\u{0}b\u{7}c\u{7f}d\u{9b}e"), "abcde");
        // 双向覆盖/隔离与 LRM/RLM/BOM/软连字符全剔（保留原空格：首 1、
        // U+202C 后 1、x 后 1、尾 1）
        assert_eq!(
            sanitize_chat_text(
                " \u{202E}cdc\u{202C} \u{2066}x\u{2069} \u{200E}\u{200F}\u{FEFF}\u{00AD} "
            ),
            " cdc x  "
        );
    }

    #[test]
    fn clamp_context_text_caps_at_24k_chars_and_reports_truncation() {
        // 未超限：原样返回，不标截断
        let at_limit = "字".repeat(MAX_CONTEXT_CHARS);
        let (text, truncated) = clamp_context_text(&at_limit);
        assert_eq!(text.chars().count(), MAX_CONTEXT_CHARS);
        assert!(!truncated);
        // 超限：按字符截到上限并标注（不劈 UTF-8 序列）
        let over = format!("{at_limit}尾");
        let (text, truncated) = clamp_context_text(&over);
        assert_eq!(text.chars().count(), MAX_CONTEXT_CHARS);
        assert!(truncated);
        assert!(text.ends_with("字"), "截断落在字符边界");
    }

    #[test]
    fn compose_user_content_appends_delimited_quote_sections() {
        // 无附加块：正文原样
        assert_eq!(compose_user_content("问一句", &[]), "问一句");
        let blocks = [AiContextBlock {
            kind: AiContextKind::Terminal { pane_id: PaneId(3) },
            title: "build".into(),
            text: "error: E0308".into(),
            truncated: false,
        }];
        let content = compose_user_content("帮我看看", &blocks);
        assert!(content.starts_with("帮我看看"), "{content}");
        assert!(
            content.contains("--- 附加上下文（来源：build）---"),
            "{content}"
        );
        assert!(content.contains("error: E0308"), "{content}");
        assert!(content.ends_with("--- 附加上下文结束 ---"), "{content}");
    }

    /// 文件块来源标注用完整路径（模型需要知道上下文出处）；终端块用
    /// 窗格标题。
    #[test]
    fn compose_user_content_labels_file_blocks_with_full_path() {
        let blocks = [
            AiContextBlock {
                kind: AiContextKind::File {
                    path: PathBuf::from("/tmp/err.log"),
                },
                title: "err.log".into(),
                text: "panic: boom".into(),
                truncated: false,
            },
            AiContextBlock {
                kind: AiContextKind::Terminal { pane_id: PaneId(3) },
                title: "zsh".into(),
                text: "exit 1".into(),
                truncated: false,
            },
        ];
        let content = compose_user_content("看下为什么崩", &blocks);
        assert!(
            content.contains("--- 附加上下文（来源：文件 /tmp/err.log）---"),
            "{content}"
        );
        assert!(
            content.contains("--- 附加上下文（来源：zsh）---"),
            "{content}"
        );
    }

    /// 「+ 文件」读取（纯 fs 步）：UTF-8 正常读入；非 UTF-8 与超 2 MiB
    /// 拒绝且原因可读。
    #[test]
    fn read_context_file_reads_utf8_and_rejects_binary_and_oversize() {
        let base = std::env::temp_dir().join(format!("laterterm-ai-file-{}", std::process::id()));
        // UTF-8 正常
        let text_path = base.with_extension("txt");
        std::fs::write(&text_path, "hello\n世界\n").unwrap();
        assert_eq!(read_context_file(&text_path).unwrap(), "hello\n世界\n");
        // GBK（现实中文文本常见编码）：自动转码不拒绝
        let gbk_path = base.with_extension("gbk");
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode("中文测试\n第二行");
        std::fs::write(&gbk_path, gbk_bytes.as_ref()).unwrap();
        assert_eq!(
            read_context_file(&gbk_path).unwrap(),
            "中文测试\n第二行",
            "GBK 文本自动转码"
        );
        // UTF-16LE（BOM 识别；Windows/Excel 导出常见）
        let utf16_path = base.with_extension("u16");
        let mut utf16_bytes = vec![0xFF_u8, 0xFE];
        for unit in "hello中文".encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(&utf16_path, utf16_bytes).unwrap();
        assert_eq!(
            read_context_file(&utf16_path).unwrap(),
            "hello中文",
            "UTF-16LE 按 BOM 转码"
        );
        // 二进制（全链都不认识的字节）：如实拒绝，不给模型喂乱码
        let bin_path = base.with_extension("bin");
        std::fs::write(&bin_path, [0x41_u8, 0xFF, 0xFF, 0xFE, 0x81]).unwrap();
        assert!(
            read_context_file(&bin_path)
                .unwrap_err()
                .contains("无法识别"),
            "全链失败给出可读原因"
        );
        // 超限
        let big_path = base.with_extension("big");
        std::fs::write(&big_path, vec![b'a'; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(
            read_context_file(&big_path).unwrap_err().contains("MiB"),
            "超限文件拒绝整读"
        );
        let _ = std::fs::remove_file(&text_path);
        let _ = std::fs::remove_file(&gbk_path);
        let _ = std::fs::remove_file(&utf16_path);
        let _ = std::fs::remove_file(&bin_path);
        let _ = std::fs::remove_file(&big_path);
    }

    /// 会话存取 roundtrip：save → list 含且时间降序 → load 等值 → delete 后
    /// 消失。标题截断与空会话兜底一并钉住。
    #[test]
    fn session_file_roundtrip_title_and_relative_time() {
        use super::{
            AiSessionFile, delete_session_in, list_sessions_in, load_session_in, relative_time,
            save_session_in, session_title,
        };
        let dir =
            std::env::temp_dir().join(format!("laterterm-ai-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let user = |text: &str| AiMessage::User {
            text: text.into(),
            attachments: Vec::new(),
        };
        // 空会话标题兜底
        assert_eq!(session_title(&[]), "未命名会话");
        // 标题：首条用户正文首行截 24 字符加省略号
        let long = "这是一条特别长的首行消息超过了二十四个字符的长度限制会被截断";
        let messages = vec![
            user(long),
            AiMessage::Assistant {
                text: "答复".into(),
                thinking: String::new(),
                error: None,
                commands: Some(Vec::new()),
                tool_calls: Vec::new(),
            },
        ];
        let title = session_title(&messages);
        assert_eq!(title.chars().count(), 25, "24 字符 + 省略号");
        assert!(title.ends_with('…'));

        // roundtrip
        let session = AiSessionFile {
            id: "s1".into(),
            title: title.clone(),
            created_at_ms: 1_000,
            updated_at_ms: 2_000,
            messages,
        };
        save_session_in(&dir, &session).unwrap();
        let listed = list_sessions_in(&dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "s1");
        assert_eq!(listed[0].title, title);
        let loaded = load_session_in(&dir, "s1").unwrap();
        assert_eq!(loaded.updated_at_ms, 2_000);
        assert_eq!(loaded.messages.len(), 2);

        // 相对时间
        let now = 200_000_000_u64;
        assert_eq!(relative_time(now, now - 30_000), "刚刚");
        assert_eq!(relative_time(now, now - 120_000), "2 分钟前");
        assert_eq!(relative_time(now, now - 7_200_000), "2 小时前");
        assert_eq!(relative_time(now, now - 172_800_000), "2 天前");

        // 删除后消失
        delete_session_in(&dir, "s1").unwrap();
        assert!(list_sessions_in(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_request_messages_replays_full_history_and_skips_empty_turns() {
        let messages = sample_messages();
        let wire = build_request_messages(&messages, false);
        // system 首位 + 全量重发（失败的空助手回合跳过后，两条 user 相邻合并）
        assert_eq!(wire.len(), 4, "{wire:?}");
        assert_eq!(wire[0].content, system_prompt(false));
        assert_eq!(wire[1].content, "查看端口占用");
        assert_eq!(wire[2].content, "可以用：");
        // 相邻 user 合并：正文 + 引用段（附加块拼进 wire 内容）
        assert!(
            wire[3].content.starts_with("换个方式\n\n"),
            "{:?}",
            wire[3].content
        );
        assert!(
            wire[3].content.contains("--- 附加上下文（来源：zsh）---"),
            "{:?}",
            wire[3].content
        );
        assert!(wire[3].content.contains("8080  LISTEN"));
    }

    #[test]
    fn build_request_messages_rejects_all_empty_history() {
        // 全空会话只剩 system：调用方（send）保证至少有一条 user，此处
        // 只断言组装本身不把空回合变成消息
        let wire = build_request_messages(
            &[AiMessage::Assistant {
                text: String::new(),
                thinking: "只有思考".into(),
                error: Some("已停止".into()),
                commands: None,
                tool_calls: Vec::new(),
            }],
            false,
        );
        // 只有思考段也无正文：不回发（Anthropic 空 content 非法）
        assert_eq!(wire.len(), 1, "{wire:?}");
    }

    /// 「+ 图片」读取（纯 fs 步）：五类支持扩展名 → IANA media_type +
    /// base64 输出（大小写扩展名同收）；未知扩展与超 [`MAX_IMAGE_BYTES`]
    /// 拒绝且原因可读。
    #[test]
    fn read_image_file_maps_extensions_and_rejects_unknown_and_oversize() {
        use base64::Engine as _;
        let base = std::env::temp_dir().join(format!("laterterm-ai-img-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let bytes = [0x89_u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        for (ext, media_type) in [
            ("png", "image/png"),
            ("jpg", "image/jpeg"),
            ("jpeg", "image/jpeg"),
            ("webp", "image/webp"),
            ("gif", "image/gif"),
        ] {
            let path = base.join(format!("pic.{ext}"));
            std::fs::write(&path, bytes).unwrap();
            let (got_media, got_base64) = read_image_file(&path).unwrap();
            assert_eq!(got_media, media_type, "扩展名 .{ext} 的 IANA 类型");
            assert_eq!(
                got_base64,
                base64::engine::general_purpose::STANDARD.encode(bytes),
                "扩展名 .{ext} 的 base64 输出"
            );
        }
        // 大写扩展名同收（to_ascii_lowercase 链）
        let upper = base.join("PIC.PNG");
        std::fs::write(&upper, bytes).unwrap();
        assert_eq!(read_image_file(&upper).unwrap().0, "image/png");
        // 未知扩展拒绝（不给模型喂 BMP 等未声明类型的字节）
        let bmp = base.join("pic.bmp");
        std::fs::write(&bmp, bytes).unwrap();
        let reason = read_image_file(&bmp).unwrap_err();
        assert!(
            reason.contains("仅支持 PNG / JPEG / WebP / GIF"),
            "{reason}"
        );
        // 超限拒绝（上限 = MAX_IMAGE_BYTES 原始字节，文案带 MiB 数值）
        let big = base.join("big.png");
        std::fs::write(&big, vec![b'a'; MAX_IMAGE_BYTES as usize + 1]).unwrap();
        let reason = read_image_file(&big).unwrap_err();
        assert!(reason.contains("MiB"), "{reason}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 带图 wire 投影：Image 附件 → `ChatMessage::user_with_images`
    /// （media_type/data_base64 原样携带），终端块文本段照拼、图片块正文
    /// 只留一句来源说明（来源标注「图片 {title}」）。
    #[test]
    fn build_request_messages_projects_image_attachments_to_multimodal_user() {
        let messages = [AiMessage::User {
            text: "看下这张截图".into(),
            attachments: vec![
                AiContextBlock {
                    kind: AiContextKind::Image {
                        media_type: "image/png".into(),
                        data_base64: "aGVsbG8=".into(),
                    },
                    title: "shot.png".into(),
                    text: String::new(),
                    truncated: false,
                },
                AiContextBlock {
                    kind: AiContextKind::Terminal { pane_id: PaneId(3) },
                    title: "zsh".into(),
                    text: "error: boom".into(),
                    truncated: false,
                },
            ],
        }];
        let wire = build_request_messages(&messages, false);
        assert_eq!(wire.len(), 2, "{wire:?}");
        assert_eq!(wire[1].role, laterterm_ai::ChatRole::User);
        assert_eq!(
            wire[1].images,
            vec![ChatImage {
                media_type: "image/png".into(),
                data_base64: "aGVsbG8=".into(),
            }],
            "图片原样携带进 images"
        );
        assert!(
            wire[1].content.starts_with("看下这张截图"),
            "{:?}",
            wire[1].content
        );
        assert!(
            wire[1]
                .content
                .contains("--- 附加上下文（来源：图片 shot.png）---"),
            "{:?}",
            wire[1].content
        );
        assert!(
            wire[1]
                .content
                .contains("（此附件为图片，已随本条消息以图像形式发送）"),
            "{:?}",
            wire[1].content
        );
        assert!(
            wire[1].content.contains("error: boom"),
            "终端块文本段照拼: {:?}",
            wire[1].content
        );
    }

    /// 纯图片回合（空正文 + 图）不按空内容跳过；相邻 user 消息一侧/两侧
    /// 带图时跳过合并、直接 push（合并只拼 content 会静默丢图，与
    /// tool_calls 同一防御行）。
    #[test]
    fn build_request_messages_sends_image_only_turns_and_merge_keeps_images() {
        let image = |data: &str| AiContextBlock {
            kind: AiContextKind::Image {
                media_type: "image/png".into(),
                data_base64: data.into(),
            },
            title: "pic.png".into(),
            text: String::new(),
            truncated: false,
        };
        // 纯图片回合：wire 仍含该 user 消息且带图
        let wire = build_request_messages(
            &[AiMessage::User {
                text: String::new(),
                attachments: vec![image("QQ==")],
            }],
            false,
        );
        assert_eq!(wire.len(), 2, "{wire:?}");
        assert_eq!(wire[1].images.len(), 1);
        assert_eq!(wire[1].images[0].data_base64, "QQ==");

        // 前纯文本 + 后带图：不合并（合并会丢后一条的图），各成一条消息
        let wire = build_request_messages(
            &[
                AiMessage::User {
                    text: "第一问".into(),
                    attachments: Vec::new(),
                },
                AiMessage::User {
                    text: String::new(),
                    attachments: vec![image("QQ==")],
                },
            ],
            false,
        );
        assert_eq!(wire.len(), 3, "{wire:?}");
        assert_eq!(wire[1].content, "第一问");
        assert!(wire[1].images.is_empty());
        assert_eq!(wire[2].images.len(), 1, "后一条带图不得在合并中丢图");

        // 两侧带图：两条消息图片各自保留
        let wire = build_request_messages(
            &[
                AiMessage::User {
                    text: String::new(),
                    attachments: vec![image("QQ==")],
                },
                AiMessage::User {
                    text: String::new(),
                    attachments: vec![image("Pg==")],
                },
            ],
            false,
        );
        assert_eq!(wire.len(), 3, "{wire:?}");
        assert_eq!(wire[1].images[0].data_base64, "QQ==");
        assert_eq!(wire[2].images[0].data_base64, "Pg==");
    }

    /// 会话存档含图 roundtrip：save → list → load 后 Image 附件的
    /// media_type/data_base64/title 等值保留（serde 链全 derive，纯图片
    /// 回合也随会话存档）。
    #[test]
    fn session_file_roundtrip_preserves_image_attachments() {
        use super::{delete_session_in, list_sessions_in, load_session_in, save_session_in};
        let dir =
            std::env::temp_dir().join(format!("laterterm-ai-img-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let messages = vec![AiMessage::User {
            text: String::new(),
            attachments: vec![AiContextBlock {
                kind: AiContextKind::Image {
                    media_type: "image/webp".into(),
                    data_base64: "UklGRg==".into(),
                },
                title: "截屏.webp".into(),
                text: String::new(),
                truncated: false,
            }],
        }];
        let session = AiSessionFile {
            id: "img1".into(),
            title: session_title(&messages),
            created_at_ms: 1,
            updated_at_ms: 2,
            messages,
        };
        save_session_in(&dir, &session).unwrap();
        assert_eq!(list_sessions_in(&dir).len(), 1);
        let loaded = load_session_in(&dir, "img1").unwrap();
        let AiMessage::User { attachments, .. } = &loaded.messages[0] else {
            panic!("应为 user 消息: {:?}", loaded.messages);
        };
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            attachments[0].kind,
            AiContextKind::Image {
                media_type: "image/webp".into(),
                data_base64: "UklGRg==".into(),
            },
            "media_type/data_base64 等值保留"
        );
        assert_eq!(attachments[0].title, "截屏.webp");
        assert_eq!(
            list_sessions_in(&dir)[0].updated_at_ms,
            2,
            "摘要 list 保留 updated_at_ms（排序/展示字段）"
        );
        delete_session_in(&dir, "img1").unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 落盘门槛（persist_ai_session 同口径）：纯图片回合（空正文 + 附件）
    /// 算用户回合——否则纯图片会话永不落盘、新建/切配置后整段丢失。
    #[test]
    fn has_user_turn_counts_image_only_turns() {
        let empty: Vec<AiMessage> = Vec::new();
        assert!(!has_user_turn(&empty));
        assert!(!has_user_turn(&[AiMessage::User {
            text: "   ".into(),
            attachments: Vec::new(),
        }]));
        let image = || AiContextBlock {
            kind: AiContextKind::Image {
                media_type: "image/png".into(),
                data_base64: "QQ==".into(),
            },
            title: "a.png".into(),
            text: String::new(),
            truncated: false,
        };
        // 空正文 + 图片 = 用户回合（send_ai_message 放行的合法发送）
        assert!(has_user_turn(&[AiMessage::User {
            text: String::new(),
            attachments: vec![image()],
        }]));
        assert!(has_user_turn(&[AiMessage::User {
            text: "看图".into(),
            attachments: Vec::new(),
        }]));
    }
}
