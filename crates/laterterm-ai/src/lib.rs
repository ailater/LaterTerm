//! laterterm-ai — AI 助手协议客户端（OpenAI 兼容 / Anthropic 双协议）。
//!
//! 职责五件：请求 URL/体/头构造（纯函数，含工具定义与工具消息的协议专属
//! 组装，§3.2/§3.3）、SSE 逐行解析（纯函数）、[`spawn_chat_stream`]/
//! [`spawn_chat_turn`] 专属线程流式请求（工具调用碎片在读线程聚合成品）、
//! [`spawn_models_fetch`] 专属线程模型列表拉取（GET {base}/models，设置弹窗
//! 「拉取模型列表」用）。零 GPUI；失败语义按设计 §4.5——绝不把失败翻译成
//! 成功，所有失败都折成 `Failed` 事件（聊天）/ `Err(AiError)`（模型列表）
//! 送达 UI。
//!
//! ## 为什么是 ureq 3 + 专用线程
//!
//! 仓库既定选型（laterterm-app/src/update_check.rs 模块头）：gpui http 通道
//! 默认 NullHttpClient 且未接线，不可用；ureq 是同步 API，免 async runtime，
//! TLS 走 rustls feature（内嵌 webpki 根证书）。阻塞 IO 走专属线程是仓库
//! 惯例（laterterm-ssh 网络线程同款），流事件经 flume 回主线程由 app 层泵。
//!
//! ## 发送形态：serde 序列化为字节后 `.send(bytes)` + 手工 content-type
//!
//! `send_json` 在 `#[cfg(feature = "json")]` 门内（ureq request.rs:651），
//! workspace 声明 `default-features = false, features = ["rustls"]` 不含该
//! feature，不可调；`AsSendBody` 对 `&[u8]`/`Vec<u8>`/`&str` 已实现
//! （ureq send_body.rs:293-325）。因此请求体先 `serde_json::to_vec` 再
//! `.send(bytes)`，`content-type: application/json` 手工上。
//!
//! ## Key 卫生
//!
//! API Key 只在本 crate 内存态流转（构造鉴权头），不落盘、不进日志；错误
//! 文案只用固定中文标签 + 服务端错误 type/code 机器标识——刻意不透传服务端
//! 自由文本 message（OpenAI 401 的 message 会回显 Key 前缀 sk-…），见
//! [`server_error_label`]。

use laterterm_config::ai::is_reserved_header_name;
use laterterm_config::{AiConfig, AiProvider};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{BufRead, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// 连接建立（含 DNS/TLS 握手）总预算：10 秒（设计 §4.4）。
pub const TIMEOUT_CONNECT_SECS: u64 = 10;
/// 等响应头总预算：60 秒。语义 = 头部到达即停用，正文流读取不在其覆盖内
/// （ureq config.rs timeout_recv_response 文档原文），恰是流式所需。
pub const TIMEOUT_RECV_RESPONSE_SECS: u64 = 60;
/// 错误响应体读取上限（字节）：4xx/5xx 的 error body 足够，防服务端回超大
/// HTML 错误页拖住读线程。
pub const MAX_ERROR_BODY_BYTES: u64 = 64 * 1024;
/// Anthropic 协议版本头固定值（设计 §4.2）。
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

// ---------------------------------------------------------------- 对话模型

/// 对话消息角色。OpenAI 兼容协议里 system 是消息角色，tool 是工具结果消息
/// 角色；Anthropic 协议里 system 提升为请求体顶层字段、tool 结果折叠进
/// user 消息的 tool_result 块（见 [`anthropic_wire_messages`]）。
/// 内存 IR 定位（同 [`ChatMessage`]），不 derive Serialize——wire 形状由
/// 协议专属组装 struct 决定（设计 §3.1 R7）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatRole {
    System,
    User,
    Assistant,
    /// 工具结果消息（OpenAI role "tool"）。
    Tool,
}

impl ChatRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// 一次工具调用（协议无关 IR）。`arguments_json` 统一为 JSON **字符串**：
/// OpenAI 线形本就是字符串（官方 schema 明言模型可能产出非法 JSON，必须
/// parse+validate）；Anthropic 的 input 是对象，组装期解析后进 tool_use 块
/// （[`anthropic_wire_messages`]）。存 String 而非 serde_json::Value：
/// ChatMessage/ChatDelta 均是 PartialEq+Eq，Value 不便入 Eq 类型族。
/// Serialize/Deserialize：AI 会话持久化把工具活动随 AiMessage 存档/回放
/// （app 层 AiMessage 的 serde 链）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

/// 工具定义（app 层构造，协议层只做形状转换）。`parameters_json` 是 JSON
/// Schema 对象的 JSON 文本；请求组装期 parse 校验，失败拒绝发请求（§3.1）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters_json: String,
}

/// 一条对话消息（app 层组装；上下文附加块已由 app 侧拼进 content，本 crate
/// 只做协议形状转换，不感知附加块语义）。**内存 IR，不直接上 wire**——
/// wire 形状由协议专属组装 struct（[`OpenAiWireMessage`] /
/// [`AnthropicWireMessage`]）决定，「无工具会话字段不上 wire」由组装侧保证，
/// 故不 derive Serialize（§3.1 R7）。
/// 用户消息附带的一张图（多模态视觉输入，仅 user 角色消费）：media_type
/// 为 IANA 图片类型（image/png 等），data_base64 为原始字节的标准 base64。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatImage {
    pub media_type: String,
    pub data_base64: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    /// 仅 User：随消息发送的图片（多模态）。空 = 线形与纯文本逐字节一致。
    pub images: Vec<ChatImage>,
    /// 仅 Assistant：本条消息携带的工具调用（回路回放投影源）。
    pub tool_calls: Vec<ToolCallRequest>,
    /// 仅 Tool：配对的调用 id。
    pub tool_call_id: Option<String>,
    /// 仅 Tool：结果是否失败。**IR/Anthropic 承载位**：OpenAI 组装为独立
    /// 线形 `{role:"tool", tool_call_id, content}`——is_error **无条件省略**
    /// （OpenAI 协议的 tool 消息无此字段，Azure OpenAI 等严格端点拒协议外
    /// 字段，且失败语义本就由 content 承载）；Anthropic 侧映射
    /// tool_result.is_error（§3.3）。
    pub is_error: bool,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: false,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: false,
        }
    }

    /// 带图片的用户消息（多模态视觉输入）。
    pub fn user_with_images(content: impl Into<String>, images: Vec<ChatImage>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            images,
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: false,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: false,
        }
    }

    /// 工具结果消息（role Tool；tool_call_id/is_error 是必填语义位）。
    pub fn tool(
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self {
            role: ChatRole::Tool,
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            is_error,
        }
    }
}

/// 一次回合的 token 用量（双协议归一）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// 流中一次工具调用的开始（OpenAI：delta.tool_calls 首增量，仅该增量携带
/// id/name；Anthropic：content_block_start(type=tool_use)，id+name 齐备）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCallStart {
    pub index: usize,
    pub id: String,
    pub name: String,
}

/// 工具参数字符串碎片（两协议归一：OpenAI function.arguments 片段 /
/// Anthropic input_json_delta.partial_json，纯追加；读线程聚合，绝不流式
/// parse——partial_json 中途非法是常态）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolArgsDelta {
    pub index: usize,
    pub fragment: String,
}

/// 一行 SSE 解出的增量。字段多为 None 属正常：两协议的事件粒度不同
/// （如 Anthropic 把用量拆在 message_start / message_delta 两处）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChatDelta {
    /// 正文增量。
    pub text: Option<String>,
    /// 思考段增量（DeepSeek/Kimi reasoning_content / Anthropic thinking_delta）。
    pub thinking: Option<String>,
    /// 结束原因（OpenAI finish_reason / Anthropic stop_reason，如 "stop"、
    /// "end_turn"）。
    pub stop_reason: Option<String>,
    /// 用量增量（可能与已有用量并存，读线程按 [`merge_usage`] 归并）。
    pub usage: Option<StreamUsage>,
    /// 工具调用开始（§3.4；聚合态放读线程，parse_line 保持无状态纯函数）。
    pub tool_start: Option<ToolCallStart>,
    /// 工具参数字符串碎片。
    pub tool_args_delta: Option<ToolArgsDelta>,
    /// 参数收口索引（仅 Anthropic content_block_stop 提供；OpenAI 无逐块
    /// 收口，由 finish_reason="tool_calls"/流终止整体收口）。
    pub tool_end_index: Option<usize>,
}

/// 单行 SSE 的解析结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SseOutcome {
    /// 忽略行：空行（事件分隔）、`:` 注释、event:/id: 等非 data 字段行、
    /// 无渲染语义的 data 事件（ping、text 类 content_block_start、role-only
    /// chunk…；工具类 content_block_start/stop/input_json_delta 已捕获为
    /// 增量，§3.4）。
    Skip,
    /// 流终止：`data: [DONE]` 哨兵（双协议统一兼容——Anthropic 官方无哨兵，
    /// 网关转发常追加，对它属防御性兼容）或 Anthropic `message_stop`。
    Done,
    /// 一段增量。
    Delta(ChatDelta),
}

// ---------------------------------------------------------------- 流事件

/// 一回合流式请求的事件（flume unbounded 通道送达 app 泵；泵的非阻塞排空
/// 范式照 watch_config_files 由 app 层做，不在本 crate 职责内）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiStreamEvent {
    /// 正文增量。
    Delta { text: String },
    /// 思考段增量。
    Thinking { text: String },
    /// 回合正常结束（流被 UI 停止钮取消时不发 Done——UI 侧置位即封板）。
    /// `tool_calls` 非空 = 模型发起了工具调用（回路信号）：读线程把流中
    /// 碎片聚合成品（收口校验通过）后随本事件一次性送达，与 stop_reason/
    /// usage 的聚合转发同形态（§3.4）；app 层回路判据统一用它，不解析两
    /// 协议各自的 stop_reason 字面量。
    Done {
        stop_reason: Option<String>,
        usage: Option<StreamUsage>,
        tool_calls: Vec<ToolCallRequest>,
    },
    /// 回合失败。展示口径（app 层按回合内是否已收到正文二分）：
    /// 已收到正文 → 尾部灰色「（流中断：…）」；无正文 → 红边错误卡。
    /// 请求前失败（鉴权/限流/代理解析等）与流中断共用本事件。
    Failed { message: String },
}

/// 一回合失败的可展示原因（§4.5）。`message` 已是中文成品文案，可直接
/// 渲染；不含 Key 任何片段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiError {
    pub message: String,
    /// 429 retry-after 头解析出的秒数（仅数字秒形态；HTTP 日期形态不解析）。
    /// 秒数已同时烤进 message 文案，UI 只在想做倒计时时才用本字段。
    pub retry_after_secs: Option<u64>,
}

impl AiError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retry_after_secs: None,
        }
    }
}

// ---------------------------------------------------------------- 请求构造

/// 解析请求 URL（§4.2）：endpoint 空取 provider 默认端点；OpenAI 兼容按
/// 用户填的完整 base 拼 `/chat/completions`（中转站惯例给到 `/v1` 这级），
/// Anthropic 拼 `/v1/messages`；末尾多余 `/` 归一剥掉。
pub fn request_url(config: &AiConfig) -> Result<String, String> {
    let base = if config.endpoint.trim().is_empty() {
        config.provider.default_endpoint()
    } else {
        config.endpoint.trim()
    };
    let base = base.trim_end_matches('/');
    match config.provider {
        AiProvider::OpenAiCompatible if !base.is_empty() => Ok(format!("{base}/chat/completions")),
        AiProvider::Anthropic if !base.is_empty() => Ok(format!("{base}/v1/messages")),
        AiProvider::Unknown => Err("未知提供商无法构造请求（请先在设置中修正 provider）".into()),
        _ => Err("端点为空且该提供商没有默认端点".into()),
    }
}

/// OpenAI 兼容请求体。第三方兼容端点普遍只认 `max_tokens`（官方新名
/// `max_completion_tokens` 不双发，按 provider 定死，§4.2）；
/// `stream_options.include_usage` 打开后最后一个 chunk 才携带 usage。
/// `tools`/`tool_choice` 只在带工具的回合出现（skip-if-empty）：不带工具的
/// 会话序列化字节与一期逐字节一致（§3.2 硬要求 2）。
#[derive(Serialize)]
struct OpenAiChatRequest<'a> {
    model: &'a str,
    messages: Vec<OpenAiWireMessage<'a>>,
    max_tokens: u32,
    stream: bool,
    stream_options: OpenAiStreamOptions,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OpenAiTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct OpenAiStreamOptions {
    include_usage: bool,
}

/// OpenAI 线上消息形状（内存 IR [`ChatMessage`] 的 OpenAI 投影）：
/// 普通消息 `{role, content}` 与一期逐字节一致；带 tool_calls 的 assistant
/// 消息 content 出字符串或 null（有调用且正文为空时出 null，官方线形允许
/// 两者）；tool 结果消息出独立线形 `{role:"tool", tool_call_id, content}`
/// ——**is_error 无条件省略**（组装 struct 无此字段，§3.1 R7：严格端点拒
/// 协议外字段）。
#[derive(Debug, Serialize)]
struct OpenAiWireMessage<'a> {
    role: &'a str,
    content: OpenAiContent<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OpenAiToolCall<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
}

/// content 的字符串/null/多模态块数组三形态（untagged；Null 变体无载荷，
/// 序列化为 JSON null；Parts 仅在 user 消息带图片时出现，其余线形不变）。
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum OpenAiContent<'a> {
    Text(&'a str),
    Null,
    Parts(Vec<OpenAiContentPart<'a>>),
}

/// OpenAI 多模态 content 块（官方线形：text / image_url 两类）。
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OpenAiContentPart<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: OpenAiImageUrl<'a> },
}

#[derive(Debug, Serialize)]
struct OpenAiImageUrl<'a> {
    url: std::borrow::Cow<'a, str>,
}

#[derive(Debug, Serialize)]
struct OpenAiToolCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    call_type: &'a str,
    function: OpenAiFunctionCall<'a>,
}

#[derive(Debug, Serialize)]
struct OpenAiFunctionCall<'a> {
    name: &'a str,
    /// JSON 字符串（官方线形即如此，不在此层 parse）。
    arguments: &'a str,
}

