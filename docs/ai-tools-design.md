# LaterTerm AI 增强二期：模型列表拉取 + 工具调用回路

> 定稿 2026-12-22。本文是 [ai-chat-design.md](ai-chat-design.md)（一期侧栏顾问）
> 的续篇：一期解决「AI 只建议、人执行」的问答闭环；二期在此基础上加两件事
> ——**设置弹窗一键拉取模型列表**与**受控的工具调用回路**（代理模式）。
> 本文所有代码锚点均为设计期逐文件核实（只读勘察，行号以当次工作区为准）。

## 0. 与 roadmap「不做 AI 自动执行」措辞的再次对齐

`docs/roadmap.md:14` 现行措辞是「不做 AI 自动执行（Warp 路线）——AI 助手仅作
侧栏顾问，命令逐条确认」。本设计不违背其本意，但要求随切片第 4 步同步改写：

- 拒绝的仍是 **Warp 路线**：AI-first、无护栏自动执行、终端控制权旁落；
- 二期引入的是**显式开启、多重护栏的代理模式**：默认关闭；高危黑名单
  恒强制人工确认；步数上限 + 单命令超时；活动卡全程可审计；
  关闭（默认态）时行为与一期逐字节一致。

措辞改为「不做无护栏的 AI 自动执行（Warp 路线）——命令默认逐条确认；代理
模式须显式开启，黑名单恒确认、全程可审计」。该改动不单开 PR。

## 1. 结论速览

| 决策点 | 结论 | 一句话理由 |
| --- | --- | --- |
| 模型列表 | laterterm-ai 新增 GET `{base}/models`（双协议同 Agent 同头清单）；弹窗「拉取」钮 + anchored 下拉 | 复用 build_agent / request_headers / 错误分类，改动面收敛 |
| 列表持久化 | **不落盘**（内存态，弹窗关闭即弃） | 硬要求 1；落盘要迁移与失效策略，无业务价值 |
| ToolCall IR | ChatMessage 加 `tool_calls` / `Tool` 角色，参数统一为 JSON **字符串** | 与 OpenAI 线形天然对齐；避免 serde_json::Value 破 `Eq` |
| 向后兼容 | 无工具会话的请求体**逐字节与现在一致**（字段 skip-if-empty + 组装分流） | 硬要求 2；一期请求构造/请求线断言单测零改动通过即 wire 回归证据（Done 三处测试构造点机械补空字段，§3.1） |
| 流式工具增量 | parse_line 保持无状态纯函数，增量带 `index`；聚合态放读线程 | 一期 parse_line 可单测形态不破（lib.rs:325） |
| 工具集 | `run_command{pane_id?, command, timeout_secs?}` / `read_terminal{pane_id?}` / `list_panes{}` | 最小闭环；pane_id 一律 u64 回指（标题动态可重复不可作键） |
| 代理模式开关 | 面板 AI 页签芯片行「代理模式」开关，持久化 `[ai_tools].agent_enabled`，**默认 false** | 硬要求 4b：显式开启 + 每回合可见 |
| 黑名单 | 内置默认清单**恒生效不可关**，用户 `[ai_tools].deny_patterns` 只能**追加** | 防「清空白名单变空跑」的安全坑（Warp denylist 恒优先同精神） |
| 执行通路 | 复用 `send_text` 裸写 PTY（带 `\n` 自动「外部提交不入史」）；**不抢焦点**（flow_send_text 先例）；静默轮询截取 `visible_text` | 命令卡确认链路（focus_pane）不适用自动执行 |
| 输出钳制 | 消毒 + 24k 钳制 → `result_text`（**回发投影源**，会话内存态不落盘、声明不修剪）；UI 只显 `output_excerpt` ≤3 行、永不进 wire；终态全覆盖配对（Denied/Stopped 也回 is_error 消息） | 硬要求 4e；tool_use↔tool_result 配对契约 + 同会话回放恒一致（§6.2） |
| 步数/超时 | 每回合 ≤15 步（可配）；单命令等待默认 30s（可配，上限 60s） | LangChain max_iterations=15 行业基线；硬要求 4d |
| 停止语义 | 停止 = 泵丢弃迟到事件 + 回路不再续发 + 在途工具活动卡标「已停止」 | 已写入 PTY 的字节不可撤回，如实定态 |
| 切片 | 4 步（models → 协议 IR → 执行器/安全闸 → 回路/UI），每步独立 cargo check | 纵向切片；models 与 IR 互不依赖可并行 |

## 2. 模型列表拉取（双协议 GET /models）

### 2.1 协议层（laterterm-ai）

线上形状（出处见本次调研材料：openai-openapi main 分支 openapi.yaml 实测提取
ListModelsResponse；Anthropic docs /api/models-list 实抓）：

| | OpenAI 兼容 | Anthropic |
| --- | --- | --- |
| 路径 | `{base}/models` | `{base}/v1/models` |
| 鉴权头 | 与 chat 同一套：`Authorization: Bearer` | `x-api-key` + `anthropic-version: 2023-06-01`（常量已在 lib.rs:46） |
| query | `limit`（默认 10000 够用）| `limit=1000`（协议上限） |
| 响应 | `{"object":"list","data":[{"id",…}],"has_more":…}` | `{"data":[{"id","display_name",…}],"has_more":…}` |

```rust
/// 单个候选模型（id 喂回「默认模型」字段；display 仅展示）。
pub struct AiModelInfo { pub id: String, pub display: Option<String> }

/// 解析 {base}/models 响应体（纯函数，宽容口径）：顶层是数组直接用；
/// 否则取 `data` 数组；条目只取 `id`（str、非空、trim），`display_name`
/// 可缺。去重保序、上限 [`MAX_MODEL_CANDIDATES`]（200）截断——防中转站
/// 回巨表打爆下拉浮层。
pub fn parse_models_response(provider: AiProvider, body: &str)
    -> Result<Vec<AiModelInfo>, String>;

/// GET {base}/models 的 URL（base 归一口径照 request_url lib.rs:181-194）。
pub fn models_url(config: &AiConfig) -> Result<String, String>;

/// 阻塞拉取（在专属线程里跑）。复用 build_agent（lib.rs:774-783：connect
/// 10s / recv_response 60s / http_status_as_error(false) / proxy——模型列表
/// 是短响应，不另设旋钮）与 request_headers（lib.rs:294-317，content-type
/// 对 GET 无 body 属冗余但合法，为「单一头清单」口径保留）；非 2xx 走
/// classify_http_status（lib.rs:516），网络层走 classify_network_error
/// （lib.rs:556），错误体 read_error_body 64KiB 截断（lib.rs:788-795）。
/// GET 无 body：ureq `request.call()`（POST .send(bytes) 同款流程先例
/// lib.rs:650-674）。
pub fn fetch_models_sync(config: &AiConfig, key: &str)
    -> Result<Vec<AiModelInfo>, AiError>;

/// 专属线程 runner（形态同 spawn_chat_stream lib.rs:584-603）：所有失败
/// （含线程起不来）折 `Err(AiError)` 一次送达 tx，不 panic 不静默。
pub fn spawn_models_fetch(config: AiConfig, key: String,
    tx: flume::Sender<Result<Vec<AiModelInfo>, AiError>>);
```

宽容解析的三档实测覆盖（单测 fixture）：官方 OpenAI 形、Anthropic 形（取
`display_name`）、第三方中转「只回 `{"data":[…]}`」形；顶层裸数组也收。

### 2.2 设置弹窗（app 层）

照 `test_ai_connection`（workspace.rs:7335-7435）的形状平移：

- 状态三件（WorkspaceView 新字段，全内存态）：`ai_model_candidates:
  Vec<AiModelInfo>`、`ai_models_fetching: bool`（防重入门，照 ai_test_running
  workspace.rs:7337-7339）、`ai_model_dropdown_open: Option<Point<Pixels>>`
  （照 `workflow_dropdown_open: Option<(usize, Point<Pixels>)>`
  workspace.rs:6280-6291 的锚定坐标模式）；