impl<'a> OpenAiWireMessage<'a> {
    fn from_chat(message: &'a ChatMessage) -> Self {
        let has_tool_calls = !message.tool_calls.is_empty();
        // 多模态：仅 user 角色带图时 content 出块数组（text 在前，图片随后
        // 以 data URL 携带）；其余线形与纯文本完全一致。
        let content = if message.role == ChatRole::User && !message.images.is_empty() {
            let mut parts = Vec::with_capacity(message.images.len() + 1);
            if !message.content.is_empty() {
                parts.push(OpenAiContentPart::Text {
                    text: message.content.as_str(),
                });
            }
            for image in &message.images {
                parts.push(OpenAiContentPart::ImageUrl {
                    image_url: OpenAiImageUrl {
                        url: std::borrow::Cow::Owned(format!(
                            "data:{};base64,{}",
                            image.media_type, image.data_base64
                        )),
                    },
                });
            }
            OpenAiContent::Parts(parts)
        } else if has_tool_calls && message.content.is_empty() {
            OpenAiContent::Null
        } else {
            OpenAiContent::Text(message.content.as_str())
        };
        Self {
            role: message.role.as_str(),
            content,
            tool_calls: has_tool_calls.then(|| {
                message
                    .tool_calls
                    .iter()
                    .map(|call| OpenAiToolCall {
                        id: call.id.as_str(),
                        call_type: "function",
                        function: OpenAiFunctionCall {
                            name: call.name.as_str(),
                            arguments: call.arguments_json.as_str(),
                        },
                    })
                    .collect()
            }),
            tool_call_id: (message.role == ChatRole::Tool)
                .then_some(message.tool_call_id.as_deref())
                .flatten(),
        }
    }
}

/// OpenAI 工具定义线形。`strict:false`：不启用严格出参（工具结果在 app 侧
/// parse+validate，§4.1）。
#[derive(Debug, Serialize)]
struct OpenAiTool<'a> {
    #[serde(rename = "type")]
    tool_type: &'a str,
    function: OpenAiFunctionDefinition<'a>,
}

#[derive(Debug, Serialize)]
struct OpenAiFunctionDefinition<'a> {
    name: &'a str,
    description: &'a str,
    parameters: serde_json::Value,
    strict: bool,
}

/// Anthropic 请求体：system 是顶层字段（非消息角色）；`max_tokens` 协议必填。
/// `messages` 线形两态见 [`AnthropicWireMessage`]；`tools`/`tool_choice`
/// skip-if-empty 同 OpenAI 侧（§3.2）。
#[derive(Serialize)]
struct AnthropicChatRequest<'a> {
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    messages: Vec<AnthropicWireMessage<'a>>,
    max_tokens: u32,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,
}

/// Anthropic 工具定义线形（schema 承载位叫 input_schema，与 OpenAI 的
/// parameters 不同名）。
#[derive(Debug, Serialize)]
struct AnthropicTool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: serde_json::Value,
}

/// Anthropic 线上消息形状（纯函数 [`anthropic_wire_messages`] 的产出）：
/// 不含工具的会话 = 字符串 content（与一期线形逐字节一致）；含工具的会话
/// = content 块数组（text / tool_use / tool_result）。仅 Serialize 暴露
/// wire 形状（字段私有，不直接上 wire 的纪律由 [`request_body`] 保证）。
#[derive(Debug, Serialize)]
pub struct AnthropicWireMessage<'a> {
    role: &'a str,
    content: AnthropicContent<'a>,
}

/// content 的字符串/块数组双形态（untagged，按装配时的变体出线）。
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum AnthropicContent<'a> {
    Text(&'a str),
    Blocks(Vec<AnthropicBlock<'a>>),
}

/// Anthropic content 块（官方块形状；tool_result.is_error 承载
/// [`ChatMessage::is_error`]，false 时省略——官方可选布尔，缺省即 false）。
#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AnthropicBlock<'a> {
    Text {
        text: &'a str,
    },
    ToolUse {
        id: &'a str,
        name: &'a str,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: &'a str,
        content: &'a str,
        #[serde(skip_serializing_if = "is_false")]
        is_error: bool,
    },
    Image {
        source: AnthropicImageSource<'a>,
    },
}

/// Anthropic 图片 source（官方线形：base64 直载）。
#[derive(Debug, Serialize)]
struct AnthropicImageSource<'a> {
    #[serde(rename = "type")]
    source_type: &'a str,
    media_type: &'a str,
    data: &'a str,
}

/// serde skip_serializing_if 谓词：false 时省略字段。
fn is_false(value: &bool) -> bool {
    !*value
}

/// 构造请求体字节（serde 序列化为字节，之后 `.send(bytes)` + 手工
/// content-type，§4.2）。无工具会话入口：序列化结果与一期逐字节一致
/// （回归门：一期请求构造/请求线断言单测零改动通过即 wire 形状不变的活
/// 证明，§3.2）；带工具的回合走 [`request_body_with_tools`]。
pub fn request_body(config: &AiConfig, messages: &[ChatMessage]) -> Result<Vec<u8>, String> {
    request_body_with_tools(config, messages, &[])
}

/// 构造带工具定义的请求体字节（§3.2）。`tools` 为空时与 [`request_body`]
/// 逐字节一致（tools/tool_choice 均 skip-if-empty；工具 schema 的
/// parameters_json 解析失败 → 整条请求 Err，拒绝发请求）。
pub fn request_body_with_tools(
    config: &AiConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
) -> Result<Vec<u8>, String> {
    match config.provider {
        AiProvider::Unknown => Err("未知提供商无法构造请求体".into()),
        AiProvider::OpenAiCompatible => {
            if messages.is_empty() {
                return Err("消息列表为空".into());
            }
            serialize_body(&OpenAiChatRequest {
                model: config.model.trim(),
                messages: messages.iter().map(OpenAiWireMessage::from_chat).collect(),
                max_tokens: config.max_output_tokens,
                stream: true,
                stream_options: OpenAiStreamOptions {
                    include_usage: true,
                },
                tools: tools
                    .iter()
                    .map(openai_tool)
                    .collect::<Result<Vec<_>, _>>()?,
                tool_choice: (!tools.is_empty()).then(|| serde_json::Value::String("auto".into())),
            })
        }
        AiProvider::Anthropic => {
            // system 提升为顶层字段；多条 system 消息以空行拼接；其余角色进 messages
            let system: Vec<&str> = messages
                .iter()
                .filter(|message| message.role == ChatRole::System)
                .map(|message| message.content.trim())
                .filter(|content| !content.is_empty())
                .collect();
            let dialog: Vec<&ChatMessage> = messages
                .iter()
                .filter(|message| message.role != ChatRole::System)
                .collect();
            if dialog.is_empty() {
                return Err("消息列表为空：Anthropic 协议至少需要一条 user/assistant 消息".into());
            }
            serialize_body(&AnthropicChatRequest {
                model: config.model.trim(),
                system: (!system.is_empty()).then(|| system.join("\n\n")),
                messages: anthropic_wire_messages_of(&dialog)?,
                max_tokens: config.max_output_tokens,
                stream: true,
                tools: tools
                    .iter()
                    .map(anthropic_tool)
                    .collect::<Result<Vec<_>, _>>()?,
                tool_choice: (!tools.is_empty()).then(|| serde_json::json!({ "type": "auto" })),
            })
        }
    }
}

/// 工具 schema 的 JSON 文本 parse 校验（§3.1「构造期 parse 校验，失败拒绝
/// 发请求」；OpenAI parameters / Anthropic input_schema 共用）。
fn parse_tool_parameters(tool: &ToolDefinition) -> Result<serde_json::Value, String> {
    serde_json::from_str(&tool.parameters_json).map_err(|error| {
        format!(
            "工具 {} 的 parameters_json 不是合法 JSON：{error}",
            tool.name
        )
    })
}

/// [`ToolDefinition`] → OpenAI 线形（`strict:false` 不启用严格出参，§4.1）。
fn openai_tool(tool: &ToolDefinition) -> Result<OpenAiTool<'_>, String> {
    Ok(OpenAiTool {
        tool_type: "function",
        function: OpenAiFunctionDefinition {
            name: tool.name.as_str(),
            description: tool.description.as_str(),
            parameters: parse_tool_parameters(tool)?,
            strict: false,
        },
    })
}

/// [`ToolDefinition`] → Anthropic 线形（schema 承载位 input_schema）。
fn anthropic_tool(tool: &ToolDefinition) -> Result<AnthropicTool<'_>, String> {
    Ok(AnthropicTool {
        name: tool.name.as_str(),
        description: tool.description.as_str(),
        input_schema: parse_tool_parameters(tool)?,
    })
}

/// Anthropic 消息线形组装（§3.3 纯函数，无 IO；详情见
/// [`anthropic_wire_messages_of`]）。
pub fn anthropic_wire_messages(
    messages: &[ChatMessage],
) -> Result<Vec<AnthropicWireMessage<'_>>, String> {
    let dialog: Vec<&ChatMessage> = messages.iter().collect();
    anthropic_wire_messages_of(&dialog)
}

/// Anthropic 消息线形组装（§3.3，按借用切片工作，`request_body_with_tools`
/// 的 Anthropic 臂直接喂已过滤的 dialog）。
///
/// - **分流门**：会话不含任何工具消息（无 Tool 角色、assistant 无
///   tool_calls）→ 逐条出字符串 content 线形，与一期线形逐字节一致（一期
///   路径字节不变）；
/// - 否则逐条转块数组：assistant 出「text 块（正文非空时）+ tool_use 块」
///   （arguments_json 解析失败 → 整条请求 Err，该消息入账前 app 层已校验，
///   此为最后一道防线）；tool 结果块与相邻的普通 user 文本合并进**同一条
///   user 消息**的块数组（Anthropic 要求 tool_result 在紧随 tool_use 的
///   user 消息里，且线形 roles 必须交替；app 层组装顺序保证 user 文本与
///   工具结果不相邻，见设计 §6.3，此处合并是防御口径）。
///
/// 入参应为已剥离 system 的对话消息；混入的 system 消息跳过（system 提升
/// 是 `request_body_with_tools` 的既有逻辑）。
fn anthropic_wire_messages_of<'a>(
    messages: &[&'a ChatMessage],
) -> Result<Vec<AnthropicWireMessage<'a>>, String> {
    let dialog: Vec<&&ChatMessage> = messages
        .iter()
        .filter(|message| message.role != ChatRole::System)
        .collect();
    let plain = dialog.iter().all(|message| {
        message.tool_calls.is_empty() && message.images.is_empty() && message.role != ChatRole::Tool
    });
    let mut out: Vec<AnthropicWireMessage<'_>> = Vec::with_capacity(dialog.len());
    if plain {
        for message in dialog {
            out.push(AnthropicWireMessage {
                role: message.role.as_str(),
                content: AnthropicContent::Text(message.content.as_str()),
            });
        }
        return Ok(out);
    }
    // 块数组路径：相邻 Tool 结果 / user 文本挂进同一条 pending user 消息
    let mut pending_user_blocks: Vec<AnthropicBlock<'_>> = Vec::new();
    for message in dialog {
        match message.role {
            ChatRole::System => unreachable!("循环前已过滤 system 消息"),
            ChatRole::User => {
                if !message.content.is_empty() {
                    pending_user_blocks.push(AnthropicBlock::Text {
                        text: message.content.as_str(),
                    });
                }
                for image in &message.images {
                    pending_user_blocks.push(AnthropicBlock::Image {
                        source: AnthropicImageSource {
                            source_type: "base64",
                            media_type: image.media_type.as_str(),
                            data: image.data_base64.as_str(),
                        },
                    });
                }
            }
            ChatRole::Tool => {
                pending_user_blocks.push(AnthropicBlock::ToolResult {
                    tool_use_id: message.tool_call_id.as_deref().unwrap_or_default(),
                    content: message.content.as_str(),
                    is_error: message.is_error,
                });
            }
            ChatRole::Assistant => {
                if !pending_user_blocks.is_empty() {
                    out.push(flush_user_blocks(&mut pending_user_blocks));
                }
                let mut blocks: Vec<AnthropicBlock<'_>> = Vec::new();
                if !message.content.is_empty() {
                    blocks.push(AnthropicBlock::Text {
                        text: message.content.as_str(),
                    });
                }
                for call in &message.tool_calls {
                    let input: serde_json::Value = serde_json::from_str(&call.arguments_json)
                        .map_err(|error| {
                            format!("工具 {} 的调用参数不是合法 JSON：{error}", call.name)
                        })?;
                    blocks.push(AnthropicBlock::ToolUse {
                        id: call.id.as_str(),
                        name: call.name.as_str(),
                        input,
                    });
                }
                out.push(AnthropicWireMessage {
                    role: "assistant",
                    content: AnthropicContent::Blocks(blocks),
                });
            }
        }
    }
    if !pending_user_blocks.is_empty() {
        out.push(flush_user_blocks(&mut pending_user_blocks));
    }
    Ok(out)
}

/// 把挂起的 user 侧块（tool_result / 相邻 user 文本）收成一条 user 消息。
fn flush_user_blocks<'a>(blocks: &mut Vec<AnthropicBlock<'a>>) -> AnthropicWireMessage<'a> {
    AnthropicWireMessage {
        role: "user",
        content: AnthropicContent::Blocks(std::mem::take(blocks)),
    }
}

fn serialize_body<T: Serialize>(request: &T) -> Result<Vec<u8>, String> {
    serde_json::to_vec(request).map_err(|error| format!("请求体序列化失败：{error}"))
}

/// 构造请求头清单（按应用顺序）。鉴权头按 provider 定死；`content-type`
/// 手工上（send_json 在 json feature 门内，§4.2）。自定义头原样透传，保留
/// 头名在此跳过——保存期 validate 拒绝、载入期 sanitize 剔除之外的最后
/// 一道防线：`.header()` 是追加语义（http HeaderMap），撞名会叠出双头。
pub fn request_headers(config: &AiConfig, key: &str) -> Vec<(String, String)> {
    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    match config.provider {
        AiProvider::OpenAiCompatible => {
            headers.push(("authorization".to_string(), format!("Bearer {key}")));
        }
        AiProvider::Anthropic => {
            headers.push(("x-api-key".to_string(), key.to_string()));
            headers.push((
                "anthropic-version".to_string(),
                ANTHROPIC_VERSION.to_string(),
            ));
        }
        AiProvider::Unknown => {}
    }
    for (name, value) in &config.custom_headers {
        let name = name.trim();
        if is_reserved_header_name(name) {
            continue;
        }
        headers.push((name.to_string(), value.clone()));
    }
    headers
}

// ---------------------------------------------------------------- SSE 解析