- 入口钮：`ai_edit_modal` 的「默认模型」字段行（workspace.rs:15786 附近
  `dialog_field_row(ui,"默认模型",field)`）下方加一行 `setting_button_keyed`
  「拉取模型列表」；`provider == Unknown` 时**不渲染**（硬要求 1）；按钮在途
  呈「拉取中…」；
- Key 取舍照抄 test_ai_connection 三段（workspace.rs:7388-7395）：输入框
  非空优先 → 编辑态回读原账户 `ai_account(original)` + `run_secret_op` →
  空 Key；后台 `cx.spawn` + `background_executor().spawn` 里起
  `spawn_models_fetch`，`recv_timeout(90s)` 墙钟收敛（`await_connection_verdict`
  workspace.rs:7308-7329 同语义；列表响应小，预算只保守不收紧）；
- 失败 → `show_server_error_toast`（「拉取模型列表失败：{原因}」，原因已是
  classify 后的中文文案，不含 Key 片段）；成功 → 回填 `ai_model_candidates`
  并展开下拉浮层；候选为空 → notice toast「服务端未返回任何模型」；
- 下拉浮层照 `workflow_reference_dropdown`（workspace.rs:6295-6350）整套
  基建：`deferred(anchored().position(position).snap_to_window())` +
  `.with_priority(1)`（绘制在模态弹窗之上）、`max_h(px(220)) +
  overflow_y_scroll`、`on_mouse_down_out` 收起、菜单内
  `stop_propagation` 防穿透、选中项 accent 高亮；条目 label = id（有
  display 时「id · display」），点选把 **id** 写回「默认模型」输入框
  （`ai_fields` 中 label="默认模型" 的 CommandTextField，读回键口径
  workspace.rs:7022-7028）并收起；
- 浮层挂载点照 workflow 下拉的窗口根挂法（workspace.rs:13531-13537
  `when_some` 臂）；`dismiss_ai`/`cancel_ai` 关弹窗时一并清三个状态
  （列表不落盘，硬要求 1）。

## 3. 统一 ToolCall IR（协议层）

### 3.1 数据模型（laterterm-ai/src/lib.rs 增量）

```rust
/// ChatRole 增加 Tool 变体（OpenAI role "tool"；Anthropic 侧在 request_body
/// 组装期折叠为 user 消息的 tool_result 块，见 3.3）。
pub enum ChatRole { System, User, Assistant, Tool }

/// 一次工具调用（协议无关 IR）。arguments 统一为 **JSON 字符串**：
/// OpenAI 线形本就是字符串（官方 schema 明言模型可能产出非法 JSON，必须
/// parse+validate）；Anthropic input 是对象，解析后 re-serialize 归一。
/// 存 String 而非 serde_json::Value：ChatMessage/ChatDelta 均是 PartialEq+Eq
/// （lib.rs:72/110），Value 不便入 Eq 类型族。
pub struct ToolCallRequest { pub id: String, pub name: String,
    pub arguments_json: String }

/// 工具定义（app 层构造，协议层只做形状转换）。
pub struct ToolDefinition { pub name: String, pub description: String,
    /// JSON Schema 对象的 JSON 文本；构造期 parse 校验，失败拒绝发请求。
    pub parameters_json: String }

/// ChatMessage 扩展（**内存 IR，不直接上 wire**——wire 形状由 §3.2/§3.3
/// 的协议专属组装 struct 决定，「无工具会话字段不上 wire」由组装侧保证）。
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    pub tool_calls: Vec<ToolCallRequest>,   // 仅 Assistant
    pub tool_call_id: Option<String>,       // 仅 Tool
    /// 仅 Tool：结果是否失败（终态投影表见 §6.2）。**IR/Anthropic 承载
    /// 位**：OpenAI 组装为独立线形 struct
    /// `OpenAiToolMessage{role:"tool", tool_call_id, content}`——is_error
    /// **无条件省略**（OpenAI 协议的 tool 消息无此字段；Azure OpenAI 等
    /// 严格端点拒绝未知参数，且失败语义本就由 content 承载，字段对模型
    /// 零增量信息）；Anthropic 映射 tool_result.is_error（§3.3）。
    pub is_error: bool,
}
```

`ChatDelta` 增量扩展（全部带 `index`，parse_line 保持**无状态纯函数**，
聚合态放读线程，§3.4）：

```rust
pub struct ChatDelta {
    // …现有 text/thinking/stop_reason/usage 不动…
    /// 工具调用开始（OpenAI：delta.tool_calls[] 首增量携带 id/name；
    /// Anthropic：content_block_start(type=tool_use, id+name)）。
    pub tool_start: Option<ToolCallStart>,       // {index, id, name}
    /// 工具参数字符串碎片（两协议归一：OpenAI function.arguments 片段 /
    /// Anthropic input_json_delta.partial_json）。
    pub tool_args_delta: Option<ToolArgsDelta>,  // {index, fragment}
    /// 参数收口（仅 Anthropic content_block_stop 提供 index；OpenAI 由
    /// finish_reason="tool_calls" 整体收口，见 §3.4）。
    pub tool_end_index: Option<usize>,
}
```

`AiStreamEvent::Done` 扩展一臂字段：

```rust
Done { stop_reason: Option<String>, usage: Option<StreamUsage>,
       /// 非空 = 模型发起了工具调用（回路信号）；读线程聚合成品一次性
       /// 送达（与 stop_reason/usage 的聚合转发同形态，lib.rs:733）。
       tool_calls: Vec<ToolCallRequest> }
```

现有消费者 `AiStreamEvent::Done { .. }`（workspace.rs:7987）用 `..` 通配，
加字段不破编译。**但既有测试有三处以全列字段方式构造 Done 并
`assert_eq` 精确比较**——`lib.rs:1398-1404`（OpenAI 端到端）、
`lib.rs:1447-1454`（Anthropic 端到端）、`workspace_tests.rs:70-73`
（connection_verdict）；枚举 struct variant 构造缺字段是 E0063 编译错误，
这三处需**机械补 `tool_calls: Vec::new()`**（一行改动/处）。不选独立
事件变体（如 `ToolCallsDone`）的理由：终止事件双变体要求读线程、泵、
apply_ai_events、回路判据四处双臂分派，复杂度远高于三处测试构造点机械
补字段；且 Done 承载 tool_calls 后「终止 + 回路信号」单一事件臂，app 层
判据只有一处。注意：进程内事件类型**不属 wire 形状**——字节级兼容论证
（§3.2）不依赖事件类型不变，两者口径分开陈述。

### 3.2 请求侧：tools 定义与向后兼容论证

请求体 struct 增量（两协议同法）：

```rust
struct OpenAiChatRequest<'a> {
    // …现有字段不动…
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OpenAiTool<'a>>,          // {type:"function", function:{name,description,parameters,strict:false}}
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<serde_json::Value>,  // 固定 "auto"
}
```

**「未开启工具时请求形状与现在完全一致」的论证（硬要求 2）**：

1. `tools`/`tool_choice` 均 `skip_serializing_if` 空——不带工具的会话
   序列化字节里这两个键**不存在**；
2. 消息线形：不带工具的会话中所有 ChatMessage 的 `tool_calls` 为空、
   `tool_call_id` 为 None，`ProtocolMessage`（lib.rs:197-210）产出的
   `{role, content}` 与现在逐字节相同；带工具的 assistant 消息
   content 序列化为字符串或 null（有 tool_calls 时），tool 消息序列化为
   `{role:"tool", tool_call_id, content}`——都只在**有工具消息的会话**
   出现；`is_error` **恒不出现于 OpenAI 线形**（组装 struct 无此字段，
   §3.1；它仅存在于 Anthropic tool_result 块）；