/// 解析一行 SSE（§4.3，纯函数零 IO，fixture 行序列直接单测）。
///
/// 失败（非 JSON 的 data 行、流中错误事件）返回携带中文原因的 Err——读线程
/// 折成 `流中断：…` 的 Failed 事件，绝不吞行继续。
pub fn parse_line(provider: AiProvider, line: &str) -> Result<SseOutcome, String> {
    // BufRead::lines 已剥 \n；裸 \r 行尾兜底剥
    let line = line.strip_suffix('\r').unwrap_or(line);
    // 空行（SSE 事件分隔）与 `:` 注释行跳过
    if line.is_empty() || line.starts_with(':') {
        return Ok(SseOutcome::Skip);
    }
    // 只关心 data 字段；event:/id:/retry: 等字段行忽略
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(SseOutcome::Skip);
    };
    // 兼容 "data: x" 与 "data:x" 两种空格形态
    let data = data.strip_prefix(' ').unwrap_or(data).trim();
    if data.is_empty() {
        return Ok(SseOutcome::Skip);
    }
    // [DONE] 哨兵：两协议统一接受（Anthropic 侧为网关追加的防御性兼容，§4.2）
    if data == "[DONE]" {
        return Ok(SseOutcome::Done);
    }
    let value: serde_json::Value =
        serde_json::from_str(data).map_err(|error| format!("响应行不是有效 JSON：{error}"))?;
    // 流中错误事件（OpenAI 中转站常发 data: {"error": …}；Anthropic
    // event:error 的 data 同形）：如实失败，绝不当作空增量吞掉
    if let Some(error) = value.get("error") {
        let label = server_error_label(error).unwrap_or_else(|| "未知错误".to_string());
        return Err(format!("流中出现错误事件（服务端标识：{label}）"));
    }
    match provider {
        AiProvider::OpenAiCompatible => Ok(normalize_delta(parse_openai_delta(&value))),
        AiProvider::Anthropic => parse_anthropic_delta(&value),
        AiProvider::Unknown => Err("未知提供商无法解析响应".into()),
    }
}

/// 全空增量归一为 Skip：role-only chunk、ping、text 类 content_block_start、
/// signature_delta 等「无渲染语义」的 data 事件不再向上送达。工具字段
/// （tool_start/tool_args_delta/tool_end_index）参与默认值比较——「只带工具
/// 数据」的增量天然非默认，不会被吞（§3.4 禁改点：判「默认值 → Skip」的
/// 口径不因工具字段增加而失效）。
fn normalize_delta(delta: ChatDelta) -> SseOutcome {
    if delta == ChatDelta::default() {
        SseOutcome::Skip
    } else {
        SseOutcome::Delta(delta)
    }
}

/// OpenAI 兼容协议映射：`choices[0].delta.content` / `delta.reasoning_content`
/// （DeepSeek/Kimi 思考段）/ `finish_reason`；无 choices 的行只可能带 usage
/// （`stream_options.include_usage` 打开后的最后一块，choices 为空数组）。
fn parse_openai_delta(value: &serde_json::Value) -> ChatDelta {
    let mut delta = ChatDelta::default();
    if let Some(choice) = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
    {
        let piece = choice.get("delta");
        delta.text = piece
            .and_then(|piece| piece.get("content"))
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        delta.thinking = piece
            .and_then(|piece| piece.get("reasoning_content"))
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        // 非 final chunk 的 finish_reason 是 JSON null，as_str 得 None
        delta.stop_reason = choice
            .get("finish_reason")
            .and_then(serde_json::Value::as_str)
            .filter(|reason| !reason.is_empty())
            .map(str::to_string);
        // 工具调用增量（§3.4）：官方流式形态是每个 chunk 的 delta.tool_calls
        // 带一条增量——首增量携带 id/type/function.name（后续同 index 增量
        // 只有 function.arguments 字符串碎片，纯追加）；arguments 空串不产
        // 碎片。一 chunk 带多条目的中转形态取首条（ChatDelta 单槽，其余
        // 条目由后续 chunk 承载）。
        if let Some(entry) = piece
            .and_then(|piece| piece.get("tool_calls"))
            .and_then(serde_json::Value::as_array)
            .and_then(|entries| entries.first())
        {
            let index = entry
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as usize;
            let id = entry
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let name = entry
                .pointer("/function/name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if !id.is_empty() || !name.is_empty() {
                delta.tool_start = Some(ToolCallStart {
                    index,
                    id: id.to_string(),
                    name: name.to_string(),
                });
            }
            let fragment = entry
                .pointer("/function/arguments")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if !fragment.is_empty() {
                delta.tool_args_delta = Some(ToolArgsDelta {
                    index,
                    fragment: fragment.to_string(),
                });
            }
        }
    }
    // `"usage": null`（非 final chunk 常态）经 parse_openai_usage 得 None
    delta.usage = value.get("usage").and_then(parse_openai_usage);
    delta
}

fn parse_openai_usage(value: &serde_json::Value) -> Option<StreamUsage> {
    Some(StreamUsage {
        input_tokens: value.get("prompt_tokens")?.as_u64()?,
        output_tokens: value.get("completion_tokens")?.as_u64()?,
    })
}

/// Anthropic 协议映射（§4.2 增量行）：message_start（input 用量）→
/// content_block_delta（text_delta / thinking_delta）→ message_delta
/// （stop_reason + output 用量）→ message_stop（终止）。
fn parse_anthropic_delta(value: &serde_json::Value) -> Result<SseOutcome, String> {
    // 官方流以 message_stop 收尾；终止在此定死，不依赖 EOF
    if value.get("type").and_then(serde_json::Value::as_str) == Some("message_stop") {
        return Ok(SseOutcome::Done);
    }
    let kind = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let delta = match kind {
        "message_start" => ChatDelta {
            usage: value
                .pointer("/message/usage")
                .and_then(parse_anthropic_usage),
            ..ChatDelta::default()
        },
        "message_delta" => ChatDelta {
            stop_reason: value
                .pointer("/delta/stop_reason")
                .and_then(serde_json::Value::as_str)
                .filter(|reason| !reason.is_empty())
                .map(str::to_string),
            usage: value.get("usage").and_then(parse_anthropic_usage),
            ..ChatDelta::default()
        },
        "content_block_delta" => {
            let piece = value.get("delta");
            match piece
                .and_then(|piece| piece.get("type"))
                .and_then(serde_json::Value::as_str)
            {
                Some("text_delta") => ChatDelta {
                    text: piece
                        .and_then(|piece| piece.get("text"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string),
                    ..ChatDelta::default()
                },
                Some("thinking_delta") => ChatDelta {
                    thinking: piece
                        .and_then(|piece| piece.get("thinking"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string),
                    ..ChatDelta::default()
                },
                Some("input_json_delta") => {
                    // 工具参数碎片（partial_json 纯追加；空串不产事件，§3.4）
                    let fragment = piece
                        .and_then(|piece| piece.get("partial_json"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if fragment.is_empty() {
                        ChatDelta::default()
                    } else {
                        ChatDelta {
                            tool_args_delta: Some(ToolArgsDelta {
                                index: value
                                    .get("index")
                                    .and_then(serde_json::Value::as_u64)
                                    .unwrap_or(0) as usize,
                                fragment: fragment.to_string(),
                            }),
                            ..ChatDelta::default()
                        }
                    }
                }
                // signature_delta 等其余增量类型与本 crate 的渲染无关
                _ => ChatDelta::default(),
            }
        }
        "content_block_start" => {
            // tool_use 块开始 → 捕获为 ToolCallStart（§3.4 必改现行为：原落
            // `_` 臂归一为 Skip）；text 等其余块类型无渲染语义，照旧 Skip
            let block = value.get("content_block");
            if block
                .and_then(|block| block.get("type"))
                .and_then(serde_json::Value::as_str)
                == Some("tool_use")
            {
                ChatDelta {
                    tool_start: Some(ToolCallStart {
                        index: value
                            .get("index")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0) as usize,
                        id: block
                            .and_then(|block| block.get("id"))
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: block
                            .and_then(|block| block.get("name"))
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    }),
                    ..ChatDelta::default()
                }
            } else {
                ChatDelta::default()
            }
        }
        "content_block_stop" => ChatDelta {
            // 参数收口索引（仅 Anthropic 提供逐块收口；text 块的 stop 在聚合
            // 器里是无配对条目的 no-op）
            tool_end_index: value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .map(|index| index as usize),
            ..ChatDelta::default()
        },
        // ping / 其余未知事件：交给 normalize_delta 归一为 Skip
        _ => ChatDelta::default(),
    };
    Ok(normalize_delta(delta))
}

fn parse_anthropic_usage(value: &serde_json::Value) -> Option<StreamUsage> {
    // message_delta 的 usage 只带 output_tokens（input 在 message_start）：
    // 缺失字段按 0 计，归并时逐字段 max 补全（merge_usage 注记）
    Some(StreamUsage {
        input_tokens: value
            .get("input_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        output_tokens: value
            .get("output_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
    })
}

/// 双协议 usage 归并：Anthropic 把用量拆在 message_start（input）与
/// message_delta（output）两处；回合内计数器单调，逐字段取 max 即得全量，
/// 两协议行为一致（OpenAI 单 usage 块场景 max 归并无副作用）。
fn merge_usage(previous: Option<StreamUsage>, next: StreamUsage) -> StreamUsage {
    match previous {
        Some(previous) => StreamUsage {
            input_tokens: previous.input_tokens.max(next.input_tokens),
            output_tokens: previous.output_tokens.max(next.output_tokens),
        },
        None => next,
    }
}

/// 服务端错误体里的机器标识（type/code，取到哪个算哪个）。
/// 刻意不透传自由文本 message：OpenAI 401 的 message 会回显 Key 前缀
/// （sk-…），「错误信息不含 Key 片段」的硬要求不允许透传。
fn server_error_label(error: &serde_json::Value) -> Option<String> {
    let label = error
        .get("type")
        .or_else(|| error.get("code"))
        .and_then(serde_json::Value::as_str)?
        .trim();
    (!label.is_empty()).then(|| label.to_string())
}

// ---------------------------------------------------------------- 错误分类

/// HTTP 状态错误分类（来源一：`Ok(Response).status()`——`http_status_as_error(false)`
/// 之后非 2xx 不再折 Err，响应头与体可读，retry-after 与 error body 才有据，
/// §4.5）。文案为固定中文标签，绝不回显 Key 片段。
pub fn classify_http_status(status: u16, retry_after: Option<&str>, body: &str) -> AiError {
    let suffix = match body_error_label(body) {
        Some(label) => format!("（服务端标识：{label}）"),
        None => String::new(),
    };
    let (message, retry_after_secs) = match status {
        401 | 403 => (format!("鉴权失败：请检查 API Key{suffix}"), None),
        404 => (format!("端点或模型不存在（HTTP 404）{suffix}"), None),
        429 => {
            let secs = retry_after.and_then(parse_retry_after_secs);
            let message = match secs {
                Some(secs) => format!("限流：请 {secs} 秒后重试{suffix}"),
                None => format!("限流：请稍后重试{suffix}"),
            };
            (message, secs)
        }
        500..=599 => (format!("服务暂不可用（HTTP {status}）{suffix}"), None),
        _ => (format!("请求被拒绝（HTTP {status}）{suffix}"), None),
    };
    AiError {
        message,
        retry_after_secs,
    }
}

/// 从错误响应体提取服务端错误标识（JSON `error.type` / `error.code`）；
/// 非 JSON 或缺标识返回 None（后缀留空）。
fn body_error_label(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    server_error_label(value.get("error")?)
}

/// retry-after 只解析数字秒形态；HTTP 日期形态不解析（返回 None，文案退到
/// 「请稍后重试」）。
fn parse_retry_after_secs(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

/// 网络层失败分类（来源二：`Err(Error)`——连接/超时/DNS 等，§4.5）。
/// 统一前缀「请求未发出：」，与 HTTP 状态错误在 UI 上一眼可分。
pub fn classify_network_error(error: &ureq::Error) -> AiError {
    // ureq::Error 为 #[non_exhaustive]：通配臂兜底
    let reason = match error {
        ureq::Error::Timeout(kind) => format!("连接或等待响应超时（{kind:?}）"),
        ureq::Error::HostNotFound => "域名解析失败".to_string(),
        ureq::Error::InvalidProxyUrl => "代理地址无效".to_string(),
        // http_status_as_error(false) 之后理论上不可达；防御保留
        ureq::Error::StatusCode(status) => format!("HTTP 状态 {status}"),
        other => format!("{other}"),
    };
    AiError::new(format!("请求未发出：{reason}"))
}

// ---------------------------------------------------------------- 线程 runner

/// 在专属线程发起一次流式聊天请求（每回合一线程，形态同 laterterm-ssh
/// 网络线程：阻塞 IO 与 UI 解耦，事件经 flume 送达）。函数本身不返回错误、
/// 不 panic——所有失败（含线程起不来的极端场景）都以
/// [`AiStreamEvent::Failed`] 送达 `tx`。
///
/// 一期签名保留：内部以 `tools=&[]` 转发 [`spawn_chat_turn`]——不带工具的
/// 会话请求体逐字节与一期一致（§3.2 硬要求 2）。一期调用方零改动。
pub fn spawn_chat_stream(
    config: AiConfig,
    key: String,
    messages: Vec<ChatMessage>,
    stop: Arc<AtomicBool>,
    tx: flume::Sender<AiStreamEvent>,
) {
    spawn_chat_turn(config, key, messages, &[], stop, tx);
}

/// 发起一回合聊天请求，可携带工具定义（代理模式回路用，§3.2：tools 由
/// app 层在回合发起时快照传入）。线程模型与失败语义同
/// [`spawn_chat_stream`]；`tools` 为空时请求形状与一期逐字节一致。
pub fn spawn_chat_turn(
    config: AiConfig,
    key: String,
    messages: Vec<ChatMessage>,
    tools: &[ToolDefinition],
    stop: Arc<AtomicBool>,
    tx: flume::Sender<AiStreamEvent>,
) {
    let tools = tools.to_vec();
    let spawned = {
        let thread_tx = tx.clone();
        std::thread::Builder::new()
            .name("laterterm-ai".into())
            .spawn(move || run_chat_stream(config, key, messages, tools, stop, thread_tx))
    };
    if let Err(error) = spawned {
        // 线程都起不来（资源枯竭级极端场景）：事件通道必须收到失败，绝不静默
        let _ = tx.send(AiStreamEvent::Failed {
            message: format!("请求未发出：无法启动请求线程：{error}"),
        });
    }
}

/// 读线程的工具调用聚合条目（§3.4：聚合态放读线程，parse_line 保持无状态
/// 纯函数；BTreeMap 按流中 index 序收口）。
struct PendingToolCall {
    id: String,
    name: String,
    args: String,
    /// Anthropic content_block_stop 已收口：参数不再增长（防御迟到碎片）。
    closed: bool,
}

/// 聚合条目收口为成品 [`ToolCallRequest`]（§3.4 收口校验）：空参数归一为
/// "{}"——无参调用的合法形态（Anthropic 无参 tool_use 的 input 即 `{}`，
/// 碎片为空聚合后得空串；OpenAI 对无参函数的 arguments 惯例同为 "{}"），
/// 空串本身不是合法 JSON、不作归一会被误判成残参；其余参数整体
/// `serde_json::from_str` 校验，任一失败 → Err——诚实失败，绝不把残参当
/// 完整调用执行。
fn finish_pending_tool_call(entry: PendingToolCall) -> Result<ToolCallRequest, String> {
    let arguments_json = if entry.args.trim().is_empty() {
        "{}".to_string()
    } else {
        entry.args
    };
    serde_json::from_str::<serde_json::Value>(&arguments_json).map_err(|error| {
        format!(
            "工具调用参数不是合法 JSON（{}#{}, arguments 原文 {:?}）：{error}",
            entry.name, entry.id, arguments_json
        )
    })?;
    Ok(ToolCallRequest {
        id: entry.id,
        name: entry.name,
        arguments_json,
    })
}

/// 读线程主体。失败路径全部走 `fail` 折成 Failed 事件后退出。
fn run_chat_stream(
    config: AiConfig,
    key: String,
    messages: Vec<ChatMessage>,
    tools: Vec<ToolDefinition>,
    stop: Arc<AtomicBool>,
    tx: flume::Sender<AiStreamEvent>,
) {
    let fail = |message: String| {
        let _ = tx.send(AiStreamEvent::Failed { message });
    };
    // UI 已置停止（极端竞态）：不再发起请求
    if stop.load(Ordering::Relaxed) {
        return;
    }
    // 前置门：协议客户端不支持 Unknown（设置页可删不可启用），模型/消息为空
    // 是 app 层 bug，均如实拒绝
    if config.provider == AiProvider::Unknown {
        fail("请求未发出：未知提供商（请先在设置中修正 provider）".into());
        return;
    }
    if config.model.trim().is_empty() {
        fail("请求未发出：默认模型为空（请先在设置中填写模型）".into());
        return;
    }
    if messages.is_empty() {
        fail("请求未发出：消息列表为空".into());
        return;
    }
    // 代理前置解析：解析失败/不支持 → Failed 拒绝请求，绝不静默直连（§7.4）
    let proxy = match build_proxy(&config.proxy) {
        Ok(proxy) => proxy,
        Err(error) => {
            fail(error.message);
            return;
        }
    };
    let (url, body) = match (
        request_url(&config),
        request_body_with_tools(&config, &messages, &tools),
    ) {
        (Ok(url), Ok(body)) => (url, body),
        (Err(reason), _) | (_, Err(reason)) => {
            fail(reason);
            return;
        }
    };
    let agent = build_agent(proxy);
    let mut request = agent.post(&url);
    for (name, value) in request_headers(&config, &key) {
        request = request.header(name, value);
    }
    let response = match request.send(body) {
        Ok(response) => response,
        Err(error) => {
            fail(classify_network_error(&error).message);
            return;
        }
    };
    // HTTP 状态错误：头与体均可读（http_status_as_error(false) 的意义所在），
    // retry-after 与 error body 分类有据（§4.5）
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let (_, body) = response.into_parts();
        let error = classify_http_status(status, retry_after.as_deref(), &read_error_body(body));
        fail(error.message);
        return;
    }
    // 流式读取（§4.3）：头部已到达，timeout_recv_response 至此停用
    let (_, body) = response.into_parts();
    let mut lines = std::io::BufReader::new(body.into_reader()).lines();
    let mut stop_reason: Option<String> = None;
    let mut usage: Option<StreamUsage> = None;
    // 工具调用聚合器（§3.4）：tool_start 插条目（同 index 重复 start 防御
    // 覆盖）、碎片纯追加、收口后不再增长；OpenAI 无逐块收口，finish_reason=
    // "tool_calls" 的整体校验等价在流终止处统一进行
    let mut pending_tools: BTreeMap<usize, PendingToolCall> = BTreeMap::new();
    loop {
        // 取消：读线程逐行检查（§4.4）；已停止则静默退出，UI 已封板
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // 接收端已关（回合被 UI 丢弃）：无谓再读
        if tx.is_disconnected() {
            return;
        }
        let line = match lines.next() {
            Some(Ok(line)) => line,
            // 读失败：流中断，已收部分由 UI 照常显示 + 尾注（§4.5）
            Some(Err(error)) => {
                fail(format!("流中断：读取失败：{error}"));
                return;
            }
            // 服务端关流且无哨兵：按正常收尾处理（读完即完，无从区分截断——
            // 有读错误走上面的 Failed 分支，此处 EOF 本身不构成失败证据）
            None => break,
        };
        match parse_line(config.provider, &line) {
            Ok(SseOutcome::Skip) => {}
            Ok(SseOutcome::Done) => break,
            Ok(SseOutcome::Delta(delta)) => {
                // 工具聚合（先记开始，再追加碎片；绝不流式 parse）
                if let Some(start) = delta.tool_start {
                    pending_tools.insert(
                        start.index,
                        PendingToolCall {
                            id: start.id,
                            name: start.name,
                            args: String::new(),
                            closed: false,
                        },
                    );
                }
                if let Some(piece) = delta.tool_args_delta
                    && let Some(entry) = pending_tools.get_mut(&piece.index)
                    && !entry.closed
                {
                    entry.args.push_str(&piece.fragment);
                }
                if let Some(index) = delta.tool_end_index
                    && let Some(entry) = pending_tools.get_mut(&index)
                {
                    entry.closed = true;
                }
                // 发送失败 = 接收端已关（回合被 UI 丢弃）：退出，无谓再读
                if let Some(text) = delta.text
                    && tx.send(AiStreamEvent::Delta { text }).is_err()
                {
                    return;
                }
                if let Some(text) = delta.thinking
                    && tx.send(AiStreamEvent::Thinking { text }).is_err()
                {
                    return;
                }
                if let Some(reason) = delta.stop_reason {
                    stop_reason = Some(reason);
                }
                if let Some(part) = delta.usage {
                    usage = Some(merge_usage(usage, part));
                }
            }
            // 单行解析失败（含流中错误事件）：流中断
            Err(reason) => {
                fail(format!("流中断：{reason}"));
                return;
            }
        }
    }
    // 停止/接收端已关时上面已 return；此处再查一次防收尾竞态
    if stop.load(Ordering::Relaxed) || tx.is_disconnected() {
        return;
    }
    // 工具调用整体收口（§3.4）：BTreeMap 按 index 序出成品；任一参数不是
    // 合法 JSON → 整回合 Failed，绝不带着残参进回路
    let mut tool_calls = Vec::with_capacity(pending_tools.len());
    for (_, entry) in pending_tools {
        match finish_pending_tool_call(entry) {
            Ok(call) => tool_calls.push(call),
            Err(reason) => {
                fail(reason);
                return;
            }
        }
    }
    let _ = tx.send(AiStreamEvent::Done {
        stop_reason,
        usage,
        tool_calls,
    });
}

/// 解析代理设置（§4.4/§7.4）：空 = `Ok(None)` → 运行期显式 `.proxy(None)`
/// ——`Config::default` 的 proxy 是 `Proxy::try_from_env()`（ureq config.rs
/// Default 块），不显式置 None 会读到环境变量代理，违背「空 = 直连」承诺；
/// http/https = `Ok(Some)`；其余 = Err（Failed 拒绝请求，绝不静默直连）。
///
/// SOCKS 必须在此前置拦截：ureq 未启 socks-proxy feature 时对**手动配置**
/// 的 socks 代理不是报错而是连接期 panic（unversioned/transport/mod.rs
/// WarnOnNoSocksConnector::connect 的 panic!），panic 会杀死读线程且 UI 只
/// 看到通道关闭、收不到 Failed 事件——不能放它到 ureq 手里。
fn build_proxy(proxy: &str) -> Result<Option<ureq::Proxy>, AiError> {
    let proxy = proxy.trim();
    if proxy.is_empty() {
        return Ok(None);
    }
    if !proxy.starts_with("http://") && !proxy.starts_with("https://") {
        return Err(AiError::new(
            "请求未发出：代理地址需以 http:// 或 https:// 开头（SOCKS 暂不支持）",
        ));
    }
    // Proxy::new 是 fallible 的（ureq proxy.rs:159）：保存期已试解析过一次，
    // 运行期仍可能失败（如手改配置绕过保存期校验），如实拒绝
    ureq::Proxy::new(proxy)
        .map(Some)
        .map_err(|error| AiError::new(format!("请求未发出：代理地址解析失败：{error}")))
}

/// Agent 构建（§4.4 旋钮清单）：
/// - `timeout_connect(10s)`：连接建立（含 DNS/TLS 握手）总预算；
/// - `timeout_recv_response(60s)`：等响应头总预算，**头部到达即停用**
///   （ureq config.rs:896-910 文档语义），正文流读取不在其覆盖内——恰是
///   流式所需；
/// - **不设 `timeout_global`**：流式正文读取不能全局封顶（默认即 None）；
/// - **`.http_status_as_error(false)`**：默认 true 时非 2xx 一律折成
///   `Err(Error::StatusCode(u16))`（ureq config.rs:1068 Default 块 /
///   error.rs:14），只带状态码，响应头与体全被吞——retry-after 头和
///   error body 拿不到，§4.5 的分类无从做起。先例 update_check.rs:118；
/// - `proxy`：空 = None（不读环境变量代理，预测性优先），非空 = 已解析好
///   的 [`ureq::Proxy`]。
fn build_agent(proxy: Option<ureq::Proxy>) -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(TIMEOUT_CONNECT_SECS)))
            .timeout_recv_response(Some(Duration::from_secs(TIMEOUT_RECV_RESPONSE_SECS)))
            .http_status_as_error(false)
            .proxy(proxy)
            .build(),
    )
}

/// 读错误响应体：截断到 [`MAX_ERROR_BODY_BYTES`]，字节→UTF-8 宽容转换。
/// 此处无逐读超时覆盖（BodyReader 无该旋钮，设计 §4.4 已知边界同源）：
/// 错误体通常几字节即完；服务端若收头不回体，线程滞留至连接关闭，可接受。
fn read_error_body(body: ureq::Body) -> String {
    read_body_capped(body, MAX_ERROR_BODY_BYTES)
}

/// 读响应体（错误体/模型列表共用）：截断到 `cap` 字节，字节→UTF-8 宽容转换。
/// 逐读超时边界同 [`read_error_body`] 注记。
fn read_body_capped(body: ureq::Body, cap: u64) -> String {
    let mut bytes = Vec::new();
    let _ = body.into_reader().take(cap).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---------------------------------------------------------------- 模型列表拉取

/// 模型候选上限：防中转站回巨表打爆下拉浮层（超出部分截断丢弃）。
pub const MAX_MODEL_CANDIDATES: usize = 200;

/// 模型列表响应体读取上限（字节）：大中转站的全量列表带元数据可达数百 KB
/// （OpenRouter 形量级），64KiB 的错误体上限不够用；4MiB 已远超现实规模，
/// 再大的响应只会让解析截断在半截 JSON 上诚实报错。
pub const MAX_MODELS_BODY_BYTES: u64 = 4 * 1024 * 1024;

/// 单个候选模型（id 喂回「默认模型」字段；display 仅展示）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiModelInfo {
    pub id: String,
    pub display: Option<String>,
}

/// 解析 {base}/models 响应体（纯函数，宽容口径）：
/// - 顶层是数组直接用（裸数组兜底）；
/// - 否则取 `data` 数组（官方 OpenAI `{"object":"list","data":[…]}` 形、
///   Anthropic `{"data":[…]}` 形与中转「只回 data」形同档）；
/// - 条目只取 `id`（str、trim 后非空；缺失/非字符串/空白 = 坏条目跳过），
///   `display_name` 可缺（Anthropic 承载位）。
///
/// 去重保序、上限 [`MAX_MODEL_CANDIDATES`] 截断。空列表返回 `Ok(vec![])`
/// （「服务端未返回任何模型」由 app 层以 notice toast 呈现，不是解析失败）。
pub fn parse_models_response(provider: AiProvider, body: &str) -> Result<Vec<AiModelInfo>, String> {
    if provider == AiProvider::Unknown {
        return Err("未知提供商无法解析响应".into());
    }
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|error| format!("响应体不是有效 JSON：{error}"))?;
    let entries = match value {
        serde_json::Value::Array(entries) => entries,
        object @ serde_json::Value::Object(_) => object
            .get("data")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .ok_or_else(|| "响应缺少 data 数组（无法识别的模型列表形状）".to_string())?,
        _ => return Err("响应体既不是数组也不含 data 字段".into()),
    };
    let mut candidates: Vec<AiModelInfo> = Vec::new();
    for entry in entries {
        let id = entry
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        // 去重保序：同 id 以首条为准
        if candidates.iter().any(|candidate| candidate.id == id) {
            continue;
        }
        let display = entry
            .get("display_name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|display| !display.is_empty())
            .map(str::to_string);
        candidates.push(AiModelInfo {
            id: id.to_string(),
            display,
        });
        if candidates.len() >= MAX_MODEL_CANDIDATES {
            break;
        }
    }
    Ok(candidates)
}

/// GET {base}/models 的 URL（base 归一口径照 [`request_url`]）。
/// OpenAI 兼容端官方 GET /models 无任何参数（全量返回、无分页字段），不拼
/// `limit`——严格中转端点会拒未知参数；Anthropic 默认 limit=20，显式拉到
/// 协议上限防漏项（候选再由 [`parse_models_response`] 截 200）。
pub fn models_url(config: &AiConfig) -> Result<String, String> {
    let base = if config.endpoint.trim().is_empty() {
        config.provider.default_endpoint()
    } else {
        config.endpoint.trim()
    };
    let base = base.trim_end_matches('/');
    match config.provider {
        AiProvider::OpenAiCompatible if !base.is_empty() => Ok(format!("{base}/models")),
        AiProvider::Anthropic if !base.is_empty() => Ok(format!("{base}/v1/models?limit=1000")),
        AiProvider::Unknown => Err("未知提供商无法构造请求（请先在设置中修正 provider）".into()),
        _ => Err("端点为空且该提供商没有默认端点".into()),
    }
}

/// 阻塞拉取（在专属线程里跑）。复用 [`build_agent`]（connect 10s /
/// recv_response 60s / http_status_as_error(false) / proxy——模型列表是短
/// 响应，不另设旋钮）与 [`request_headers`]（content-type 对 GET 无 body
/// 属冗余但合法，为「单一头清单」口径保留）；代理语义与聊天同一条
/// [`build_proxy`] 路径（绝不静默直连）。非 2xx 走
/// [`classify_http_status`]，网络层走 [`classify_network_error`]，错误体
/// [`read_error_body`] 64KiB 截断；成功体上限 [`MAX_MODELS_BODY_BYTES`]。
/// GET 无 body：`request.call()`（POST `.send(bytes)` 同款流程）。
pub fn fetch_models_sync(config: &AiConfig, key: &str) -> Result<Vec<AiModelInfo>, AiError> {
    if config.provider == AiProvider::Unknown {
        return Err(AiError::new(
            "请求未发出：未知提供商（请先在设置中修正 provider）",
        ));
    }
    let proxy = build_proxy(&config.proxy)?;
    let url = models_url(config).map_err(AiError::new)?;
    let agent = build_agent(proxy);
    let mut request = agent.get(&url);
    for (name, value) in request_headers(config, key) {
        request = request.header(name, value);
    }
    let response = request
        .call()
        .map_err(|error| classify_network_error(&error))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let (_, body) = response.into_parts();
        return Err(classify_http_status(
            status,
            retry_after.as_deref(),
            &read_error_body(body),
        ));
    }
    let (_, body) = response.into_parts();
    let text = read_body_capped(body, MAX_MODELS_BODY_BYTES);
    parse_models_response(config.provider, &text)
        .map_err(|reason| AiError::new(format!("模型列表响应无法解析：{reason}")))
}