3. Anthropic 侧组装分流（§3.3）：会话不含任何工具消息时走**现有字符串
   线形路径原封不动**，只有含工具消息的会话才切块数组形态；
4. 回归证据（**口径精确到 wire**）：一期请求构造单测（lib.rs:863-967
   断言 messages 长度、system 位置、max_tokens、头清单）与端到端**请求线
   断言**（lib.rs:1407-1422/1457-1465）零改动原样通过，即为 wire 形状
   不变的活证明；进程内事件类型不属此论证（§3.1：三处 Done 测试构造点
   机械补空字段，见 E0063 注记）；
5. 公共 API 兼容：新增 `spawn_chat_turn(config, key, messages, tools,
   stop, tx)`；`spawn_chat_stream` 保留签名，内部以 `tools=&[]` 转发
   ——一期调用方（test_ai_connection workspace.rs:7401、send_ai_message
   workspace.rs:7880）零改动；一期单测除三处 Done 构造点（§3.1 清单）
   外零改动。

runner 签名（`spawn_chat_turn`）按「每回合一线程」惯例：tools 由 app 层
在回合发起时快照传入。

### 3.3 Anthropic 组块：request_body 的分流组装

Anthropic 的工具调用/结果是 content 坂数组而非独立字段，组块是本次
协议层最大的新形状。纯函数 `anthropic_wire_messages(messages) ->
Result<Vec<AnthropicWireMessage>, String>`：

- **分流门**：`messages.iter().all(|m| m.tool_calls.is_empty() &&
  m.role != ChatRole::Tool)` → 返回现有字符串线形（一期路径，字节不变）；
- 否则逐条转块数组：
  - Assistant：`content = [text 块（text 非空时）] + tool_calls.map(→
    {"type":"tool_use","id","name","input": parse(arguments_json)})`；
    arguments_json 解析失败 → 整条请求 Err（该消息入账前 app 层已校验，
    此为最后一道防线）；
  - Tool 结果：`{"type":"tool_result","tool_use_id","content",
    "is_error"}` 块，**合并进一条 user 消息**（Anthropic 要求 tool_result
    必须在紧随 tool_use 的 user 消息里；同回合多工具结果合并为同一条
    user 的多块）；该 user 消息里若还有相邻的普通 user 文本（app 层组装
    顺序保证不相邻，见 §6.3），文本转 text 块并列；
  - 无 tool 的普通消息：单 text 块数组（与字符串线形语义等价）；
- system 提升 / 空对话拒绝等现有逻辑（lib.rs:259-282）不变，仅消息源
  换成组块形态。

`is_error` 语义：执行失败/用户拒绝/超时/停止的结果 `true`（官方契约：
模型据此区分「结果为空」与「执行失败」）。承载位 = `ChatMessage.is_error`
（§3.1 内存 IR；OpenAI 线形**恒省略**、Anthropic 映射 tool_result.is_error）；
各终态的定案文本与投影表见 §6.2。

### 3.4 流式解析：双协议增量与读线程聚合

| | OpenAI 兼容 | Anthropic |
| --- | --- | --- |
| 开始 | `delta.tool_calls[i]` 首增量：仅此增量带 `id`/`type`/`function.name`（schema 唯一必填是 index） | `content_block_start`：`index` + `content_block.{type:"tool_use",id,name,input:{}}` |
| 参数增量 | 同 index 的后续增量只有 `function.arguments` 字符串碎片，纯追加 | `content_block_delta(delta.type=="input_json_delta")` 的 `partial_json` 碎片，纯追加 |
| 收口 | `finish_reason=="tool_calls"` 或流终止（无逐块 stop 事件） | `content_block_stop{index}` |
| 禁改点 | `normalize_delta`（lib.rs:362-368）判「默认值 → Skip」：工具字段加入 ChatDelta 后「只带工具数据」的增量自然非默认，不会被吞 | `content_block_start/stop` 现落 `_ =>` 臂（lib.rs:464-466）——**必须改为捕获**，这是本次必改的现行为 |

读线程聚合器（`run_chat_stream` 局部，`BTreeMap<usize, PendingToolCall>`，
`PendingToolCall{id,name,args:String}`）：

1. `tool_start` → 插入条目；同 index 重复 start（防御）覆盖；
2. `tool_args_delta` → `entry.args.push_str(fragment)`；**绝不流式 parse**
   （官方明示 partial_json 是部分 JSON 文本，中途非法是常态）；
3. Anthropic `tool_end_index` → 条目标记完成（参数不再增长）；
4. OpenAI 无逐块收口：`finish_reason=="tool_calls"` 时把全部条目按 index
   序整体 `serde_json::from_str` 校验，任一失败 → 该条目丢弃并折入
   Failed 语义（「工具调用参数不是合法 JSON」）——诚实失败，绝不把残参
   当完整调用执行；
5. 终止（`SseOutcome::Done`/EOF/`[DONE]`）时聚合非空 → 随 `Done` 事件
   一次性发出 `tool_calls`。Anthropic 的 message_delta stop_reason
   `"tool_use"` 与 OpenAI `"tool_calls"` 都只是记录，**回路判据统一用
   `Done.tool_calls` 非空**（不解析两协议各自字面量，app 层零协议感知）。

单测形态：一期 `serve_once` 本地回环基建（lib.rs:1284-1298）+ 双协议工具
流 fixture（OpenAI：role→content→tool_calls 首增量→arguments 两段→
finish_reason；Anthropic：调研材料抓取的官方全流样例 start→delta×2→stop→
message_delta），断言 `Done.tool_calls` 聚合成品与请求线 tools 形状。

## 4. 工具集与执行通路（app 层）

### 4.1 工具定义（发给模型的 tools）

```rust
run_command    { pane_id?: u64, command: string, timeout_secs?: u32 }
               // command 必填；pane_id 缺省按 default_cmd_target 推导
               // （ai_assistant_ui.rs:373-397：附加块 pane_id 回指 > 焦点
               // Running > 首个 Running > 拒绝）；timeout_secs 上限 60
read_terminal  { pane_id?: u64 }        // 同上推导；只读
list_panes     {}                       // Running 窗格平表（ai_pane_options workspace.rs:7628-7638 投影）
```

- schema 来源标签：窗格枚举给模型的是 `list_panes` 的输出（pane_id +
  title + ssh）；title 动态可重复**仅作展示**，回指一律 pane_id
  （一期 §3.3 结论，pane_id 单调递增不复用，workspace.rs:120/3447）；
- `strict:false`（OpenAI）不启用严格出参——工具结果在 app 侧 parse+validate
  （3.4 已保证 JSON 合法），字段校验在执行器做；
- 系统提示按模式拼装（`system_prompt()` ai_assistant_ui.rs:184-193 的
  模式化扩展）：代理模式追加「需要执行操作时调用 run_command 工具，纯
  建议仍可用围栏块」；非代理模式维持一期文案（不发 tools，围栏是唯一
  通道）。

### 4.2 执行器（写 PTY → 等待 → 截取）

**写入**：新私有 fn `tool_send_to_pane(pane_id, command, cx)`——形态抄
`flow_send_text`（workspace.rs:10605-10612，**有意不抢焦点**）：Running 门
+ `terminal.send_text(&format!("{command}\n"))`。不抢焦点的理由：自动执行
不改变用户正在看的窗格（命令卡人工确认链路的 focus_pane 语义不适用）。
`send_text` 带 `\n` 自动触发 `note_external_submit()`（view.rs:2743-2750）
——程序下发不入命令历史，与工作流同口径。

**单行硬约束**：工具参数 `command` 含 `\n`/`\r` → 拒绝执行，tool 结果
`is_error=true`、内容「命令包含换行，已拒绝自动执行」。理由：一段多行文本
落 PTY = 连续执行多条命令，两段确认「一次弹窗一条命令」的不变量无法在
自动路径守住；围栏拆行分卡的同一防线（ai_assistant_ui.rs:283-299）在
工具侧的前置化。命令长度同段设闸（v5，复审小注：附加块 24k 钳制不覆盖
工具命令）：上限 8 192 **字符**，超限拒绝「命令过长（上限 8192 字符），
已拒绝自动执行」——命令是执行字节而非文本上下文，超长输入会塞满 PTY 行
缓冲并制造无意义巨写。

**等待**：`cx.spawn` + `background_executor().timer` 静默轮询（勘察核实
的同构先例：show_toast 定时 workspace.rs:4585-4590、termview 150ms 防抖
view.rs:3043-3046；**只允许 timer await，禁止阻塞 recv**——泵跑在前台
执行器）：

```
loop {
  timer(500ms).await;
  this.update(cx, |ws, cx| -> Sample {      // 截取必须在 update 闭包内：
    if 已停止/回合被丢弃 { Stopped }         // with_term 同步锁 + Entity::read 需 &App
    sample = pane.terminal.read(cx).visible_text()
  })?;  // workspace 已销毁 update 报错 → 按泵口径直接退出
  if sample == previous { stable += 1; if stable >= 2 { break } } else { stable = 0 }
  if elapsed >= timeout { break }           // timeout = min(参数, 60s)，默认 30s
}
```

连续两次 500ms 采样相同即视为输出静默（`PANE_FLOW_SETTLE`=800ms
flow.rs:134 的同款思想，轮询实现更简单）；备用屏 `visible_text()==None`
（view.rs:2969-3003）→ 结果文本「目标会话处于备用屏（vim/htop 等），无可见
输出可读取」（非 error——命令确实执行了，只是读不到）。

**截取**：`sanitize_chat_text`（C0/C1/双向符，ai_assistant_ui.rs:261-271）
+ `clamp_context_text` 24k 字符钳制（ai_assistant_ui.rs:276-281，截断事实
原样告知模型：「…[输出已截断]」）。**注意**：截取的是写入后全屏可见区，
含命令回显本身——如实回给模型（模型本就需要看到自己命令的回显与退出码
提示；aider/shell-gpt 回灌「Exit code + Output」同精神，本通路没有退出码
概念，如实回显可见区即为诚实口径，文档明示此边界）。

**read_terminal**：推导 pane_id（缺省时 default_cmd_target 链）→ 同一
截取段；窗格不存在/非 Running → `is_error=true`「会话不存在/已退出」（与
attach_ai_context_from_pane 拒绝口径 workspace.rs:7504-7518 一致）。

**list_panes**：`ai_pane_options()` 投影 JSON 数组（pane_id/title/ssh），
纯同步无 IO。

### 4.3 黑名单与命令分类（硬要求 4c）

```rust
pub(crate) enum ToolGate { Auto, NeedsConfirm(String /*命中原因*/) }

/// 分类（纯函数，单测钉死）：命中黑名单 → NeedsConfirm；
/// 其余 → Auto。**不存在 Reject 臂**：用户拒绝发生在确认弹窗（模型收到
/// is_error=true 的配对 tool 结果，§6.2 投影表），不出现「端侧静默处决」。
pub(crate) fn classify_tool_command(command: &str, extra: &[Regex]) -> ToolGate
```

- **内置默认清单恒生效、不可关闭**；`[ai_tools].deny_patterns` 是**追加**
  而非覆盖——防「用户清空配置 = 黑名单清空跑」的安全坑（Warp denylist
  恒优先于一切放行规则的同一精神，出处见调研材料）。载入期剔除编译失败
  的坏正则（sanitize 口径，ai.rs sanitize_config 同思路）；
- 内置清单（regex，大小写敏感、匹配完整命令串）。动词锚点是
  `(?:^|[;|&])\s*`（v5 加固，原稿 `^\s*`）：shell 的 `;`/`&&`/`||` 链式
  组合会让高危动词出现在串中段（`echo ok; sudo rm -rf /`、
  `cd /tmp && mkfs.ext4 /dev/sdb1`），行首锚定对这类 LLM 最自然的组合
  形态全部落空；分隔符边界后仍锚词元，普通词中段不受影响：

```text
(?:^|[;|&])\s*(sudo|doas)\b                       # 提权
(?:^|[;|&])\s*rm\b                                # 删除（全拦：参数形态难穷举，安全优先）
(?:^|[;|&])\s*(mkfs(\.\w+)?|wipefs|fdisk|parted)\b  # 格式化/分区
(?:^|[;|&])\s*dd\b.*\bof=                          # dd 写盘
(?:^|[;|&])\s*(shutdown|reboot|halt|poweroff|init\s+0|init\s+6)\b   # 关机重启
(?:^|[;|&])\s*chmod\s+[^;\n]*\b[0-7]?777\b        # chmod 777（含递归与 0777/4777/7777 等八进制拼写；不锚串尾）
\|\s*(sudo\s+)?(ba|z|da|k)?sh\b                   # 管道落 shell（curl … | sh 形态）
\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:            # fork 炸弹
(?:^|[;|&])\s*(kill|pkill|killall)\b.*\s-9\b      # 强杀进程组
```

- 确认弹窗在命中时**追加红字原因行**（如「命中高危命令保护：sudo」），
  其余复用一期 danger 弹窗全套（ai_cmd_confirm_dialog
  ai_assistant_ui.rs:899-1012）；
- 既有打码正则族（history_ui.rs:41 `MASK_KEYWORD_ASSIGN`）是敏感信息
  识别先例，与黑名单用途不同，不复用不合并不引依赖（regex 已在 app
  Cargo.toml:36）。

**已知绕过面（如实入档，防高估黑名单强度）**：Auto 类命令没有人工确认，
黑名单是唯一端侧闸门，以下形态**不在清单内、会自动执行**——与「rm 全拦：
参数形态难穷举」同一取舍，明示以供清单演进（用户 `deny_patterns` 追加）：

- 前缀提权变体：`env sudo …`、`command sudo …`（动词不在边界词元位）；
- 解释器包裹：`bash -c "…"` / `sh -c "…"`（包裹体可携带任意上列形态，
  绕过全部词元规则）；
- 非管道间接执行：`curl -o x.sh https://… && sh x.sh`（`&&` 链不命中
  `| sh` 管道规则；动词部分已由 v5 锚点加固覆盖，间接执行本身仍不在清单）、
  `wget -O- … | bash` 的变体路径；
- 删除类变体：`find … -delete`、`unlink`、`shred`、`mv … /dev/null`
  （不在清单；`rm` 全拦是因参数形态难穷举，同类工具未逐一枚举）；
- 命令替换：`$(sudo …)`、反引号包裹（分隔符锚点不跨引号/替换边界；
  引号内分隔符会误命中——方向安全，多弹一次确认）。

定位声明：黑名单是**纵深防御的一层而非完备证明**——兜底是确认弹窗
（用户可见的命令全文）与活动卡全程审计；系统提示同时要求模型对破坏性
操作改用围栏块（走人工确认）。不在清单内追求完备性：形态枚举无收敛点，
把「看似安全」的误判留给用户审查比虚假的完备声明更诚实。

## 5. 安全模型（硬要求 4 逐条）