/// 专属线程 runner（形态同 [`spawn_chat_stream`]）：所有失败（含线程起
/// 不来）折 `Err(AiError)` 一次送达 `tx`，不 panic 不静默。
pub fn spawn_models_fetch(
    config: AiConfig,
    key: String,
    tx: flume::Sender<Result<Vec<AiModelInfo>, AiError>>,
) {
    let spawned = {
        let thread_tx = tx.clone();
        std::thread::Builder::new()
            .name("laterterm-ai-models".into())
            .spawn(move || {
                let _ = thread_tx.send(fetch_models_sync(&config, &key));
            })
    };
    if let Err(error) = spawned {
        // 线程都起不来（资源枯竭级极端场景）：通道必须收到失败，绝不静默
        let _ = tx.send(Err(AiError::new(format!(
            "请求未发出：无法启动请求线程：{error}"
        ))));
    }
}

// ---------------------------------------------------------------- 测试

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::Write;
    use std::net::TcpStream;
    use std::sync::Mutex;

    /// 最小可用配置（endpoint 空 = 走 provider 默认端点）。
    fn config(provider: AiProvider) -> AiConfig {
        AiConfig {
            name: "测试".into(),
            provider,
            model: "gpt-4o-mini".into(),
            ..Default::default()
        }
    }

    /// 收集一段事件流（超时即断言失败）。
    fn collect_events(rx: flume::Receiver<AiStreamEvent>, count_hint: usize) -> Vec<AiStreamEvent> {
        let mut events = Vec::new();
        for _ in 0..count_hint {
            match rx.recv_timeout(Duration::from_secs(10)) {
                Ok(event) => events.push(event),
                Err(flume::RecvTimeoutError::Timeout) => {
                    panic!("事件流超时，已收 {events:?}");
                }
                Err(flume::RecvTimeoutError::Disconnected) => break,
            }
        }
        events
    }

    // ------------------------------------------------------------ 请求构造

    #[test]
    fn request_url_resolves_default_and_custom_endpoints() {
        // endpoint 空 = provider 默认
        assert_eq!(
            request_url(&config(AiProvider::OpenAiCompatible)).unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            request_url(&config(AiProvider::Anthropic)).unwrap(),
            "https://api.anthropic.com/v1/messages"
        );
        // 自定义端点：末尾 / 归一剥掉后拼路径
        let mut relay = config(AiProvider::OpenAiCompatible);
        relay.endpoint = "https://relay.example.com/v1/".into();
        assert_eq!(
            request_url(&relay).unwrap(),
            "https://relay.example.com/v1/chat/completions"
        );
        let mut relay = config(AiProvider::Anthropic);
        relay.endpoint = " https://relay.example.com ".into();
        assert_eq!(
            request_url(&relay).unwrap(),
            "https://relay.example.com/v1/messages"
        );
        // Unknown 提供商拒绝构造
        assert!(request_url(&config(AiProvider::Unknown)).is_err());
    }

    #[test]
    fn openai_request_body_keeps_system_in_messages() {
        let openai = config(AiProvider::OpenAiCompatible);
        let messages = vec![
            ChatMessage::system("你是终端助手"),
            ChatMessage::user("列出文件"),
            ChatMessage::assistant("ls"),
        ];
        let body = request_body(&openai, &messages).unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["model"], "gpt-4o-mini");
        // 第三方兼容端点普遍只认 max_tokens（§4.2）
        assert_eq!(value["max_tokens"], 4096);
        assert_eq!(value["stream"], true);
        assert_eq!(value["stream_options"]["include_usage"], true);
        assert_eq!(value["messages"].as_array().unwrap().len(), 3);
        // system 位置差异：OpenAI 在消息序列里（Anthropic 在顶层，另测）
        assert_eq!(value["messages"][0]["role"], "system");
        assert_eq!(value["messages"][0]["content"], "你是终端助手");
        assert_eq!(value["messages"][1]["role"], "user");
        assert_eq!(value["messages"][2]["role"], "assistant");
        assert_eq!(value.get("system"), None);
    }

    #[test]
    fn anthropic_request_body_lifts_system_to_top_level() {
        let anthropic = config(AiProvider::Anthropic);
        let messages = vec![
            ChatMessage::system("第一条系统约束"),
            ChatMessage::system("第二条系统约束"),
            ChatMessage::user("列出文件"),
            ChatMessage::assistant("ls"),
            ChatMessage::user("加上详情"),
        ];
        let body = request_body(&anthropic, &messages).unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        // system 提升为顶层字段，多条以空行拼接；messages 只剩 user/assistant
        assert_eq!(value["system"], "第一条系统约束\n\n第二条系统约束");
        let dialog = value["messages"].as_array().unwrap();
        assert_eq!(dialog.len(), 3);
        assert!(dialog.iter().all(|m| m["role"] != "system"));
        assert_eq!(dialog[0]["role"], "user");
        assert_eq!(dialog[2]["role"], "user");
        // max_tokens 协议必填；stream 必显式
        assert_eq!(value["max_tokens"], 4096);
        assert_eq!(value["stream"], true);
    }

    #[test]
    fn anthropic_request_body_omits_empty_system_and_rejects_empty_dialog() {
        let anthropic = config(AiProvider::Anthropic);
        // 无 system 消息 → 顶层不出现 system 字段（skip_serializing_if）
        let body = request_body(&anthropic, &[ChatMessage::user("hi")]).unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value.get("system"), None);
        // 只有 system 没有对话消息 → Anthropic 协议要求至少一条，拒绝
        assert!(request_body(&anthropic, &[ChatMessage::system("仅系统")]).is_err());
        // 空消息列表两个协议都拒绝
        assert!(request_body(&anthropic, &[]).is_err());
        assert!(request_body(&config(AiProvider::OpenAiCompatible), &[]).is_err());
    }

    #[test]
    fn request_headers_differ_per_protocol_and_keep_custom_ones() {
        let mut openai = config(AiProvider::OpenAiCompatible);
        openai.custom_headers = vec![("X-Team-Route".into(), "cn-north".into())];
        let headers = request_headers(&openai, "sk-test");
        assert_eq!(
            headers,
            vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("authorization".to_string(), "Bearer sk-test".to_string()),
                ("X-Team-Route".to_string(), "cn-north".to_string()),
            ]
        );

        let headers = request_headers(&config(AiProvider::Anthropic), "sk-ant-test");
        assert_eq!(
            headers,
            vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("x-api-key".to_string(), "sk-ant-test".to_string()),
                (
                    "anthropic-version".to_string(),
                    ANTHROPIC_VERSION.to_string()
                ),
            ]
        );

        // 保留头名最后一道防线：即便混进配置也绝不透传（.header() 追加会叠双头）
        let mut hijack = config(AiProvider::OpenAiCompatible);
        hijack.custom_headers = vec![
            ("Authorization".into(), "Bearer forged".into()),
            ("content-type".into(), "text/plain".into()),
            ("X-Ok".into(), "kept".into()),
        ];
        let headers = request_headers(&hijack, "sk-real");
        assert!(headers.contains(&("X-Ok".to_string(), "kept".to_string())));
        assert_eq!(
            headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .count(),
            1
        );
    }

    // ------------------------------------------------------------ 工具调用 IR（请求侧）

    #[test]
    fn openai_tool_free_request_has_no_tools_keys() {
        // 硬要求 2 的字节级证明：无工具会话的请求体不出现 tools/tool_choice
        // 任何键，消息线形只有 role/content 两个键（与一期逐字节一致）
        let openai = config(AiProvider::OpenAiCompatible);
        let messages = vec![ChatMessage::system("s"), ChatMessage::user("u")];
        let body = request_body(&openai, &messages).unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value.get("tools"), None);
        assert_eq!(value.get("tool_choice"), None);
        // 消息线形只有 role/content 两个键。键序不作断言：serde_json::Value
        // 的 Object 是按字母序的 BTreeMap，反查失真——wire 字节序保声明序
        // （role 在前），由既有请求线断言单测零改动通过活证
        for message in value["messages"].as_array().unwrap() {
            let object = message.as_object().unwrap();
            assert_eq!(object.len(), 2, "{message}");
            assert!(
                object.contains_key("role") && object.contains_key("content"),
                "{message}"
            );
        }
        // request_body 与 request_body_with_tools(…, &[]) 逐字节一致
        assert_eq!(
            body,
            request_body_with_tools(&openai, &messages, &[]).unwrap()
        );
        // Anthropic 分流门：无工具会话同样不出 tools/tool_choice
        let body = request_body(&config(AiProvider::Anthropic), &messages).unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value.get("tools"), None);
        assert_eq!(value.get("tool_choice"), None);
        assert_eq!(
            body,
            request_body_with_tools(&config(AiProvider::Anthropic), &messages, &[]).unwrap()
        );
    }

    #[test]
    fn openai_request_with_tools_and_tool_messages_shape() {
        let openai = config(AiProvider::OpenAiCompatible);
        let tools = vec![ToolDefinition {
            name: "run_command".into(),
            description: "在目标会话执行命令".into(),
            parameters_json:
                "{\"type\":\"object\",\"properties\":{\"command\":{\"type\":\"string\"}}}".into(),
        }];
        let mut announced = ChatMessage::assistant("我来看下端口");
        announced.tool_calls = vec![ToolCallRequest {
            id: "call_1".into(),
            name: "run_command".into(),
            arguments_json: "{\"command\":\"ls\"}".into(),
        }];
        let mut silent = ChatMessage::assistant("");
        silent.tool_calls = vec![ToolCallRequest {
            id: "call_2".into(),
            name: "read_terminal".into(),
            arguments_json: "{}".into(),
        }];
        let messages = vec![
            ChatMessage::user("列出文件"),
            announced,
            ChatMessage::tool("call_1", "total 0", false),
            silent,
            ChatMessage::tool("call_2", "目标会话处于备用屏", true),
        ];
        let body = request_body_with_tools(&openai, &messages, &tools).unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        // tools 形状：{type:"function", function:{name,description,parameters,strict:false}}
        assert_eq!(value["tools"][0]["type"], "function");
        assert_eq!(value["tools"][0]["function"]["name"], "run_command");
        assert_eq!(
            value["tools"][0]["function"]["description"],
            "在目标会话执行命令"
        );
        assert_eq!(
            value["tools"][0]["function"]["parameters"]["type"],
            "object"
        );
        assert_eq!(value["tools"][0]["function"]["strict"], false);
        // tool_choice 固定 "auto"
        assert_eq!(value["tool_choice"], "auto");
        let dialog = value["messages"].as_array().unwrap();
        // assistant 带正文时 content 出字符串；正文为空时出 null（官方线形）
        assert_eq!(dialog[1]["role"], "assistant");
        assert_eq!(dialog[1]["content"], "我来看下端口");
        assert_eq!(dialog[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(dialog[1]["tool_calls"][0]["type"], "function");
        assert_eq!(
            dialog[1]["tool_calls"][0]["function"]["name"],
            "run_command"
        );
        // arguments 保持 JSON 字符串原样（不在此层 parse）
        assert_eq!(
            dialog[1]["tool_calls"][0]["function"]["arguments"],
            "{\"command\":\"ls\"}"
        );
        assert!(dialog[1].get("tool_call_id").is_none());
        assert_eq!(
            dialog[3]["content"],
            Value::Null,
            "正文为空 + tool_calls → null"
        );
        // tool 消息独立线形 {role, tool_call_id, content}；is_error 恒省略
        // （OpenAI 协议的 tool 消息无此字段，§3.1 R7）
        assert_eq!(dialog[2]["role"], "tool");
        assert_eq!(dialog[2]["tool_call_id"], "call_1");
        assert_eq!(dialog[2]["content"], "total 0");
        assert!(
            dialog[2].get("is_error").is_none(),
            "is_error=true 也恒省略"
        );
        assert_eq!(dialog[4]["role"], "tool");
        assert_eq!(dialog[4]["tool_call_id"], "call_2");
        assert_eq!(dialog[4]["content"], "目标会话处于备用屏");
        assert!(dialog[4].get("is_error").is_none());
    }

    /// 多模态：user 消息带图 → OpenAI content 出块数组（text 在前 +
    /// image_url data URL）；Anthropic → 块数组（text + image base64）。
    /// 无图消息线形不变（既有回归门覆盖）。
    #[test]
    fn images_user_message_wires_multimodal_parts() {
        let image = ChatImage {
            media_type: "image/png".into(),
            data_base64: "aGVsbG8=".into(),
        };
        let messages = vec![ChatMessage::user_with_images("看下这张图", vec![image])];
        // —— OpenAI：content 为数组，text 在前、image_url data URL 在后 ——
        let config = AiConfig {
            name: "t".into(),
            enabled: true,
            provider: AiProvider::OpenAiCompatible,
            endpoint: "https://x/v1/chat/completions".into(),
            model: "m".into(),
            ..AiConfig::default()
        };
        let body = request_body(&config, &messages).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let content = &value["messages"][0]["content"];
        assert!(content.is_array(), "{content}");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "看下这张图");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
        // —— Anthropic：image 块（base64 source）——
        let config = AiConfig {
            provider: AiProvider::Anthropic,
            ..config
        };
        let body = request_body(&config, &messages).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let content = &value["messages"][0]["content"];
        assert!(content.is_array(), "{content}");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/png");
        assert_eq!(content[1]["source"]["data"], "aGVsbG8=");
    }

    /// 纯图片回合（空正文 + 图）：OpenAI content 只出 image_url 块（不出
    /// 空 text 块）；Anthropic 块数组路径只出 image 块。与既有回归门
    /// （带正文形态）互补——app 层守卫放行纯图片回合后，wire 不得因空
    /// 正文退化或报错。
    #[test]
    fn image_only_user_message_wires_image_blocks_without_text_part() {
        let image = ChatImage {
            media_type: "image/png".into(),
            data_base64: "aGVsbG8=".into(),
        };
        let messages = vec![ChatMessage::user_with_images("", vec![image])];
        // —— OpenAI：仅 image_url 块 ——
        let body = request_body(&config(AiProvider::OpenAiCompatible), &messages).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let content = &value["messages"][0]["content"];
        assert!(content.is_array(), "{content}");
        assert_eq!(
            content.as_array().unwrap().len(),
            1,
            "空正文不出 text 块: {content}"
        );
        assert_eq!(content[0]["type"], "image_url");
        assert_eq!(
            content[0]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
        // —— Anthropic：仅 image 块 ——
        let body = request_body(&config(AiProvider::Anthropic), &messages).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let content = &value["messages"][0]["content"];
        assert!(content.is_array(), "{content}");
        assert_eq!(
            content.as_array().unwrap().len(),
            1,
            "空正文不出 text 块: {content}"
        );
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["source"]["type"], "base64");
        assert_eq!(content[0]["source"]["media_type"], "image/png");
        assert_eq!(content[0]["source"]["data"], "aGVsbG8=");
    }

    #[test]
    fn request_with_tools_rejects_invalid_parameters_json() {
        // 构造期 parse 校验（§3.1）：schema 文本不是合法 JSON → 整条请求 Err，
        // 拒绝发请求
        let tools = vec![ToolDefinition {
            name: "bad".into(),
            description: "d".into(),
            parameters_json: "{oops".into(),
        }];
        let messages = [ChatMessage::user("hi")];
        let error =
            request_body_with_tools(&config(AiProvider::OpenAiCompatible), &messages, &tools)
                .unwrap_err();
        assert!(error.contains("不是合法 JSON"), "{error}");
        assert!(
            request_body_with_tools(&config(AiProvider::Anthropic), &messages, &tools).is_err()
        );
    }

    #[test]
    fn anthropic_wire_messages_plain_path_matches_legacy_shape() {
        // 分流门：无工具会话逐条出字符串线形，与一期 ProtocolMessage 序列化
        // 逐字节一致（一期路径字节不变，§3.3）
        let messages = vec![ChatMessage::user("列出文件"), ChatMessage::assistant("ls")];
        let wired = anthropic_wire_messages(&messages).unwrap();
        assert_eq!(
            serde_json::to_string(&wired).unwrap(),
            r#"[{"role":"user","content":"列出文件"},{"role":"assistant","content":"ls"}]"#
        );
    }

    #[test]
    fn anthropic_wire_messages_blocked_path_folds_tool_results() {
        let mut assistant = ChatMessage::assistant("我来看下端口");
        assistant.tool_calls = vec![ToolCallRequest {
            id: "toolu_1".into(),
            name: "run_command".into(),
            arguments_json: "{\"command\":\"ss -ltnp\"}".into(),
        }];
        let messages = vec![
            ChatMessage::user("看下端口"),
            assistant,
            ChatMessage::tool("toolu_1", "22 端口在听", false),
            ChatMessage::tool("toolu_2", "权限不足", true),
        ];
        let wired = anthropic_wire_messages(&messages).unwrap();
        // 同回合两条 tool 结果必须合并进同一条 user 消息的多块（Anthropic
        // 要求 tool_result 紧随 tool_use 且 roles 交替）
        assert_eq!(wired.len(), 3, "{wired:?}");
        let value = serde_json::to_value(&wired).unwrap();
        assert_eq!(
            value,
            serde_json::json!([
                // 块数组路径的普通消息 = 单 text 块数组（与字符串线形语义等价）
                {"role":"user","content":[{"type":"text","text":"看下端口"}]},
                {"role":"assistant","content":[
                    {"type":"text","text":"我来看下端口"},
                    {"type":"tool_use","id":"toolu_1","name":"run_command",
                     "input":{"command":"ss -ltnp"}},
                ]},
                {"role":"user","content":[
                    // is_error=false 省略（官方可选布尔，缺省即 false）
                    {"type":"tool_result","tool_use_id":"toolu_1","content":"22 端口在听"},
                    // is_error=true 上 wire（失败语义的 Anthropic 承载位）
                    {"type":"tool_result","tool_use_id":"toolu_2","content":"权限不足",
                     "is_error":true},
                ]},
            ])
        );
    }

    #[test]
    fn anthropic_wire_messages_empty_assistant_content_emits_tool_use_only() {
        // 正文为空的 assistant → 无空 text 块，只有 tool_use 块
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = vec![ToolCallRequest {
            id: "t1".into(),
            name: "list_panes".into(),
            arguments_json: "{}".into(),
        }];
        let messages = [ChatMessage::user("hi"), assistant];
        let wired = anthropic_wire_messages(&messages).unwrap();
        let value = serde_json::to_value(&wired).unwrap();
        assert_eq!(
            value[1],
            serde_json::json!({"role":"assistant","content":[
                {"type":"tool_use","id":"t1","name":"list_panes","input":{}}
            ]})
        );
    }

    #[test]
    fn anthropic_wire_messages_rejects_invalid_arguments_json() {
        // arguments_json 解析失败 → 整条请求 Err（该消息入账前 app 层已校验，
        // 此为最后一道防线，§3.3）
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = vec![ToolCallRequest {
            id: "t1".into(),
            name: "run_command".into(),
            arguments_json: "{oops".into(),
        }];
        let error = anthropic_wire_messages(&[ChatMessage::user("hi"), assistant]).unwrap_err();
        assert!(error.contains("不是合法 JSON"), "{error}");
    }

    // ------------------------------------------------------------ SSE 解析

    #[test]
    fn parse_line_openai_fixture() {
        let openai = AiProvider::OpenAiCompatible;
        // 空行 / 注释 / 非 data 字段行 / role-only chunk → Skip
        for line in [
            "",
            ": keep-alive",
            "event: ping",
            "data: ",
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}",
        ] {
            assert_eq!(
                parse_line(openai, line).unwrap(),
                SseOutcome::Skip,
                "{line:?}"
            );
        }
        // 无空格形态兼容
        assert_eq!(
            parse_line(
                openai,
                "data:{\"choices\":[{\"delta\":{\"content\":\"你\"}}]}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                text: Some("你".into()),
                ..Default::default()
            })
        );
        // 思考段（DeepSeek/Kimi reasoning_content）
        assert_eq!(
            parse_line(
                openai,
                "data: {\"choices\":[{\"delta\":{\"content\":null,\"reasoning_content\":\"想一想\"}}]}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                thinking: Some("想一想".into()),
                ..Default::default()
            })
        );
        // finish_reason（其余 chunk 为 null）
        assert_eq!(
            parse_line(
                openai,
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                stop_reason: Some("stop".into()),
                ..Default::default()
            })
        );
        // usage 尾块（choices 空数组）
        assert_eq!(
            parse_line(
                openai,
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":34}}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                usage: Some(StreamUsage {
                    input_tokens: 12,
                    output_tokens: 34
                }),
                ..Default::default()
            })
        );
        // 哨兵
        assert_eq!(
            parse_line(openai, "data: [DONE]").unwrap(),
            SseOutcome::Done
        );
        // 坏 JSON → Err
        assert!(
            parse_line(openai, "data: {oops")
                .unwrap_err()
                .contains("JSON")
        );
        // 流中错误事件 → Err（绝不吞行），标识取 type
        assert!(
            parse_line(
                openai,
                "data: {\"error\":{\"message\":\"boom\",\"type\":\"server_error\"}}"
            )
            .unwrap_err()
            .contains("server_error")
        );
    }

    #[test]
    fn parse_line_anthropic_fixture() {
        let anthropic = AiProvider::Anthropic;
        // message_start：input 用量
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                usage: Some(StreamUsage { input_tokens: 25, output_tokens: 1 }),
                ..Default::default()
            })
        );
        // 无渲染语义事件 → Skip（ping、text 类 content_block_start；工具类
        // 块的捕获见 parse_line_anthropic_tool_block_fixture——§3.4 必改
        // 现行为：content_block_start(tool_use)/stop 原归一为 Skip）
        for line in [
            "data: {\"type\":\"ping\"}",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
        ] {
            assert_eq!(
                parse_line(anthropic, line).unwrap(),
                SseOutcome::Skip,
                "{line:?}"
            );
        }
        // content_block_stop → 参数收口索引（text 块的 stop 对聚合器是无配对
        // 条目的 no-op，事件本身照常送达）
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"content_block_stop\",\"index\":0}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                tool_end_index: Some(0),
                ..Default::default()
            })
        );
        // text_delta / thinking_delta
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"方案如下\"}}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                text: Some("方案如下".into()),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"先看端口\"}}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                thinking: Some("先看端口".into()),
                ..Default::default()
            })
        );
        // signature_delta 等无关增量 → Skip
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"x\"}}"
            )
            .unwrap(),
            SseOutcome::Skip
        );
        // message_delta：stop_reason + output 用量
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                stop_reason: Some("end_turn".into()),
                usage: Some(StreamUsage { input_tokens: 0, output_tokens: 42 }),
                ..Default::default()
            })
        );
        // 官方终止：message_stop
        assert_eq!(
            parse_line(anthropic, "data: {\"type\":\"message_stop\"}").unwrap(),
            SseOutcome::Done
        );
        // 网关转发追加的 [DONE] 哨兵统一兼容（§4.2 防御性行为）
        assert_eq!(
            parse_line(anthropic, "data: [DONE]").unwrap(),
            SseOutcome::Done
        );
        // Anthropic 流中错误事件（event:error 的 data 形态）→ Err
        assert!(
            parse_line(
                anthropic,
                "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}"
            )
            .unwrap_err()
            .contains("overloaded_error")
        );
    }

    #[test]
    fn parse_line_openai_tool_call_fixture() {
        let openai = AiProvider::OpenAiCompatible;
        // 首增量：id + type + function.name（arguments 空串不产碎片）
        assert_eq!(
            parse_line(
                openai,
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"run_command\",\"arguments\":\"\"}}]}}]}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                tool_start: Some(ToolCallStart {
                    index: 0,
                    id: "call_1".into(),
                    name: "run_command".into(),
                }),
                ..Default::default()
            })
        );
        // 后续同 index 增量：只有 arguments 碎片（纯追加）
        assert_eq!(
            parse_line(
                openai,
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"command\\\":\"}}]}}]}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                tool_args_delta: Some(ToolArgsDelta {
                    index: 0,
                    fragment: "{\"command\":".into(),
                }),
                ..Default::default()
            })
        );
        // finish_reason = "tool_calls" 只进 stop_reason（整体收口校验在读线程）
        assert_eq!(
            parse_line(
                openai,
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                stop_reason: Some("tool_calls".into()),
                ..Default::default()
            })
        );
    }

    #[test]
    fn parse_line_anthropic_tool_block_fixture() {
        let anthropic = AiProvider::Anthropic;
        // content_block_start(tool_use) 捕获为开始（原 Skip 现行为必改，§3.4）
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"run_command\",\"input\":{}}}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                tool_start: Some(ToolCallStart {
                    index: 0,
                    id: "toolu_1".into(),
                    name: "run_command".into(),
                }),
                ..Default::default()
            })
        );
        // input_json_delta 碎片（partial_json 纯追加；index 取事件顶层）
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\"}}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                tool_args_delta: Some(ToolArgsDelta {
                    index: 0,
                    fragment: "{\"command\":".into(),
                }),
                ..Default::default()
            })
        );
        // 空 partial_json（块起始常见）不产事件
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\"}}"
            )
            .unwrap(),
            SseOutcome::Skip
        );
        // content_block_stop 捕获为收口索引
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"content_block_stop\",\"index\":0}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                tool_end_index: Some(0),
                ..Default::default()
            })
        );
        // message_delta stop_reason = "tool_use" 只记录——回路判据统一用
        // Done.tool_calls 非空，不解析协议字面量（§3.4）
        assert_eq!(
            parse_line(
                anthropic,
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":42}}"
            )
            .unwrap(),
            SseOutcome::Delta(ChatDelta {
                stop_reason: Some("tool_use".into()),
                usage: Some(StreamUsage {
                    input_tokens: 0,
                    output_tokens: 42
                }),
                ..Default::default()
            })
        );
    }

    #[test]
    fn merge_usage_takes_fieldwise_max() {
        // Anthropic 拆两处：message_start 给 input，message_delta 给 output
        let start = StreamUsage {
            input_tokens: 25,
            output_tokens: 1,
        };
        let end = StreamUsage {
            input_tokens: 0,
            output_tokens: 42,
        };
        assert_eq!(merge_usage(None, start), start);
        assert_eq!(
            merge_usage(Some(start), end),
            StreamUsage {
                input_tokens: 25,
                output_tokens: 42
            }
        );
        // OpenAI 单块场景：max 归并无副作用
        assert_eq!(merge_usage(Some(end), end), end);
    }

    // ------------------------------------------------------------ 错误分类

    #[test]
    fn classify_http_status_fixed_labels() {
        // 401/403：固定标签，不回显 Key 片段
        for status in [401, 403] {
            let error = classify_http_status(
                status,
                None,
                "{\"error\":{\"message\":\"Incorrect API key provided: sk-abc***\",\"type\":\"invalid_request_error\"}}",
            );
            assert_eq!(
                error.message,
                "鉴权失败：请检查 API Key（服务端标识：invalid_request_error）"
            );
            assert_eq!(error.retry_after_secs, None);
            assert!(!error.message.contains("sk-abc"), "不得回显 Key 片段");
        }
        // 404
        let error = classify_http_status(
            404,
            None,
            "{\"error\":{\"message\":\"model not found\",\"code\":\"model_not_found\"}}",
        );
        assert_eq!(
            error.message,
            "端点或模型不存在（HTTP 404）（服务端标识：model_not_found）"
        );
        // 429 + retry-after 数字秒
        let error = classify_http_status(429, Some("21"), "{}");
        assert_eq!(error.message, "限流：请 21 秒后重试");
        assert_eq!(error.retry_after_secs, Some(21));
        // 429 + HTTP 日期形态 retry-after：不解析，文案退到「稍后」
        let error = classify_http_status(429, Some("Wed, 21 Oct 2026 07:28:00 GMT"), "{}");
        assert_eq!(error.message, "限流：请稍后重试");
        assert_eq!(error.retry_after_secs, None);
        // 429 无头
        let error = classify_http_status(429, None, "");
        assert_eq!(error.message, "限流：请稍后重试");
        // 5xx
        let error = classify_http_status(502, None, "<html>Bad Gateway</html>");
        assert_eq!(error.message, "服务暂不可用（HTTP 502）");
        assert_eq!(error.retry_after_secs, None);
        // 其他 4xx（如 400 参数错）
        let error = classify_http_status(400, None, "");
        assert_eq!(error.message, "请求被拒绝（HTTP 400）");
    }

    #[test]
    fn classify_network_error_prefixes_request_not_sent() {
        // 真实 ureq::Error：坏代理 URL 解析必失败
        let error = ureq::Proxy::new("not a proxy url").unwrap_err();
        let classified = classify_network_error(&error);
        assert!(
            classified.message.starts_with("请求未发出："),
            "{}",
            classified.message
        );
        assert!(classified.message.contains("代理地址无效"));
        assert_eq!(classified.retry_after_secs, None);
    }

    // ------------------------------------------------------------ Agent 旋钮

    #[test]
    fn agent_knobs_match_design_checklist() {
        // §4.4 清单：connect 10s / recv_response 60s / 无 global /
        // status 不折错 / 空代理 = None（不读环境变量）
        let agent = build_agent(None);
        let knobs = agent.config();
        assert_eq!(
            knobs.timeouts().connect,
            Some(Duration::from_secs(TIMEOUT_CONNECT_SECS))
        );
        assert_eq!(
            knobs.timeouts().recv_response,
            Some(Duration::from_secs(TIMEOUT_RECV_RESPONSE_SECS))
        );
        assert_eq!(knobs.timeouts().global, None, "流式不能全局封顶");
        assert!(!knobs.http_status_as_error(), "非 2xx 必须走 Ok(Response)");
        assert_eq!(knobs.proxy(), None);
        // 非空代理生效
        let proxied = build_agent(Some(ureq::Proxy::new("http://127.0.0.1:9").unwrap()));
        assert!(proxied.config().proxy().is_some());
    }

    #[test]
    fn build_proxy_semantics() {
        // 空 = 显式直连（None）
        assert_eq!(build_proxy("").unwrap(), None);
        assert_eq!(build_proxy("  ").unwrap(), None);
        // http/https 可解析
        assert!(build_proxy("http://127.0.0.1:7890").unwrap().is_some());
        // SOCKS：v1 不做，前置拦截（ureq 对手动配置的 socks 代理会连接期 panic）
        let socks = build_proxy("socks5://127.0.0.1:1080").unwrap_err();
        assert!(socks.message.contains("SOCKS"), "{}", socks.message);
        // 非 http(s) 前缀同拒（含裸 host:port）
        assert!(build_proxy("127.0.0.1:7890").is_err());
        // http(s) 前缀但解析失败 → Err（绝不静默直连）
        let broken = build_proxy("http://[bad").unwrap_err();
        assert!(broken.message.contains("解析失败"), "{}", broken.message);
    }

    // ------------------------------------------------------------ 端到端（本地回环）

    /// 只应答一次的本地 HTTP 服务：读入完整请求（供断言请求线形态），回写
    /// 预置应答字节后关流。返回（端点基址、捕获到的请求原文）。
    fn serve_once(response: &'static [u8]) -> (String, Arc<Mutex<Option<String>>>) {
        serve_once_dynamic(response.to_vec())
    }

    /// 同 [`serve_once`]，应答字节运行时拼装（工具流 fixture 的 arguments
    /// 碎片含转义引号，不适合 const 字节串字面量）。
    fn serve_once_dynamic(response: Vec<u8>) -> (String, Arc<Mutex<Option<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Option<String>>> = Arc::default();
        let captured_slot = Arc::clone(&captured);
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_http_request(&mut stream);
            *captured_slot.lock().unwrap() = Some(request);
            let _ = stream.write_all(&response);
            let _ = stream.flush();
            // drop 关流：对端读到 EOF
        });
        (format!("http://{address}"), captured)
    }

    /// 读一条完整 HTTP 请求：头读到空行，体按 content-length 读满。
    fn read_http_request(stream: &mut TcpStream) -> String {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            let read = stream.read(&mut chunk).unwrap();
            if read == 0 {
                return String::from_utf8_lossy(&buffer).into_owned();
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break position + 4;
            }
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).to_lowercase();
        let content_length = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim() == "content-length" {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        });
        if let Some(length) = content_length {
            while buffer.len() < header_end + length {
                let read = stream.read(&mut chunk).unwrap();
                if read == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
        }
        String::from_utf8_lossy(&buffer).into_owned()
    }

    /// OpenAI 兼容 SSE 应答：role-only → 正文两段 → finish_reason → usage 尾块 → [DONE]。
    /// （字节串字面量限 ASCII，非 ASCII fixture 走 str.as_bytes 常量求值）
    const OPENAI_SSE_RESPONSE: &[u8] = concat!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"，世界\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":34}}\n\n",
        "data: [DONE]\n\n",
    )
    .as_bytes();

    /// Anthropic SSE 应答：message_start → text/thinking 增量 → message_delta →
    /// message_stop，尾部网关追加 [DONE]（运行期兼容一并覆盖）。
    const ANTHROPIC_SSE_RESPONSE: &[u8] = concat!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: ping\ndata: {\"type\":\"ping\"}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"方案如下\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"先看端口\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        "data: [DONE]\n\n",
    )
    .as_bytes();

    /// 429 + retry-after + JSON 错误体。
    const RATE_LIMIT_RESPONSE: &[u8] = concat!(
        "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\nretry-after: 21\r\nconnection: close\r\n\r\n",
        "{\"error\":{\"message\":\"Rate limit exceeded\",\"type\":\"rate_limit_error\"}}",
    )
    .as_bytes();

    /// /models 200：官方 OpenAI 形（object + data）。
    const MODELS_OK_RESPONSE: &[u8] = concat!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
        "{\"object\":\"list\",\"data\":[{\"id\":\"gpt-4o-mini\",\"object\":\"model\"},{\"id\":\"gpt-4o\"}]}",
    )
    .as_bytes();

    /// /models 401：错误体 message 含 Key 片段（断言不回显）。
    const MODELS_UNAUTHORIZED_RESPONSE: &[u8] = concat!(
        "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
        "{\"error\":{\"message\":\"Incorrect API key provided: sk-abc***\",\"type\":\"invalid_request_error\"}}",
    )
    .as_bytes();

    /// /models 200：中转「只回 data」形。
    const MODELS_RELAY_RESPONSE: &[u8] = concat!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
        "{\"data\":[{\"id\":\"m1\"}]}",
    )
    .as_bytes();

    fn endpoint_config(mut base: AiConfig, endpoint: String) -> AiConfig {
        base.endpoint = endpoint;
        base
    }

    #[test]
    fn end_to_end_openai_stream_over_local_socket() {
        let (endpoint, captured) = serve_once(OPENAI_SSE_RESPONSE);
        let (tx, rx) = flume::unbounded();
        let openai = endpoint_config(config(AiProvider::OpenAiCompatible), endpoint);
        spawn_chat_stream(
            openai,
            "sk-e2e".into(),
            vec![ChatMessage::system("系统"), ChatMessage::user("你好")],
            Arc::default(),
            tx,
        );
        // role-only chunk 被 Skip，正文两段 + Done
        let events = collect_events(rx, 3);
        assert_eq!(
            events,
            vec![
                AiStreamEvent::Delta {
                    text: "你好".into()
                },
                AiStreamEvent::Delta {
                    text: "，世界".into()
                },
                AiStreamEvent::Done {
                    stop_reason: Some("stop".into()),
                    usage: Some(StreamUsage {
                        input_tokens: 12,
                        output_tokens: 34
                    }),
                    tool_calls: Vec::new(),
                },
            ]
        );
        // 请求线形态断言（§4.2：手工 content-type、Bearer 鉴权、路径拼接）
        let request = captured.lock().unwrap().take().unwrap().to_lowercase();
        assert!(request.starts_with("post /chat/completions "), "{request}");
        assert!(
            request.contains("content-type: application/json"),
            "{request}"
        );
        assert!(
            request.contains("authorization: bearer sk-e2e"),
            "{request}"
        );
        assert!(request.contains("\"max_tokens\":4096"), "{request}");
        assert!(
            request.contains("\"stream_options\":{\"include_usage\":true}"),
            "{request}"
        );
    }

    #[test]
    fn end_to_end_anthropic_stream_with_gateway_done_sentinel() {
        let (endpoint, captured) = serve_once(ANTHROPIC_SSE_RESPONSE);
        let (tx, rx) = flume::unbounded();
        let anthropic = endpoint_config(config(AiProvider::Anthropic), endpoint);
        spawn_chat_stream(
            anthropic,
            "sk-ant-e2e".into(),
            vec![ChatMessage::system("系统"), ChatMessage::user("你好")],
            Arc::default(),
            tx,
        );
        let events = collect_events(rx, 3);
        assert_eq!(
            events,
            vec![
                AiStreamEvent::Delta {
                    text: "方案如下".into()
                },
                AiStreamEvent::Thinking {
                    text: "先看端口".into()
                },
                AiStreamEvent::Done {
                    // message_stop 先终止，usage 已从 message_start/output 归并全量
                    stop_reason: Some("end_turn".into()),
                    usage: Some(StreamUsage {
                        input_tokens: 25,
                        output_tokens: 42
                    }),
                    tool_calls: Vec::new(),
                },
            ]
        );
        let request = captured.lock().unwrap().take().unwrap().to_lowercase();
        assert!(request.starts_with("post /v1/messages "), "{request}");
        assert!(request.contains("x-api-key: sk-ant-e2e"), "{request}");
        assert!(
            request.contains(&format!("anthropic-version: {ANTHROPIC_VERSION}")),
            "{request}"
        );
        // system 已提升为顶层字段
        assert!(request.contains("\"system\":\"系统\""), "{request}");
    }

    // -------------------------------------------------- 工具流端到端（本地回环）

    /// OpenAI 工具流 SSE 应答（§3.4 单测形态：role→正文→tool_calls 首增量→
    /// arguments 两段→finish_reason→usage 尾块→[DONE]）。arguments 碎片含
    /// 转义引号，运行时拼装。
    fn openai_tool_sse_response() -> Vec<u8> {
        let mut body = String::from(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        );
        for line in [
            r#"data: {"id":"c1","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}"#,
            r#"data: {"id":"c1","choices":[{"index":0,"delta":{"content":"查看端口"}}]}"#,
            r#"data: {"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"run_command","arguments":""}}]}}]}"#,
            r#"data: {"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"command\":"}}]}}]}"#,
            r#"data: {"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ss -ltnp\"}"}}]}}]}"#,
            r#"data: {"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            r#"data: {"id":"c1","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34}}"#,
            "data: [DONE]",
        ] {
            body.push_str(line);
            body.push_str("\n\n");
        }
        body.into_bytes()
    }

    /// Anthropic 工具流 SSE 应答（§3.4 单测形态：message_start→
    /// content_block_start(tool_use)→input_json_delta×2→content_block_stop→
    /// message_delta(stop_reason=tool_use)→message_stop，尾部网关追加 [DONE]）。
    fn anthropic_tool_sse_response() -> Vec<u8> {
        let mut body = String::from(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        );
        for line in [
            r#"event: message_start"#,
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":25,"output_tokens":1}}}"#,
            r#"event: content_block_start"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"run_command","input":{}}}"#,
            r#"event: content_block_delta"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}"#,
            r#"event: content_block_delta"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"ss -ltnp\"}"}}"#,
            r#"event: content_block_stop"#,
            r#"data: {"type":"content_block_stop","index":0}"#,
            r#"event: message_delta"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}"#,
            r#"event: message_stop"#,
            r#"data: {"type":"message_stop"}"#,
            "data: [DONE]",
        ] {
            body.push_str(line);
            body.push_str("\n\n");
        }
        body.into_bytes()
    }

    fn run_command_tool() -> ToolDefinition {
        ToolDefinition {
            name: "run_command".into(),
            description: "在目标会话执行命令".into(),
            parameters_json:
                "{\"type\":\"object\",\"properties\":{\"command\":{\"type\":\"string\"}}}".into(),
        }
    }

    #[test]
    fn end_to_end_openai_tool_stream_aggregates_tool_calls() {
        let (endpoint, captured) = serve_once_dynamic(openai_tool_sse_response());
        let (tx, rx) = flume::unbounded();
        let openai = endpoint_config(config(AiProvider::OpenAiCompatible), endpoint);
        spawn_chat_turn(
            openai,
            "sk-e2e".into(),
            vec![ChatMessage::user("看端口")],
            &[run_command_tool()],
            Arc::default(),
            tx,
        );
        // 正文增量照旧转发；工具碎片只在读线程聚合，不产生中间事件
        let events = collect_events(rx, 2);
        assert_eq!(
            events,
            vec![
                AiStreamEvent::Delta {
                    text: "查看端口".into()
                },
                AiStreamEvent::Done {
                    stop_reason: Some("tool_calls".into()),
                    usage: Some(StreamUsage {
                        input_tokens: 12,
                        output_tokens: 34
                    }),
                    tool_calls: vec![ToolCallRequest {
                        id: "call_1".into(),
                        name: "run_command".into(),
                        arguments_json: "{\"command\":\"ss -ltnp\"}".into(),
                    }],
                },
            ]
        );
        // 请求线断言：tools/tool_choice 上 wire，schema 带 strict:false
        let request = captured.lock().unwrap().take().unwrap().to_lowercase();
        assert!(
            request.contains(
                "\"tools\":[{\"type\":\"function\",\"function\":{\"name\":\"run_command\",\"description\":\"在目标会话执行命令\""
            ),
            "{request}"
        );
        assert!(request.contains("\"strict\":false"), "{request}");
        assert!(request.contains("\"tool_choice\":\"auto\""), "{request}");
    }

    #[test]
    fn end_to_end_anthropic_tool_stream_aggregates_tool_calls() {
        let (endpoint, captured) = serve_once_dynamic(anthropic_tool_sse_response());
        let (tx, rx) = flume::unbounded();
        let anthropic = endpoint_config(config(AiProvider::Anthropic), endpoint);
        spawn_chat_turn(
            anthropic,
            "sk-ant-e2e".into(),
            vec![ChatMessage::user("看端口")],
            &[run_command_tool()],
            Arc::default(),
            tx,
        );
        // 零正文增量：工具碎片只在读线程聚合，Done 一次性送达成品
        let events = collect_events(rx, 1);
        assert_eq!(
            events,
            vec![AiStreamEvent::Done {
                stop_reason: Some("tool_use".into()),
                usage: Some(StreamUsage {
                    input_tokens: 25,
                    output_tokens: 42
                }),
                tool_calls: vec![ToolCallRequest {
                    id: "toolu_1".into(),
                    name: "run_command".into(),
                    arguments_json: "{\"command\":\"ss -ltnp\"}".into(),
                }],
            }]
        );
        // 请求线断言：Anthropic 工具定义承载位是 input_schema，tool_choice
        // 是对象形态 {"type":"auto"}。schema 是 serde_json::Value，其对象键
        // 序取决于 preserve_order feature（workspace 构建里 gpui 启用该
        // feature，与单包构建的 BTreeMap 字母序不同），故解析后按语义成员
        // 断言，不钉序列化键序
        let request = captured.lock().unwrap().take().unwrap();
        let body = request.split("\r\n\r\n").nth(1).expect("请求应有头体分隔");
        let value: Value = serde_json::from_str(body).expect("请求体应是合法 JSON");
        assert_eq!(value["tools"][0]["name"], "run_command");
        assert_eq!(value["tools"][0]["description"], "在目标会话执行命令");
        assert_eq!(value["tools"][0]["input_schema"]["type"], "object");
        assert_eq!(
            value["tools"][0]["input_schema"]["properties"]["command"]["type"],
            "string"
        );
        assert_eq!(value["tool_choice"]["type"], "auto");
    }

    #[test]
    fn end_to_end_openai_invalid_tool_arguments_fail_honestly() {
        // 残参绝不进回路：聚合条目不是合法 JSON → 整回合 Failed，不发 Done
        let mut body = String::from(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        );
        for line in [
            r#"data: {"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"run_command","arguments":""}}]}}]}"#,
            r#"data: {"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{oops"}}]}}]}"#,
            r#"data: {"id":"c1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]",
        ] {
            body.push_str(line);
            body.push_str("\n\n");
        }
        let (endpoint, _captured) = serve_once_dynamic(body.into_bytes());
        let (tx, rx) = flume::unbounded();
        let openai = endpoint_config(config(AiProvider::OpenAiCompatible), endpoint);
        spawn_chat_turn(
            openai,
            "sk-e2e".into(),
            vec![ChatMessage::user("看端口")],
            &[run_command_tool()],
            Arc::default(),
            tx,
        );
        let events = collect_events(rx, 1);
        let AiStreamEvent::Failed { message } = &events[0] else {
            panic!("应为 Failed，实际 {:?}", events[0]);
        };
        assert!(message.contains("不是合法 JSON"), "{message}");
    }

    #[test]
    fn end_to_end_empty_tool_arguments_normalize_to_empty_object() {
        // 无参调用：arguments 聚合为空串 → 归一 "{}"（Anthropic 无参 tool_use
        // 的碎片聚合即此形态；空串本身不是合法 JSON，不归一会被误判残参）
        let mut body = String::from(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
        );
        for line in [
            r#"event: message_start"#,
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":25,"output_tokens":1}}}"#,
            r#"event: content_block_start"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_9","name":"list_panes","input":{}}}"#,
            r#"event: content_block_stop"#,
            r#"data: {"type":"content_block_stop","index":0}"#,
            r#"event: message_delta"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}"#,
            r#"event: message_stop"#,
            r#"data: {"type":"message_stop"}"#,
        ] {
            body.push_str(line);
            body.push_str("\n\n");
        }
        let (endpoint, _captured) = serve_once_dynamic(body.into_bytes());
        let (tx, rx) = flume::unbounded();
        let anthropic = endpoint_config(config(AiProvider::Anthropic), endpoint);
        spawn_chat_turn(
            anthropic,
            "sk-ant-e2e".into(),
            vec![ChatMessage::user("列会话")],
            &[],
            Arc::default(),
            tx,
        );
        let events = collect_events(rx, 1);
        assert_eq!(
            events,
            vec![AiStreamEvent::Done {
                stop_reason: Some("tool_use".into()),
                usage: Some(StreamUsage {
                    input_tokens: 25,
                    output_tokens: 7
                }),
                tool_calls: vec![ToolCallRequest {
                    id: "toolu_9".into(),
                    name: "list_panes".into(),
                    arguments_json: "{}".into(),
                }],
            }]
        );
    }

    #[test]
    fn end_to_end_http_429_surfaces_retry_after() {
        let (endpoint, _captured) = serve_once(RATE_LIMIT_RESPONSE);
        let (tx, rx) = flume::unbounded();
        let openai = endpoint_config(config(AiProvider::OpenAiCompatible), endpoint);
        spawn_chat_stream(
            openai,
            "sk-e2e".into(),
            vec![ChatMessage::user("hi")],
            Arc::default(),
            tx,
        );
        let events = collect_events(rx, 1);
        assert_eq!(events.len(), 1);
        let AiStreamEvent::Failed { message } = &events[0] else {
            panic!("应为 Failed，实际 {:?}", events[0]);
        };
        assert!(message.contains("限流"), "{message}");
        assert!(message.contains("21"), "{message}");
        // 错误体只透传机器标识，服务端自由文本不回显
        assert!(!message.contains("Rate limit exceeded"), "{message}");
        assert!(message.contains("rate_limit_error"), "{message}");
    }

    #[test]
    fn end_to_end_socks_proxy_rejected_without_silent_direct() {
        // 端点指向活服务、代理指 SOCKS：必须 Failed 且服务端零连接——
        // 静默直连会让本应走代理的流量绕过代理外发（§7.4）
        let (endpoint, captured) = serve_once(OPENAI_SSE_RESPONSE);
        let (tx, rx) = flume::unbounded();
        let mut socks = endpoint_config(config(AiProvider::OpenAiCompatible), endpoint);
        socks.proxy = "socks5://127.0.0.1:1080".into();
        spawn_chat_stream(
            socks,
            "sk-e2e".into(),
            vec![ChatMessage::user("hi")],
            Arc::default(),
            tx,
        );
        let events = collect_events(rx, 1);
        let AiStreamEvent::Failed { message } = &events[0] else {
            panic!("应为 Failed，实际 {:?}", events[0]);
        };
        assert!(message.contains("SOCKS"), "{message}");
        // 服务端未收到任何请求（绝不静默直连）
        assert!(captured.lock().unwrap().is_none());
    }

    #[test]
    fn end_to_end_unresolvable_proxy_fails() {
        // http(s) 前缀但 Proxy::new 运行期解析失败：Failed 拒绝请求
        let (endpoint, captured) = serve_once(OPENAI_SSE_RESPONSE);
        let (tx, rx) = flume::unbounded();
        let mut broken = endpoint_config(config(AiProvider::OpenAiCompatible), endpoint);
        broken.proxy = "http://[bad".into();
        spawn_chat_stream(
            broken,
            "sk-e2e".into(),
            vec![ChatMessage::user("hi")],
            Arc::default(),
            tx,
        );
        let events = collect_events(rx, 1);
        let AiStreamEvent::Failed { message } = &events[0] else {
            panic!("应为 Failed，实际 {:?}", events[0]);
        };
        assert!(message.contains("代理地址解析失败"), "{message}");
        assert!(captured.lock().unwrap().is_none());
    }

    #[test]
    fn stop_before_spawn_yields_no_events() {
        let (endpoint, captured) = serve_once(OPENAI_SSE_RESPONSE);
        let (tx, rx) = flume::unbounded();
        let openai = endpoint_config(config(AiProvider::OpenAiCompatible), endpoint);
        let stop = Arc::new(AtomicBool::new(true));
        spawn_chat_stream(
            openai,
            "sk-e2e".into(),
            vec![ChatMessage::user("hi")],
            stop,
            tx,
        );
        // 线程前置门直接退出：通道断开且零事件，服务端零连接
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(flume::RecvTimeoutError::Disconnected)
        ));
        assert!(captured.lock().unwrap().is_none());
    }

    // ------------------------------------------------------------ 模型列表拉取

    #[test]
    fn models_url_resolves_default_and_custom_endpoints() {
        // endpoint 空 = provider 默认；OpenAI 兼容端不拼参数（官方 GET /models
        // 无任何参数，严格中转端点会拒未知 limit），Anthropic 拉 limit 上限
        assert_eq!(
            models_url(&config(AiProvider::OpenAiCompatible)).unwrap(),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            models_url(&config(AiProvider::Anthropic)).unwrap(),
            "https://api.anthropic.com/v1/models?limit=1000"
        );
        // 自定义端点：末尾 / 归一剥掉后拼路径
        let mut relay = config(AiProvider::OpenAiCompatible);
        relay.endpoint = "https://relay.example.com/v1/".into();
        assert_eq!(
            models_url(&relay).unwrap(),
            "https://relay.example.com/v1/models"
        );
        let mut relay = config(AiProvider::Anthropic);
        relay.endpoint = " https://relay.example.com ".into();
        assert_eq!(
            models_url(&relay).unwrap(),
            "https://relay.example.com/v1/models?limit=1000"
        );
        // Unknown 提供商拒绝构造
        assert!(models_url(&config(AiProvider::Unknown)).is_err());
    }

    #[test]
    fn parse_models_response_tolerates_three_shapes() {
        // 档一：官方 OpenAI 形（object + data，条目只认 id）
        let body = "{\"object\":\"list\",\"data\":[{\"id\":\"gpt-4o-mini\",\"object\":\"model\",\
                    \"created\":1700000000,\"owned_by\":\"openai\"},{\"id\":\"gpt-4o\"}]}";
        assert_eq!(
            parse_models_response(AiProvider::OpenAiCompatible, body).unwrap(),
            vec![
                AiModelInfo {
                    id: "gpt-4o-mini".into(),
                    display: None
                },
                AiModelInfo {
                    id: "gpt-4o".into(),
                    display: None
                },
            ]
        );
        // 档二：Anthropic 形（data + display_name 展示位）
        let body = "{\"data\":[{\"id\":\"claude-sonnet\",\"type\":\"model\",\
                    \"display_name\":\"Claude Sonnet\"}],\"has_more\":false}";
        assert_eq!(
            parse_models_response(AiProvider::Anthropic, body).unwrap(),
            vec![AiModelInfo {
                id: "claude-sonnet".into(),
                display: Some("Claude Sonnet".into())
            }]
        );
        // 档三：中转「只回 data」与顶层裸数组也收；display_name 空白归 None
        let body = "{\"data\":[{\"id\":\"m1\",\"display_name\":\"   \"}]}";
        assert_eq!(
            parse_models_response(AiProvider::OpenAiCompatible, body).unwrap(),
            vec![AiModelInfo {
                id: "m1".into(),
                display: None
            }]
        );
        let body = "[{\"id\":\"bare-1\"},{\"id\":\"bare-2\"}]";
        assert_eq!(
            parse_models_response(AiProvider::Anthropic, body).unwrap(),
            vec![
                AiModelInfo {
                    id: "bare-1".into(),
                    display: None
                },
                AiModelInfo {
                    id: "bare-2".into(),
                    display: None
                },
            ]
        );
    }

    #[test]
    fn parse_models_response_skips_bad_entries_and_dedupes_with_cap() {
        // 坏条目（id 缺失 / 空白 / 非字符串）跳过；同 id 去重保序
        let body = "{\"data\":[{\"object\":\"model\"},{\"id\":\"  \"},{\"id\":42},\
                    {\"id\":\"dup\"},{\"id\":\"dup\",\"display_name\":\"重复的第二条\"},\
                    {\"id\":\"last\"}]}";
        assert_eq!(
            parse_models_response(AiProvider::OpenAiCompatible, body).unwrap(),
            vec![
                AiModelInfo {
                    id: "dup".into(),
                    display: None
                },
                AiModelInfo {
                    id: "last".into(),
                    display: None
                },
            ]
        );
        // 上限 200 截断（防中转站巨表打爆下拉浮层）
        let entries: Vec<String> = (0..MAX_MODEL_CANDIDATES + 50)
            .map(|index| format!("{{\"id\":\"m{index}\"}}"))
            .collect();
        let body = format!("{{\"data\":[{}]}}", entries.join(","));
        let parsed = parse_models_response(AiProvider::OpenAiCompatible, &body).unwrap();
        assert_eq!(parsed.len(), MAX_MODEL_CANDIDATES);
        assert_eq!(parsed[0].id, "m0");
        assert_eq!(
            parsed.last().unwrap().id,
            format!("m{}", MAX_MODEL_CANDIDATES - 1)
        );
        // 空列表是合法成功（app 层以 notice toast 呈现「未返回任何模型」）
        assert_eq!(
            parse_models_response(AiProvider::OpenAiCompatible, "{\"data\":[]}").unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn parse_models_response_rejects_unparseable_bodies() {
        // 坏 JSON / 无 data 的对象 / 标量 / Unknown 提供商
        assert!(
            parse_models_response(AiProvider::OpenAiCompatible, "{oops")
                .unwrap_err()
                .contains("JSON")
        );
        assert!(
            parse_models_response(AiProvider::OpenAiCompatible, "{\"object\":\"list\"}")
                .unwrap_err()
                .contains("data")
        );
        assert!(parse_models_response(AiProvider::OpenAiCompatible, "42").is_err());
        assert!(
            parse_models_response(AiProvider::Unknown, "[{\"id\":\"m\"}]")
                .unwrap_err()
                .contains("未知提供商")
        );
    }

    #[test]
    fn end_to_end_models_fetch_over_local_socket() {
        let (endpoint, captured) = serve_once(MODELS_OK_RESPONSE);
        let openai = endpoint_config(config(AiProvider::OpenAiCompatible), endpoint);
        let models = fetch_models_sync(&openai, "sk-models").unwrap();
        assert_eq!(
            models,
            vec![
                AiModelInfo {
                    id: "gpt-4o-mini".into(),
                    display: None
                },
                AiModelInfo {
                    id: "gpt-4o".into(),
                    display: None
                },
            ]
        );
        // 请求线形态：GET、路径拼接、单一头清单（content-type + Bearer）
        let request = captured.lock().unwrap().take().unwrap().to_lowercase();
        assert!(request.starts_with("get /models "), "{request}");
        assert!(
            request.contains("content-type: application/json"),
            "{request}"
        );
        assert!(
            request.contains("authorization: bearer sk-models"),
            "{request}"
        );
    }

    #[test]
    fn end_to_end_models_fetch_classifies_401_and_hides_key() {
        let (endpoint, _captured) = serve_once(MODELS_UNAUTHORIZED_RESPONSE);
        let openai = endpoint_config(config(AiProvider::OpenAiCompatible), endpoint);
        let error = fetch_models_sync(&openai, "sk-models").unwrap_err();
        assert_eq!(
            error.message,
            "鉴权失败：请检查 API Key（服务端标识：invalid_request_error）"
        );
        assert!(!error.message.contains("sk-abc"), "不得回显 Key 片段");
    }

    #[test]
    fn end_to_end_models_fetch_rejects_unknown_without_contact() {
        let (endpoint, captured) = serve_once(OPENAI_SSE_RESPONSE);
        let mut unknown = endpoint_config(config(AiProvider::Unknown), endpoint);
        unknown.provider = AiProvider::Unknown;
        let error = fetch_models_sync(&unknown, "").unwrap_err();
        assert!(error.message.contains("未知提供商"), "{}", error.message);
        // 服务端零连接：拒绝发生在请求发出之前
        assert!(captured.lock().unwrap().is_none());
    }

    #[test]
    fn spawn_models_fetch_delivers_result_once() {
        let (endpoint, _captured) = serve_once(MODELS_RELAY_RESPONSE);
        let openai = endpoint_config(config(AiProvider::Anthropic), endpoint);
        let (tx, rx) = flume::unbounded();
        spawn_models_fetch(openai, String::new(), tx);
        let models = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("结果一次送达")
            .expect("本地回环应成功");
        assert_eq!(
            models,
            vec![AiModelInfo {
                id: "m1".into(),
                display: None
            }]
        );
    }
}