| 硬要求 | 落法 | 锚点 |
| --- | --- | --- |
| a. 默认行为完全不变 | 代理模式默认关；**关 = 请求不带 tools**（字节级与一期一致，§3.2 论证），围栏命令卡 + 两段 danger 确认链路零改动（begin/confirm_ai_command workspace.rs:7661/7746 原样） | §3.2 |
| b. 代理模式默认关 + 显式开启 + 每回合可见 | 面板 AI 页签配置芯片行尾加「代理模式」toggle（setting_button_keyed 选中态即徽标）；持久化 `[ai_tools].agent_enabled`（serde default=false）；流式期间只读不切换（在途回合的 tools 快照已发出） | §6.1 |
| c. 黑名单恒强制确认 | §4.3 分类；代理模式下命中 → 转 danger 弹窗（**同一弹窗结构**，附命中原因），用户「执行」才写 PTY 并回灌结果；「拒绝」→ is_error 结果回给模型；**永不静默自动执行**；agent_enabled 关闭时整条工具通路不存在 | §4.3 |
| d. 步数上限 + 超时 + 停止 | 每回合 `tool_steps` 计数（单回合内工具调用总数，一次多工具调用按条数计）达 `max_steps`（默认 15）→ 封板 + 尾注「工具调用步数达到上限（15），回路已停止」；单命令静默等待超时（默认 30s、参数上限 60s）→ 定态「已超时」+ is_error 结果；停止钮 → ai_stop 置位：泵丢弃迟到事件（apply_ai_events 在途门 workspace.rs:7969-7971 既有）+ 回路不再续发 + 在途等待任务 update 时发现已停止即标「已停止」退出；停止**不删**含活动卡的消息（stop pop 判定修正，§6.2 三处之三） | §6.4 |
| e. 全程可审计 | 每条工具调用一张活动卡（命令/目标/状态/输出摘要），Running 状态即时可见（硬要求 5「执行中状态要可见」），输出摘要在该工具定态后回填（允许流式简化）；输出 24k 钳制（§4.2） | §6.5 |
| f. 旧配置零迁移 | `[ai_tools]` 整节 `#[serde(default)]`；四字段各带 default（agent_enabled=false / max_steps=15 / command_timeout_secs=30 / deny_patterns=[]）；一期单测 `toml_roundtrip`/legacy 兜底（ai.rs:401-407）同款加测 | §6.6 |

**已接受的边界变更（相对一期硬边界 3 的显式定案，v5）**：一期「终端内容
外发需用户主动附加」在代理模式下被实质性放宽——工具读取（read_terminal
结果与 run_command 的输出截取）会**自动截取目标窗格 `visible_text` 回发
给模型**（一期 §6 A 路线的升级条件「敏感信息打码 + 每回合开关（默认关）」
落了后者，打码延后至后续里程碑）。补偿控制：代理模式显式开启且默认关
（4b）、活动卡全程可审计（4e）、黑名单恒确认（4c）、输出 24k 钳制、备用
屏不读。此变更仅存在于 `agent_enabled=true` 的会话；默认态与一期逐字节
一致。

## 6. 回路驱动器与 UI（app 层）

### 6.1 模式开关与配置节

`laterterm-config` 新节（照 ai.rs 惯例：`#[serde(default)]` + validate +
sanitize + 手改坏值兜底）：

```toml
[ai_tools]
agent_enabled = false      # 代理模式（默认关；面板开关读写此值）
max_steps = 15             # 每回合工具调用步数上限（≥1，钳 1..=50）
command_timeout_secs = 30  # 单命令静默等待上限（1..=60）
deny_patterns = []         # 追加黑名单正则（内置清单恒生效不可关）
```

`Settings` 加 `#[serde(default)] pub ai_tools: AiToolsSettings`；旧文件缺
整节 → default 补齐，零迁移（ai.rs:401-407 legacy 单测同款断言）。

面板开关：`config_chip_row`（ai_assistant_ui.rs:450-495）芯片行尾加
「代理模式」钮（选中实心 = 开，同 setting_button_keyed 语义）；点击 →
克隆 settings 快照 → 翻转 `settings.ai_tools.agent_enabled` →
`persist_settings`（workspace.rs:5914，唯一落盘汇口，返回
`anyhow::Result`）→ **失败回滚快照 + `show_server_error_toast`**
（change_ai_setting 快照回滚同款 workspace.rs:7237-7257；面板无
ai_error 行，错误上 toast 而非就地行）+ notify；空配置/流式中点击 →
静默忽略（流式中切换不生效于在途回合，文案 tooltip 说明「下一回合
生效」）。

### 6.2 会话数据模型扩展

```rust
AiMessage::Assistant {
    // …现有 text/thinking/error/commands 不动…
    /// 本回合模型发起的工具调用记录（代理模式）：活动卡数据源 + 双侧
    /// 投影源（assistant 侧 arguments_json、Tool 侧 result_text/result_error）。
    tool_calls: Vec<AiToolActivity>,
}

pub(crate) struct AiToolActivity {
    pub call_id: String,
    pub name: String,           // run_command / read_terminal / list_panes
    /// 模型原始入参 JSON：落账时存入 Done.tool_calls 携带的已验证
    /// arguments_json 原文（读线程聚合期已整体 parse 校验，§3.4）。
    /// assistant 侧 tool_use 投影**只认它**——summary 是展示文本，
    /// 用它反推参数会静默改写模型自己的调用记录。
    pub arguments_json: String,
    pub summary: String,        // 命令文本（run_command）/ 目标（read）/「列出会话」
    pub target: Option<PaneId>, // 解析出的目标窗格（展示用，标题现查）
    pub status: AiToolStatus,   // Running | Done | Failed | Denied | Stopped
                                // | Ignored | Overflow（后两见 §6.2 投影表）
    /// 统一结果文本（终态定案）：Done = 已 sanitize + 24k 钳制的截取
    /// 输出（§4.2）；Failed/超时 = 失败/超时说明；Denied/Stopped = 定案
    /// 文本（§6.2 投影表，文案常量集中一处）。**Tool 结果投影源**——
    /// 会话内存态不落盘。
    pub result_text: Option<String>,
    /// 终态 is_error 标记（与 result_text 同步落）：Done=false，其余 true。
    pub result_error: bool,
    /// UI 摘要（≤3 行，定态后回填）：**仅展示**，永不进 wire。
    pub output_excerpt: Option<String>,
}
```

**投影规则与回放口径（写死，防上下文漂移与配对断裂）**：

- `result_text` 是**会话内存态**：随 `ai_messages` 存活（一期 §3.3 会话
  不落盘、切换配置即清空），不落盘、不进 WebDAV；最坏量级 = max_steps
  （钳 1..=50）× 24k 字符 ≈ 单回合 1.2M 字符，会话内随回合线性增长，
  切换配置/清空即释放。**声明「不修剪」**：任何按条数/时间的修剪都会让
  同一 call_id 两轮回放内容不同（重新引入上下文漂移）——宁可内存可界，
  不破一致性；
- wire 组装**唯一汇口仍是 `build_request_messages`**，双侧面投影：
  - **assistant 侧**：各活动卡 →
    `ToolCallRequest{id: call_id, name, arguments_json}`（原文，字段注释）；
  - **Tool 结果侧**：**每个非 Running（终态）活动卡产出恰好一条配对
    消息** `ChatMessage{role: Tool, tool_call_id, is_error, content}`
    （is_error 仅由 Anthropic 组装落为 tool_result.is_error；OpenAI
    线形恒省略，§3.1）：

| 终态 | content（文案常量集中一处） | is_error |
| --- | --- | --- |
| Done | result_text（24k 钳制截取输出） | false |
| Failed/超时 | result_text（失败/超时说明，如「等待输出超时（30 秒）」） | true |
| Denied | 「用户在确认弹窗中拒绝执行该命令」 | true |
| Stopped | 「用户已停止，未获结果」 | true |
| Ignored（非代理收到 tool_calls） | 「代理模式未开启，该调用已忽略」 | true |
| Overflow（步数上限耗尽未执行） | 「回合工具调用步数达到上限，未执行」 | true |

  **配对不变量**：assistant 带 N 个 tool_call ⇔ 恰好 N 条 Tool 消息逐个
  tool_call_id 配对——OpenAI 对缺失 tool 响应直接 400，Anthropic 要求
  tool_result 块紧随 tool_use（§3.3）。v2 的「跳过 Denied」过滤违反此
  契约（被拒 tool_use 无响应→请求被拒），已废除。Running 卡不应出现在
  重发时点（发送互斥挡新回合、续发在全部定态之后）；防御兜底：万一
  出现按 Stopped 同口径配对，**文案取 Stopped 定案常量同一串**（「用户
  已停止，未获结果」，is_error=true）——兜底与正常定态投影恒同串，杜绝
  同 call_id 两轮回放文案漂移（§6.4 停止同步置卡后该兜底不可达）；
- 续发回合 = 全部工具定态回写后**重建**
  `build_request_messages(&self.ai_messages)`（此时末条 Assistant 已含
  activities 终态与 result_text/result_error），沿用一期「全量重发」
  语义——同一 `call_id` 在本会话任何一轮重发都投影同一份
  arguments_json/result_text/is_error，恒一致；`output_excerpt` 只进
  UI，**永不进 wire**。

- 选 `Assistant` 加列而非新 AiMessage 变体（勘察结论复认）；**末条
  匹配逻辑「三处需动、其余不动」**，三处全部补「无活动卡才算空回合」：
  1. `build_request_messages` 空回合跳过（ai_assistant_ui.rs:222-242）
     ——补 `tool_calls` 非空则不跳（带 tool_calls 的 assistant 必须回发，
     下一轮 tool 配对前提）；
  2. `Done` 臂「响应为空」判定（workspace.rs:7989）——补
     `tool_calls.is_empty()` 条件（有活动卡不是空响应）；
  3. **`stop_ai_stream` 空回合 pop（workspace.rs:7909-7915）**——现判定
     `text`/`thinking` 皆空即 pop，且 `..` 通配会忽略新增字段；代理模式
     下「纯工具调用、无正文」回合是常态，用户在工具执行中点停止会把整条
     含 Running 活动卡的消息删掉——审计轨迹丢失、在途等待任务失去可标
     「已停止」的卡。修法：empty_turn 判定补「活动卡非空则不 pop」，改走
     seal + 「已停止」尾注路径（与有正文回合同款）；**封板时同步把末条
     Assistant 的 Running 卡置 Stopped**（&mut self 直接改卡，不等 500ms
     tick 等待任务——否则停止后立刻发新消息重建 wire 时旧卡仍 Running，
     走兜底文案、下一轮重发又变 Stopped 文案，违反同 call_id 恒一致）。
     其余末条匹配
     （seal_ai_commands、seal_ai_turn_with_error、Delta/Thinking 回填等）
     `..` 通配天然兼容，零改动。
- 落账点：`Done { tool_calls }` 到达时（apply_ai_events 扩展臂）先把
  assistant 正文封板（`seal_ai_commands` 照旧跑——围栏文本卡与工具调用
  并存），再为每条调用 push `AiToolActivity{status: Running,
  arguments_json: 原文, result_text: None, result_error: false,
  output_excerpt: None}`——arguments_json 取读线程聚合校验后的原文
  （§3.4），此后任何投影不再触碰模型入参；
- 顺手防御（build_request_messages 本就是三处修改点之一）：`merge_same_role`
  （ai_assistant_ui.rs:245-254）按 role 合并只拼 content——任一侧
  `tool_calls` 非空则跳过合并、直接 push（合并会静默丢 tool_calls，配对
  断裂）。当前会话流不可达（工具消息由投影生成、天然交替），一行成本防
  未来改动。

### 6.3 回合状态机（代理模式开）

```
send_ai_message（agent_enabled=true）
  → wire 快照 build_request_messages（含工具消息回发）
  → spawn_chat_turn(…, tools=三个定义, …) → 泵
  ← Delta/Thinking（照旧回填）
  ← Done{tool_calls 非空}：
      步数检查：tool_steps + N > max_steps → 落账 activities(Overflow)
        + 封板 + 上限尾注，回路终止（卡按终态配对投影，§6.2——
        绝不落「assistant 带 tool_calls 却无配对卡」的消息）
      否则落账 activities(Running) → 逐条顺序执行（不并行写同一 PTY）：
        run_command: classify → Auto: tool_send_to_pane + 静默轮询截取
                     NeedsConfirm(原因): 弹 danger 确认（附原因行）
                       执行 → 结果；拒绝 → Denied + is_error 结果
        read_terminal / list_panes: 直接执行（只读）
      每条定态 → 回写 activity 状态 + result_text/result_error
      全部定态 → 重建 build_request_messages(&ai_messages)
        （assistant 侧 arguments_json + Tool 侧终态全覆盖配对投影，
        §6.2 回放口径）
        → spawn_chat_turn（步数 +N，同一 ai_stop 位沿用）→ 泵 → 循环
  ← Done{tool_calls 空}：封板（一期路径原样）
  ← Failed：封板（一期路径原样）
```

- 工具结果 → `ChatMessage{role: Tool, tool_call_id, is_error, content}`
  入 **wire 层**（build_request_messages 终态全覆盖配对投影，§6.2——
  Denied/Stopped 也产出 is_error=true 的配对消息，绝不留无响应的
  tool_use），UI 消息流不出现 tool 消息卡（活动卡即 UI 形态）；
- 非代理模式收到 tool_calls（网关无视 tools 缺失仍发调用的防御）：
  活动卡直接标「已忽略（代理模式未开启）」+ 封板，**绝不执行**；
- 顺序执行的理由：多 tool_call 并行写同一 PTY 的交错输出无法归因；MVP
  一条条来，Anthropic `disable_parallel_tool_use:true` / OpenAI 不带
  `parallel_tool_calls`（默认 true 但提示词已约束）双保险。

### 6.4 步数 / 超时 / 停止语义

- `AiStreamState` 扩展 `{config_name, agent_mode: bool, tool_steps: u32}`；
  续发回合沿用同一 `ai_stop` 位与 `config_name`（在途校验口径
  workspace.rs:7868-7882 不变）；
- 步数上限耗尽：**折成可见失败**（封板 + error 尾注），绝不静默继续
  （LangChain max_iterations=15 即停的同语义；上限可配 1..=50）；
- 停止：一期 `stop_ai_stream`（workspace.rs:7902-7925）语义扩展——回路
  驱动器在每次续发前与每个工具执行前查 `ai_stop`；在途等待任务的
  update 闭包发现停止 → 活动卡标「已停止」、不回发、不续发；
  **封板时同步置卡**：stop_ai_stream 是 &mut self，封板分支直接把末条
  Assistant 的 Running 卡翻成 Stopped（不等 500ms tick）——堵住「停止
  后立刻发新消息，重建 wire 时旧卡还 Running→兜底文案、下轮又变
  Stopped 文案」的漂移窗口（§6.2 兜底文案与 Stopped 同串为第二道保险）。
  已写入
  PTY 的字节不可撤回（活动卡如实保留 Running→Stopped 的轨迹）；
  **前置修正**：该函数的空回合 pop 判定（workspace.rs:7909-7915）必须
  补「活动卡非空不 pop」（§6.2 三处之三）——否则纯工具回合被删、审计
  轨迹丢失、等待任务失去可标的卡，本条承诺落空。

### 6.5 活动卡渲染（message_card 扩展）

- 位置：助手卡思考段之后、正文之前（视觉母版：思考段区块
  ai_assistant_ui.rs:608-618 + 命令卡状态行 722-751）；
- 每条一行块：`⟳ run_command · zsh` / `✓ run_command · zsh` / `✗ …
  （已超时）` + 命令文本等宽单行截断 + `output_excerpt` 灰字小号 ≤3 行
  （完整结果 `result_text` 不进 UI，仅回发投影，§6.2）；
- 状态文案：执行中（Running；细分「正在等待输出…」「等待确认弹窗…」
  两种在途子态，§6.6 单槽互斥）/ 完成 / 失败 / 已拒绝（用户在确认弹窗
  拒绝）/ 已停止 / 已忽略（代理模式未开启）/ 已达步数上限（未执行）；
- 简化承诺（硬要求 5）：执行中只显示状态与命令，输出摘要在定态后回填
  ——不需要流式期逐字节渲染工具参数。

### 6.6 确认弹窗复用与扩展

工具确认与围栏命令卡确认共用 `ai_cmd_confirm` 状态与 danger 弹窗：
`AiCmdConfirm` 加 `source: AiConfirmSource { FenceCard, ToolCall { call_id
} }` 与 `deny_reason: Option<String>`（**独立字段**，不与目标失效的
`error` 混用——两者语义与出现时机不同）；确认执行后的回写分流：FenceCard
走现有 `executed_on` 回写（workspace.rs:7777-7789 不变），ToolCall 不回写
卡、改由回路驱动器收结果。弹窗内目标改选/失配红字/警示行/Esc 专用
（模态内不绑 Enter，workspace.rs 模态按键口径）全部照旧。

**单槽互斥（双向防御）**：`ai_cmd_confirm` 是 `Option` 单槽
（workspace.rs:1935），回路与用户可能竞争写入——

- 回路 → 用户：回路为 NeedsConfirm 工具落弹窗前先查槽位；被占用（用户
  正打开围栏卡确认）→ 活动卡保持 Running + 状态文案「等待确认弹窗…」，
  回路沿用 500ms tick 节奏在槽空闲后再落弹窗，**绝不覆盖既有确认态**
  （现状 `begin_ai_cmd_confirm` workspace.rs:7704 是直接赋值覆盖，一期
  模态遮挡下不可达，二期有异步回路后必须防）；
- 用户 → 回路：`begin_ai_cmd_confirm` 首击加防御——槽被占用时直接
  return（一期模态遮挡下该分支不可达，纯防御；省 toast——弹窗正开着，
  用户点得到命令卡说明遮罩已撤，回落到「先处理手头弹窗」直觉）；
- 回路等待确认期间收到停止 → 活动卡标「已停止」、槽清空、不执行
  （§6.4 停止语义覆盖所有等待点）。

**弹窗内红字渲染层次（固定顺序，不堆两行红字）**：

1. 固定警示行「命令将在目标会话中立即执行，无法撤回。」
   （ai_assistant_ui.rs:976-981，恒显）；
2. 黑名单命中原因行（新增，仅 `deny_reason` 有值时）：danger 色单行
   「命中高危命令保护：{原因}」，插在警示行与目标失效错误行之间；
3. `dialog_error_line` 就地错误行（ai_assistant_ui.rs:982-984，仅目标
   失效等场景）。

执行/仅填入钮的 disabled 条件不变（目标失效，ai_assistant_ui.rs:991/999）
——黑名单命中不禁用按钮（用户确认后允许执行，这正是强制确认而非拒绝的
语义）。

## 7. 纵向切片（4 步，每步独立 cargo check 可过）

### 步骤 1：模型列表拉取（协议层 + 设置弹窗）

- laterterm-ai：`models_url` / `AiModelInfo` / `parse_models_response`
  （宽容三档 fixture）/ `fetch_models_sync`（复用 build_agent +
  request_headers + 双分类 + read_error_body）/ `spawn_models_fetch` +
  单测（含 401 分类、Unknown 拒绝）；
- app：`ai_model_candidates`/`ai_models_fetching`/`ai_model_dropdown_open`
  三状态 + `ai_edit_modal` 拉取钮（Unknown 不渲染）+ Key 三段取舍后台
  收敛 + anchored 下拉浮层（照 workflow_reference_dropdown 整套）+
  点选回填「默认模型」+ dismiss/cancel 清态；
- workspace_tests：候选回填/Unknown 不出钮/点选写回字段。
- 验证：`cargo test -p laterterm-ai && cargo check -p laterterm-app &&
  cargo test --workspace --lib --bins`

### 步骤 2：协议层 ToolCall IR（纯 laterterm-ai，零 GPUI）

- `ChatRole::Tool` + ChatMessage 扩展 + ToolDefinition/ToolCallRequest；
- 请求侧：两协议请求体 struct 加 tools/tool_choice（skip-if-empty）、
  `spawn_chat_turn`、`spawn_chat_stream` 转发保持签名；
- Anthropic 组块纯函数 `anthropic_wire_messages`（分流门 + tool_use/
  tool_result 块 + is_error）；OpenAI 线形直译（tool 消息组装 struct
  `{role:"tool", tool_call_id, content}` **无 is_error 字段、恒省略**，
  §3.1——严格端点拒协议外字段）；
- 解析侧：ChatDelta 三工具字段、parse_openai_delta 读 tool_calls chunk、
  parse_anthropic_delta 捕获 content_block_start/stop（改 Skip 现行为）、
  run_chat_stream 聚合器 + Done{tool_calls}；
- **回归门（口径精确）**：请求构造与请求线断言单测**零改动**通过
  （wire 形状不变活证明，§3.2）；`Done` 的三处全列构造点
  （lib.rs:1398-1404/1447-1454、workspace_tests.rs:70-73）机械补
  `tool_calls: Vec::new()`（E0063，一行/处，§3.1）；新增双协议工具流
  端到端（serve_once fixture）。
- 验证：`cargo test -p laterterm-ai`

### 步骤 3：工具执行器与安全闸（纯 app/config，不接回路）

- laterterm-config：`[ai_tools]` 节（四字段 serde default + validate +
  sanitize + legacy 兜底单测）；
- app：`classify_tool_command` + 内置黑名单正则清单 + deny_patterns
  载入剔除坏正则；`tool_send_to_pane`（不抢焦点）+ 静默轮询等待任务 +
  截取/钳制/备用屏口径；工具定义常量（三份 JSON Schema）；
- workspace_tests：黑名单三分（内置命中/追加命中/放行）、单行约束、
  配置节 default 往返。
- 验证：`cargo test -p laterterm-config --lib && cargo check -p
  laterterm-app && cargo test --workspace --lib --bins`

### 步骤 4：代理模式回路 + 活动卡 UI + 开关

- `AiStreamState`/`AiToolActivity`（含 `arguments_json`/`result_text`/
  `result_error`/`output_excerpt` 字段组）/`AiMessage::Assistant.tool_calls`
  扩展 + 空回合判定**三处**
  修正（build_request_messages 跳过、Done 臂「响应为空」、**stop_ai_stream
  空回合 pop**——活动卡非空不 pop，§6.2）+ `build_request_messages`
  双侧投影（assistant=arguments_json 原文、Tool=终态全覆盖配对，
  merge_same_role 加 tool_calls 非空跳过合并防御）；
- `apply_ai_events` 的 `Done{tool_calls}` 臂：落账 activities → 顺序执行
  → 定态回写 → 重建 wire 续发回合；步数上限/停止/非代理忽略防线；确认
  单槽互斥（回路等待槽空闲，§6.6）；
- 面板「代理模式」开关（config_chip_row + persist 快照回滚失败 toast）+
  活动卡渲染 + 确认弹窗 `source`/`deny_reason` 扩展与红字层次 + 系统提示
  模式化；
- roadmap.md 措辞修正（§0）；
- workspace_tests：回路编排（纯函数层：步数熔断、**投影配对不变量**
  ——七种终态每卡恰一条 Tool 消息、is_error 按投影表、assistant 侧
  arguments_json 原文投影、重发回放一致性、三处空回合判定各一测、
  停止保留活动卡定态）、开关持久化与落盘失败回滚。
- 验证：`cargo check -p laterterm-app && cargo test --workspace --lib
  --bins`

## 8. 明确不做（后续里程碑）

- /models 分页翻页 UI（limit 一次拉 + 200 条截断已覆盖现实规模）；
- 工具白名单自动放行（Warp allowlist「命中即自动执行」的教训：白名单是
  信任声明，MVP 一档 + 黑名单足够，白名单待有敏感信息打码后再评估）；
- 并行工具执行、工具调用流式参数实时渲染（活动卡简化承诺已覆盖）；
- 同命令连续失败熔断、花费预算上限（Open Interpreter max_budget 同类，
  步数上限已兜底 MVP）；scrollback 全量读取、备用屏交互式命令支持；
- 代理模式的会话级临时覆盖（开关即持久化，MVP 不做「仅本回合」）。

## 9. 修订记录

- v1（2026-12-22）：初稿。锚点核实范围：laterterm-ai/src/lib.rs 全文、
  laterterm-config/src/ai.rs 全文、ai_assistant_ui.rs 全文、workspace.rs
  AI 链路（1892-1938/5967-5991/6280-6359/6960-7139/7308-8020/10605-10612/
  13520-13545/14894-15128/15716 起）、termview view.rs
  （2743-2750/2960-3003）、flow.rs:134、history_ui.rs:41、roadmap.md:14。
- v2（2026-12-22）：按设计评审修订——
  R1：§3.1/§3.2/步骤 2 回归门口径改述——`Done` 加字段使三处全列构造点
  （lib.rs:1398-1404/1447-1454、workspace_tests.rs:70-73）必然 E0063，
  「零改动」改为「请求构造/请求线断言零改动 + 三处构造点机械补
  `tool_calls: Vec::new()`」，并补不选独立事件变体的理由；进程内事件
  类型与 wire 形状两口径分开陈述；
  R2：§6.2 空回合判定由两处补齐为**三处**——新增 `stop_ai_stream`
  空回合 pop（workspace.rs:7909-7915，`..` 通配忽略活动卡会删掉纯工具
  回合、丢失审计轨迹），判定补「活动卡非空不 pop」；§6.2 措辞由
  「避免动…六处」改为「三处需动、其余不动」；
  R3：§6.2/§6.3 完整输出通路写死——`AiToolActivity` 拆
  `output_full`（24k 钳制、回发投影源、会话内存态不落盘）与
  `output_excerpt`（UI 摘要、永不进 wire）；续发回合 = 重建
  build_request_messages（output_full 投影），全量重发下同一 call_id
  回放内容恒一致；§1 表「输出钳制」行同步；
  S1：§4.3 新增「已知绕过面」（env/command sudo、bash -c 包裹、
  curl -o && sh、find -delete/unlink/shred/mv →/dev/null）与纵深防御
  定位声明；
  S2：§6.6 新增确认弹窗单槽互斥（回路等待槽空闲 + begin 首击防覆盖
  双向防御；现 7704 直接覆盖的行为核实入档）；
  S3：§6.1 代理开关落盘失败口径（persist_settings workspace.rs:5914
  返回 Result；快照回滚 + toast，change_ai_setting 7237-7257 同款）；
  S4：§6.6 弹窗红字三行渲染层次固定（警示行 → 黑名单原因行 → error
  行；deny_reason 独立字段不复用 error；黑名单命中不禁用执行钮）；
  S5：步骤 4 修改清单同步（三处空回合判定、output_full 投影与回放
  一致性测试、开关失败回滚测试）。
- v3（2026-12-22）：按二轮评审修订——
  R4：§6.2 投影规则改为**终态全覆盖配对**——废除「跳过 Denied」过滤
  （被拒 tool_use 无响应违反 tool_use↔tool_result 配对契约：OpenAI 缺
  tool 响应 400、Anthropic 要求 tool_result 紧随，续发与 R2 后的
  Stopped 卡重发都会请求失败）；每个终态卡恰产出一条配对 Tool 消息
  （Done→false / Failed/超时→true / Denied→拒绝说明→true /
  Stopped→「用户已停止，未获结果」→true，文案常量集中一处；Running
  防御兜底按 Stopped 同口径）；§3.1 ChatMessage Tool 侧加 `is_error`
  （false 时省略，OpenAI 线形不受影响；Anthropic 映射
  tool_result.is_error，§3.3 承诺自此有承载位）；§6.3/§1 表同步；
  R5：§6.2 AiToolActivity 补 `arguments_json`（落账时存入 Done.tool_calls
  携带的已验证原文）——assistant 侧 tool_use 投影只认它，summary 是
  展示文本反推参数会静默改写模型调用记录；落账点/§6.3 流程图/步骤 4
  同步；
  S6：merge_same_role（ai_assistant_ui.rs:245-254）加「任一侧 tool_calls
  非空跳过合并」防御（合并只拼 content 会丢 tool_calls 致配对断裂；
  当前不可达，一行成本）；
  S7：§6.2 result_text 内存上界论证（max_steps 钳 50 × 24k ≈ 单回合
  1.2M 字符，随回合线性增长、切换配置释放）并声明**不修剪**（修剪重
  新引入同 call_id 回放不一致）；
  S8：终态定案文案表定死（§6.2 投影表含各终态 content），防实现口径
  漂移；v2 的 output_full 更名扩义为 result_text（历史记录保留原名）；
  R6：补两个终态变体闭合配对缺口——步数上限终止路径改为落账
  activities(Overflow) 再封板（否则 assistant 带 tool_calls 却无配对卡，
  同 blocker 1 同型断裂）；非代理「已忽略」路径的 Ignored 卡纳入投影表
  （「代理模式未开启，该调用已忽略」，is_error=true）；状态枚举扩为
  Running|Done|Failed|Denied|Stopped|Ignored|Overflow，投影规则保持
  「每个非 Running 卡恰一条配对消息」单一机械不变量。
- v4（2026-12-22）：按三轮评审修订——
  R7：is_error 的 OpenAI 线形承载修正——v3 的 skip-when-false 意味着
  is_error=true 时双协议 tool 消息都会序列化该字段，OpenAI 协议的 tool
  消息没有它（Azure OpenAI 等严格端点拒未知参数；失败语义本就由 content
  承载），六种 is_error=true 终态在 OpenAI 端点的每次续发/重发都会携带
  协议外字段、与 §3.2 字节级纪律自相矛盾。修法：ChatMessage 明确定位为
  **内存 IR 不直接上 wire**（§3.1 去掉误导性的 serde 属性），OpenAI 组装
  为独立线形 struct `{role:"tool", tool_call_id, content}`——is_error
  **无条件省略**；Anthropic 映射 tool_result.is_error（§3.3 分流组装
  先例）；§3.1/§3.2/§6.2/步骤 2 口径同步写死「OpenAI 恒省略」；
  S9：停止后 500ms 窗口的 Running 卡文案漂移——stop_ai_stream 封板时
  **同步**把末条 Assistant 的 Running 卡置 Stopped（&mut self 直接改卡，
  §6.2 三处之三与 §6.4 同步）；投影兜底文案改取 Stopped 定案常量同一串
  （原「工具未完成，未获结果」弃用），兜底路径退化纯防御且同 call_id
  投影恒同串。
- v5（2026-12-22）：按三轮设计复审修订——
  S10：§4.3 黑名单词元锚点由 `^\s*` 加固为 `(?:^|[;|&])\s*`——原稿对
  `;`/`&&`/`||` 链式逃逸（`echo ok; sudo rm -rf /`、
  `cd /tmp && mkfs.ext4 /dev/sdb1`）全部落空，属复审「本轮最实质」缺口；
  已知绕过面清单同步补「命令替换 $(…)/反引号」一类，并注明引号内分隔符
  的误命中方向安全；
  S11：§5 安全表补「已接受的边界变更」定案行——代理模式自动截取
  visible_text 回发相对一期硬边界 3 的放宽与补偿控制（复审出入 4，此前
  分散披露、无定案行）；
  S12：§4.2 补工具命令长度上限（8 192 字符，复审小注：附加块 24k 钳制
  不覆盖工具命令）。
