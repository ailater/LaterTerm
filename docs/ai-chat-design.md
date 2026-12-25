# LaterTerm AI 助手设计（dbx 风格侧栏）

> 定稿 2026-12-21。定位：Chat2DB/数据库客户端式**侧栏顾问**——AI 只建议、
> 终端控制权始终在人。架构分层与选型理由见 [architecture.md](architecture.md)，
> 里程碑口径见 [roadmap.md](roadmap.md)。本文所有代码锚点均为设计期逐文件核实
> （只读勘察，行号以当次工作区为准）。

## 0. 与 roadmap「明确不做」的口径修正

`docs/roadmap.md` 愿景节现行写着「不做 AI 助手内嵌（Warp 路线）——AI 属于
ZCode/编辑器层」。**本设计不违背该条的本意，但要求同步改写措辞**：

- 该条拒绝的是 **Warp 路线**：AI-first、命令自动执行、终端控制权旁落；
- 本设计是 **dbx 路线**：侧栏问答 + 命令逐条人工确认 + 终端内容外发逐次
  显式附加，控制权归属不变。

结论：按本设计落地时，需把 roadmap「明确不做」条目改为
「不做 AI 自动执行（Warp 路线）——AI 助手仅作侧栏顾问，命令逐条确认」。
该改动随切片第 1 步一并提交，不单开 PR。

## 1. 结论速览

| 决策点 | 结论 | 一句话理由 |
| --- | --- | --- |
| HTTP 栈 | **ureq 3.5.1（已有直接依赖）+ 专用线程** | 仓库已明文记录选型理由（update_check.rs:9-19）；gpui http 通道核实为不可用（见 §4.1） |
| SSE 解析 | 手写逐行 `data:` 解析（~60 行，双协议共用） | 对齐 Zed anthropic crate；不引 eventsource-stream |
| AI 配置 | `settings.toml` `[[ai]]` 多条目；API Key 只进密钥环 `ai/{名称}` | 与 totp/servers/triggers 同模式（laterterm-config 现行惯例） |
| 聊天入口 | 右面板第 6 页签「AI 助手」 | RightPanelTab 加变体，docked/悬浮两形态自动共享 |
| 上下文 | 用户**主动**附加：当前终端可见区 / 指定会话 | 硬边界：终端内容外发必须逐次显式同意 |
| 输出回流 MVP | **用户手动「把终端输出作为上下文」**，不做自动截取 | 取舍见 §6（安全边界 + 时序模糊 + 机制复用） |
| 命令执行 | 围栏命令卡 → danger 确认弹窗（完整命令 + 目标会话）→ 写 PTY | 逐条确认、无批执行、无自动执行 |
| 聊天落盘 / 导入导出 | 不做，列后续里程碑 | 本切片闭环 1-3 硬要求即可 |

## 2. 总体架构与数据流

```
┌─ laterterm-config ──────────────┐   ┌─ laterterm-secrets ─────────────┐
│ ai.rs: AiConfig / AiProvider    │   │ ai_account(name) -> "ai/{name}" │
│ Settings.ai: Vec<AiConfig>      │   │ (复用 namespaced_account 校验)   │
│ upsert_ai / remove_ai / 清洗     │   └───────────────┬─────────────────┘
└───────────────┬─────────────────┘                   │ 密钥只经此处取
                │ 元数据（无凭据）                      │
┌─ laterterm-ai（新 crate，纯函数+线程）┬──────────────┴──────────────┐
│ 请求体/头构造（openai-compatible /    │  spawn_chat_stream():        │
│ anthropic 双协议）                    │  专用线程: ureq POST →        │
│ SSE 逐行解析 → ChatDelta 统一事件     │  BufReader::lines → flume tx │
└───────────────┬─────────────────────┴──────────────────────────────┘
                │ flume<AiStreamEvent>（Delta/Done/Failed）
┌─ laterterm-app ──┴──────────────────────────────────────────────────┐
│ 设置面板「AI」分区（CRUD+密钥环写入，照 trigger/save_totp 链路）        │
│ 右面板「AI 助手」页签（workspace/ai_assistant_ui.rs，照 history_ui）   │
│ flume 泵（非阻塞排空，watch_config_files 同款）→ 流式回填 → cx.notify │
│ 命令卡 → danger 确认弹窗 → send_command_to_pane / paste_to_pane      │
│ 上下文附加 ← TerminalView::visible_text()（新增 pub fn，view.rs）    │
└─────────────────────────────────────────────────────────────────────┘
```

新增代码分三处：`laterterm-config::ai`（持久化模型）、`laterterm-ai`
（协议客户端，纯 std+serde+ureq+flume，零 GPUI 依赖，单测快）、
`laterterm-app` 两个 UI 面（设置分区 + 聊天页签）。不新增任何第三方依赖。

## 3. 数据模型

### 3.1 settings.toml `[[ai]]` 节（laterterm-config/src/ai.rs，新建）

```toml
[[ai]]
name = "主力"                          # 唯一键（upsert/remove/密钥环账户都按名）
provider = "openai-compatible"         # "openai-compatible" | "anthropic"
endpoint = "https://api.openai.com/v1" # 空 = 按 provider 取默认（见 3.2 常量）
model = "gpt-4o-mini"                  # 默认模型
context_window = 128000                # 0 = 未知；仅用于软告警与后续截断策略
max_output_tokens = 4096               # 请求体 max_tokens / max_completion_tokens
proxy = ""                             # 空 = 直连（不读环境变量，预测性优先）
custom_headers = [["X-Team-Route", "cn-north"]]  # 保留头名在 validate() 拒绝
enabled = true                         # 停用保留原文（同 TriggerRule.enabled）
```

条目结构照 `TriggerRule`（triggers.rs:45-88）写：`#[serde(default)]` +
`name` 唯一键 + `validate()` + 限长常量（名称 80 字符对齐
`MAX_NAME_CHARS` triggers.rs:14，endpoint 2048 字节、model 200、
custom_headers ≤16 条）。`Settings` 加 `#[serde(default)] pub ai:
Vec<ai::AiConfig>`（lib.rs:49-94 与 totp/servers 同位；模块声明与
re-export 照 lib.rs:13-41 现行区段）。

**provider 枚举**：`AiProvider::{OpenAiCompatible, Anthropic}`，未知值
兜底变体 `#[serde(other)]` 且物理排末位——先例 `CursorStyle`
（lib.rs:217-231，注释明言 serde 要求 other 排末位）与 `TriggerAction`
（triggers.rs:23-32）。兜底渲染为「未知提供商」，可删除不可启用。

**默认端点常量**：`OpenAiCompatible → https://api.openai.com/v1`、
`Anthropic → https://api.anthropic.com`。Anthropic 请求拼
`{base}/v1/messages`，OpenAI 兼容端点按用户填的完整 base 拼
`/chat/completions`（中转站惯例是给到 `/v1` 这一级）。

**配套 API**（全部照现行同款函数写）：
- `upsert_ai` / `remove_ai`：照 `upsert_trigger`/`remove_trigger`
  （lib.rs:479-497）；
- `sanitize_ai()`：载入期 trim 名称、钳制 `context_window`/`max_output_tokens`
  上限（各 ≤ 2_000_000）、丢弃空名条目——照 `sanitize_totp` 的
  `retain_mut` 口径（lib.rs:526-536），在 `Settings::load`（lib.rs:647-673）
  里与其他 sanitize 同列追加；
- 默认值迁移：零脚本，字段级 `#[serde(default)]` 兜底（设计注记
  lib.rs:5-7），无一次性迁移标记需求。

**WebDAV 同步**：`[[ai]]` 是无凭据元数据列表，随 settings.toml 整体同步
（sync.rs 把列表整体视为一个值），`LOCAL_ONLY_PATHS` 无需改动。代理地址
按用户网络环境可各机自改，不做特判（注释注明）。

### 3.2 密钥环（laterterm-secrets）

- 新增 `pub fn ai_account(name: &str) -> Result<String>` =
  `namespaced_account("ai", name)`（lib.rs:97-106 现行校验：trim、拒空、
  拒 `/`、拒控制字符），与 `totp_account`（lib.rs:76-78）同款；
- 存储键：service 固定 `laterterm`（KeyringStore，lib.rs:25-34），account
  为 `ai/{配置名}`。生产后端仍走现行链路（app 侧状态目录 secrets.json，
  不可得兜底系统密钥环）；
- **必须**把 ai 条目追加进 `all_secret_accounts`（workspace.rs:844-863）：
  该清单注释明言「切后端必须整体搬迁」，新密钥类不入清单 = 未来迁移丢密钥；
- 调用方形态照 `save_totp`（workspace.rs:6774-6880）：密钥读写全部丢
  `cx.background_executor().spawn`，密钥环调用包 `run_secret_op`
  （5 秒超时防 DBus 卡 UI，workspace.rs:17201-17216）；
- 生命周期联动：改名 = 旧账户取密钥写新账户再删旧（save_totp
  6827-6843 同款）；删除配置 = 联动删密钥（`delete_server_secrets`
  先例 server_connection.rs:840）；编辑弹窗密钥框**留空 = 保持现有密钥**
  （TOTP 先例 workspace.rs:6804-6843：空 + 有 original → 不动密钥环）。

### 3.3 运行时状态（WorkspaceView 新字段，全部内存态、不落盘）

```rust
ai_active_config: Option<String>,        // 选中配置名；None = 首个 enabled
ai_messages: Vec<AiMessage>,             // 会话（本里程碑不持久化）
ai_attachments: Vec<AiContextBlock>,     // 待发送上下文块（发送后清空）
ai_streaming: Option<AiStreamState>,     // 在途回合 { config, started_at }
ai_events: Option<flume::Receiver<AiStreamEvent>>,  // 流事件通道接收端
ai_stop: Arc<AtomicBool>,                // 停止标志（读线程逐行检查）
ai_cmd_confirm: Option<AiCmdConfirm>,    // 命令确认弹窗 { command, pane_id }
ai_delete_confirm: Option<String>,       // 配置删除二次确认（command_delete_confirm 同款）
ai_error: Option<String>,                // 配置卡错误行（dialog_error_line）
ai_dialog/ai_fields/ai_field_subscriptions,  // 编辑弹窗三件套（trigger 先例 1816-1818）
```

`AiMessage::{User{text, attachments}, Assistant{text, thinking, error,
commands}}`；`AiContextBlock::TerminalOutput{pane_id, pane_title, text}`。
**pane_id 必存**（`PaneId`，workspace.rs:99 的 u64 newtype，可 Copy）：
窗格标题是动态值且可重复（auto_title 取焦点窗格标题，workspace.rs:
1613-1618；分屏同 shell 同名），§5.4 确认弹窗默认目标与 §6 回流抓取
一律按 `pane_id` 回指，`pane_title` 仅作展示。命令卡确认执行后同样
携带其目标 `pane_id`（供回流钮定位窗格）。切换配置 = 清空
`ai_messages` 并 toast 告知「已切换配置，开始新会话」（不做跨配置续聊：
上下文语义随模型漂移，得不偿失）。

## 4. 协议客户端（laterterm-ai crate）

### 4.1 HTTP 栈选型：ureq 3.5.1 + 专用线程（备选不采纳理由入档）

**本仓库已有书面决策**：`update_check.rs:9-19` 模块头明文记录「为什么用
ureq 3 + rustls（不用 gpui 内置 http 通道）」。本次设计期复核其依据：

1. `cx.http_client()` 默认 `NullHttpClient`，main.rs 未接线
   `with_http_client`（update_check.rs:11-12）；
2. crates.io `gpui_http_client` 0.2.2 **不构造真实客户端**——本次解开
   registry 源包核实：`HttpClientWithProxy::new(client: Arc<dyn
   HttpClient>, …)` 只是包装器（gpui_http_client-0.2.2/src/
   http_client.rs:126-133），要真客户端必须自己写 zed-reqwest 的
   tokio→gpui 桥（照 Zed reqwest_client.rs 约 100 行）；
3. ureq 3.5.1 已是 app 直接依赖（app Cargo.toml：
   `ureq = { version = "3", default-features = false, features = ["rustls"] }`），
   流式读取能力核实：`Body::into_reader() -> BodyReader<'static>`
   （ureq-3.5.1/src/body/mod.rs:260，`impl Read`）；
4. 阻塞 IO 走专用线程在本仓库是既有惯例：laterterm-ssh 网络线程
   （laterterm-ssh/src/lib.rs:559-576：`std::thread::Builder` +
   通道与 UI 解耦）、quake portal worker。流事件经 flume 泵回主线程
   的非阻塞排空范式现成（watch_config_files，workspace.rs:5507-5515）。

**备选 zed-reqwest**（0.12.15-zed 已在 Cargo.lock，声明同版本零新增
编译）：优点是 `abort_handle` 取消利落；代价是要引入 tokio 桥代码、
与仓库「同步 API 免 async runtime」的既定方向相悖。**不采纳，列为
未来若需高并发请求池时的演进项**。

**明确不引**：eventsource-stream（0.2.3 停更 2022、拖 nom 7）、
async-openai（OpenAI 形状专用且重、Anthropic 只能走兼容端点丢能力）、
anthropic 官方 crate（beta、aws-lc-rs/opentelemetry 大树、强绑 tokio）。

### 4.2 双协议请求构造

| | OpenAI 兼容 | Anthropic |
| --- | --- | --- |
| 路径 | `{endpoint}/chat/completions` | `{endpoint}/v1/messages` |
| 鉴权头 | `Authorization: Bearer <KEY>` | `x-api-key: <KEY>` + `anthropic-version: 2023-06-01`（固定值） |
| system | 消息角色 | 顶层 `system` 字段（非消息） |
| 输出上限 | `max_tokens`（第三方兼容端点普遍只认它；官方新名 `max_completion_tokens` 不双发，按 provider 定死） | `max_tokens` 必填 |
| SSE 终止 | `data: [DONE]` | 无哨兵，`message_stop`；**两协议统一兼容 `data: [DONE]`**——对 Anthropic 侧是防御性行为（网关转发会追加哨兵；出处为 ask 选型材料所引 Zed anthropic.rs:815-822，本地 registry 无该源包本次未核实，防御本身不依赖该引证成立） |
| 请求体 | serde 序列化为字节后 `.send(bytes)` + 手工 `content-type: application/json`。**不可调 `send_json`**：它在 `#[cfg(feature = "json")]` 内（ureq request.rs:651），workspace 声明 `default-features = false, features = ["rustls"]` 不含此 feature；`AsSendBody` 对 `&[u8]`/`Vec<u8>`/`&str`/`String` 均已实现（send_body.rs:293-325） | 同左 |
| 增量 | `choices[0].delta.content`；`delta.reasoning_content`（DeepSeek/Kimi 思考段） | `content_block_delta.delta`：`text_delta.text` / `thinking_delta.thinking` |
| usage | 仅 `stream_options:{include_usage:true}` 时最后 chunk 携带 | `message_delta.usage` |
| 错误体 | `{"error":{"message","type","code"}}` | `{"type":"error","error":{"type","message"}}`；429 读 retry-after |

自定义头在请求构造处逐条 `.header(k, v)`；**保留头名**（`authorization`、
`x-api-key`、`anthropic-version`、`anthropic-beta`、`content-type`、
`host`、`content-length`，大小写不敏感）在 `AiConfig::validate()` 拒绝
——Zed `RESERVED_HEADER_NAMES` 同思路，防用户头覆盖鉴权头。

### 4.3 SSE 手写解析（~60 行，双协议共用一个行循环）

```
BufReader::new(body.into_reader()).lines()
  → 跳过空行/`:`注释行
  → strip_prefix("data: ")（兼容 "data:"）
  → "[DONE]" → 终止（两协议都接受）
  → serde_json::from_str → 协议 mapper → ChatDelta{text, thinking, stop_reason, usage}
```

解析为纯函数（`fn parse_line(protocol, line) -> Result<Option<ChatDelta>>`），
fixture 行序列直接单测，零网络依赖。

### 4.4 线程与取消模型

- 每回合 `spawn` 一条专属线程（形态同 `run_secret_op` 但长生命周期）。
  Agent 按 `AiConfig` 构建，旋钮清单（后三项为评审补充）：
  - `timeout_connect(10s)` + `timeout_recv_response(60s)`：后者语义 =
    「响应头接收（含首字节等待）总时长，**头部到达即停用**，正文读取
    不在其覆盖内」（config.rs:896-910）——恰是流式所需；
  - **不设 `timeout_global`**（流式不能全局封顶；默认即 None，
    config.rs:755-761）；
  - **`.http_status_as_error(false)`**：默认 true 时非 2xx 一律折成
    `Err(Error::StatusCode(u16))`（Default 块 config.rs:1068；
    error.rs:14）——只带状态码，**响应头与体全被吞**，retry-after 头和
    error body 拿不到，§4.5 的分类无从做起。必须关掉改走
    `Ok(Response)` 按 `status()` 自行分类（builder config.rs:520-524）；
    本仓库同款先例 update_check.rs:118；
  - `proxy`：非空 → `Proxy::new(url)`（**fallible**，签名
    `Result<Self, Error>`，proxy.rs:159）——保存配置时先试解析，失败
    拒存（弹窗报错）；运行期解析失败 → `Failed` 事件拒绝请求，
    **绝不静默直连**（静默直连会让本应走代理的流量直连外发）。
    空 → **显式 `.proxy(None)`**：`Config::default` 的 proxy 是
    `Proxy::try_from_env()`（config.rs Default 块），不显式置 None 会
    读到环境变量代理，违背「空 = 直连」承诺。HTTP 代理无 feature 门
    （ureq lib.rs:588）；SOCKS 需加 `socks-proxy` feature，v1 不做。
- 事件通道 `flume::unbounded<AiStreamEvent>`：
  `Delta{text}/{Thinking{}}/Done{stop_reason, usage}/Failed{message}`；
- **取消**：`Arc<AtomicBool>`，UI「停止」钮置位，读线程逐行检查后退出；
  UI 侧立即封板回合。已知边界如实入档：阻塞在 `read()` 的线程无法强杀，
  滞留至连接关闭（服务端流结束或 TCP 层超时）；`BodyReader` 无逐读超时
  旋钮（body/mod.rs:784 起无 timeout 字段，源码核实）；单回合最多滞留
  一条线程且 UI 已不消费其输出，可接受；
- **并发上限**：同时仅 1 条在途请求（streaming 时发送钮变「停止」），
  不做请求队列——聊天场景排队毫无价值；
- 请求仅在用户点击发送时发起，**无后台轮询、无预取**（update_check.rs:4-7
  「静默外连对用户是黑盒行为」是本仓库既有价值口径）。

### 4.5 错误语义（绝不把失败翻译成成功）

错误有两个来源，`http_status_as_error(false)`（§4.4）之后形状分明：
网络层失败（连接/超时/DNS/代理解析失败）走 `Err(Error)`；HTTP 状态
错误走 `Ok(Response)` 的 `status()`——此时响应头与体可读，retry-after
与 error body 分类才有据。分类对齐 update_check.rs:21-28 口径：
401/403 →「鉴权失败：请检查 API Key」（**不回显 Key 任何片段**）；
404 →「端点或模型不存在」；429 → 读 retry-after 头给「限流：请 N 秒
后重试」；5xx →「服务暂不可用」；`Err(Error)`/代理解析失败 →「请求
未发出：{原因}」；流中途断 → 已收部分照常显示 + 尾部灰色「（流中断：
原因）」。错误就地渲染在聊天流内该回合的气泡上（红边卡），不弹 toast
抢焦点。

## 5. UI 设计

### 5.1 设置面板「AI」分区（settings_ui.rs）

- `SettingsSection` 加 `Ai` 变体，插位 `Servers` 之后：两份 `ALL` 数组
  （macOS 10 项 / 非 macOS 9 项，settings_ui.rs:95-120）都要插；
  `label()`（"AI"）/`anchor_title()`（"AI 助手"）/`debug_key()`（"ai"）
  三个**无通配 match**（settings_ui.rs:123-168）漏一臂即编译失败；
  `settings_content`（settings_ui.rs:433-491）加一臂——臂在 for 循环内
  产出，「滚动容器直接子元素数 == ALL.len()」硬约束自动满足；
- 内容照 **trigger_card 链路**（settings_ui.rs:1312-1432）：配置卡
  （标题 +「新增配置」钮）→ 每条目一行（名称、provider/模型摘要、启用
  switch、编辑钮、删除图标钮；行内钮一律 `setting_button_keyed` 传行
  唯一 id 防 A6 按压态串扰，settings_ui.rs:2811）→ 空态 `sidebar_empty`
  → 卡级错误行 `dialog_error_line`；
- **编辑弹窗**照 trigger 全链（状态三件套 + begin/save/cancel +
  `modal_dialog` + `dialog_field_row` + `dialog_footer`）：
  - 名称 / Endpoint / 默认模型：`CommandTextField`；
  - 提供商：单选芯片二选一（`setting_button` 选中实心，先例
    cursor_style_controls settings_ui.rs:2659-2683）；
  - 上下文窗口 / 最大输出：`stepper_controls`（settings_ui.rs:2448-2489）；
  - 代理：单行文本，占位「http://host:port，留空直连」；保存期用
    `Proxy::new` 试解析，解析失败拒存（§4.4 失败语义的前置闸）；
  - 自定义头：多行文本域，每行 `名: 值`，validate 拒保留头名
    （v1 不做 k/v 行编辑器）；
  - API Key：`CommandTextField::masked()`（command_text_field.rs:126-129，
    掩码期禁复制/剪切 142-160），占位「留空保持现有密钥」；保存成功后
    `ai_fields.clear()` 明文即弃（WebDAV `webdav_fields.clear()` 同款
    卫生，workspace.rs:5035-5040）；
- **保存**照 `save_totp` 后台范式（§3.2）：validate → 密钥环 →
  `upsert_ai` → `persist_settings`（唯一落盘汇口，workspace.rs:5653-5668）
  → 失败回滚 settings 快照；
- **测试连接**：发一条 `max_output_tokens=16` 最小请求（双协议各一），
  结果 toast 同全站口径（`show_server_notice_toast`/`show_server_error_toast`，
  workspace.rs:4413-4420）；
- 面板改动不走 `change_setting`（只收 Appearance），照
  `change_reconnect_setting` 写 `change_ai_setting` 变体（stop_propagation
  → 改 → 等值早退 → persist → notify）。

### 5.2 右面板「AI 助手」页签（workspace/ai_assistant_ui.rs，新文件）

- `RightPanelTab` 加 `Assistant` 变体 + `label()` "AI 助手" + `ALL` 变
  6 项（workspace.rs:610-637）；`quick_panel` 的 `item_count`/`scroll_id`
  两个 match（workspace.rs:13227-13243）与面板 match（13246）补臂——
  非穷尽 match 编译器兜底，天然 checklist；页签条 listener 复位 AI 页
  确认态字段（13427-13437）；docked/悬浮两形态自动共享（13220 与
  quick_panel_overlay 13469 同源）；
- 独立子模块挂法照 history_ui.rs:1-32（`mod` 声明 + `super::` 复用
  sidebar_empty/sidebar_icon_button/panel_caption/setting_button_keyed
  等私有件）；
- 布局：顶部配置芯片行（enabled 条目单选，空配置 → `sidebar_empty`
  「先到 设置 → AI 助手 新建配置」）→ 消息列表（MVP 普通滚动 div，
  不上 uniform_list 虚拟化；History 先例留着给后续里程碑）→ 附加区
  （§5.3）→ 输入行（`CommandTextField` + 发送/停止钮）；
- 消息渲染：用户消息浅底卡；助手消息正文 + 思考段灰色小字
  （text/thinking 分开累积渲染，不做折叠交互）+ 流式尾「▍」；
  代码围栏 → **命令卡**（§5.4）；错误 → 红边卡就地显示；
- 流式泵：`cx.spawn` 循环 `try_recv` 非阻塞排空 + 批量 `cx.notify`
  （watch_config_files 泵同款，避免逐事件刷帧）；泵随通道断开退出。

### 5.3 上下文附加（硬要求 2）

- **termview 新增 `pub fn visible_text(&self) -> Option<String>`，挂
  `TerminalView`**（view.rs，与 `current_prompt_line_text` view.rs:2932
  同位同形态）——app 侧只持 `Entity<TerminalView>`，`state` 字段私有
  （view.rs:541），`TerminalState` 跨 crate 不可达，故不能照
  `snapshot_for_search`（`impl TerminalState`，terminal.rs:1209）直接
  暴露；实现内部仍用 `with_term` 锁内纯复制，行/列换算口径照其抄：
  `grid.screen_lines()` 行 × `grid.columns()` 列，行号
  `Line(row - display_offset)`（越界钳制，extract_url_span 同款换算
  terminal.rs:1254-1259），跳 `WIDE_CHAR_SPACER`、NUL 规范化空格；
  **备用屏返回 None**（vim/htop 无提示符语义，current_prompt_line_text
  先例 view.rs:2930-2937）。只取可见 viewport，不含 scrollback——
  防超长打爆 context_window；
- 附加入口两个：「+ 当前终端」（焦点窗格；备用屏/已退出 → toast 说明
  不可附加原因）与「+ 选择会话」（`panes` 平表列出：标题 + SSH 角标
  （`ssh_link.is_some()` 口径，workspace.rs:369-375）+ 仅 `Running`）；
- 附加块显示来源标题 + 字符数 + 移除钮；单块上限 24 000 字符（截断并
  标注「已截断」）；
- 发送时上下文块以明确分隔的引用段拼入 user content（双协议通用，
  不用任何特殊 API 特性），发送后附加区清空。

### 5.4 命令执行闭环（硬要求 3）

1. **提取**：系统提示要求「命令一律放独立 ``` 围栏块」，客户端按围栏
   切分渲染——每个围栏块 = 一张命令卡（等宽字体完整回显，不截断）。
   MVP 不用 function calling/tool use：零协议特化、双协议行为一致、
   用户看到的命令即模型输出的命令，无隐藏转换；
2. **确认**：点命令卡「执行…」→ `modal_dialog` danger 形态（骨架
   workspace.rs:14015）：完整命令回显 + **目标会话选择**（默认 =
   上下文附加来源窗格——按 `AiContextBlock.pane_id` 回指，非标题
   （标题动态可重复，§3.3）；无附加块时取焦点窗格；每项标题 + SSH
   角标 + Running 状态，非 Running 禁选）+ 红色警示行「命令将在目标
   会话中立即执行，无法撤回」（13769/13808 既有形态）+ 确认钮
   Primary；两段式确认状态字段（`ai_cmd_confirm`，
   `command_delete_confirm` 同款 5686-5690）；
3. **执行**：确认 → `send_command_to_pane(pane_id, cmd, true, window,
   cx)`（workspace.rs:5706-5730，签名含 `window: &mut Window` 供
   `focus_pane`；`TabStatus::Running` 门 + 末尾补 `\n` + 归还焦点）。
   「仅填入不执行」走 `paste_to_pane`（workspace.rs:4390-4395 →
   `paste_input`，view.rs:2022-2052 自带括号粘贴包裹与剥伪造结束
   标记——贴进 vim 等也安全；paste_to_pane 的 doc 注释陈旧称「仓库
   无括号粘贴实现」，与实现相悖，随步骤 6 顺手修正）；
4. **回流**：执行后命令卡出现「把终端输出作为上下文」钮（§6）。

安全不变量：一次弹窗只对应一条命令；无批执行、无队列、无自动重试、
无「总是允许」；页签切换复位确认态（13427-13437 既有机制）。

## 6. 输出回流 MVP 取舍（二选一，选「手动附加」）

| | A. 执行后自动截取可见区 | **B. 用户手动「把终端输出作为上下文」（选定）** |
| --- | --- | --- |
| 闭环速度 | 快（问→跑→看→改一气呵成） | 每轮多一次点击 |
| 合规 | **与硬边界冲突**：未经用户过目的屏幕内容（可能含打印出的 token/环境变量）被自动发往第三方 API | 外发内容 = 用户看过且主动点选的，边界干净 |
| 时序 | 模糊：命令可能仍在跑（top/构建），截到半截输出，模型基于错误上下文续答 | 用户在输出完成后点，所见即所发 |
| 机制 | 需新增一条独立数据通路 | **复用 §5.3 附加机制**（同一按钮、同一通路），MVP 少一条路径 |

落地：确认执行后，命令卡变为「把终端输出作为上下文」入口 → 点击按
命令卡携带的 `pane_id` 抓取目标窗格 `visible_text()` → 作为附加块挂到
输入框（可再编辑/删除）→ 点发送才真正外发。升级条件（后续评估）：若
引入本地敏感信息打码（history_ui.rs:41-45 的 `MASK_KEYWORD_ASSIGN`
正则先例可复用）+「每回合自动附加」开关（默认关），再评估 A 路线。

## 7. 安全边界（硬要求 5 逐条）

1. **密钥不入盘**：settings.toml 的 `[[ai]]` 无任何 Key 字段；Key 只写
   密钥环（`ai/{名称}`，service=laterterm），读写走 `run_secret_op`
   5 秒超时；`all_secret_accounts` 清单同步纳入；WebDAV 同步的
   settings.toml 因此天然无凭据。明文卫生：输入框 `.masked()`、掩码期
   禁复制/剪切、保存成功即 `ai_fields.clear()`；
2. **命令逐条确认，绝不自动执行**：确认弹窗完整回显命令 + 目标会话；
   一次弹窗一条命令；无批执行/自动重试/「总是允许」；确认态随页签切换
   复位；「仅填入」形态走括号粘贴，回车权在用户；
3. **终端内容外发需用户主动附加**：唯一的终端→AI 数据通路是用户点击
   附加（当前终端/选择会话）；无自动截取、无后台读取 shell 历史、无
   按键上报；备用屏不附加；
4. **代理与自定义请求头透传**：`proxy` 字段按配置构建 Agent——空 =
   **显式 `.proxy(None)`**（Config 默认会 `try_from_env()` 读环境变量，
   不显式置 None 就违背「空 = 直连」承诺，§4.4）；非空保存期校验、
   运行期解析失败拒绝请求，**绝不静默直连**（防本应走代理的流量绕过
   代理外发）；自定义头逐条 `.header()` 原样透传，保留头名（鉴权相关）
   validate 拒绝，防覆盖鉴权头；
5. **失败语义诚实**：错误按 §4.5 就地呈现，绝不把失败渲染成成功；
   错误信息不含 Key 片段；请求仅用户触发，无静默外连。

## 8. 纵向切片（6 步，每步独立 cargo check 可过）

### 步骤 1：AI 配置节与密钥账户

- laterterm-config/src/ai.rs：`AiConfig`/`AiProvider`（`#[serde(other)]`
  末位兜底）/限长常量/`validate()`/`Default`；lib.rs：`pub mod ai;` +
  re-export + `Settings.ai` 字段 + `upsert_ai`/`remove_ai`/`sanitize_ai`
  （load 内追加）+ 单测（serde 往返、坏 provider 兜底、sanitize 丢坏条目）；
- laterterm-secrets/src/lib.rs：`ai_account` + 单测（照
  totp_account_validates_name 先例 lib.rs:371-393）；
- roadmap.md「明确不做」措辞修正（§0）。
- 验证：`cargo check -p laterterm-config -p laterterm-secrets &&
  cargo test -p laterterm-config --lib && cargo test -p laterterm-secrets --lib`

### 步骤 2：laterterm-ai 协议客户端

- 新 crate（workspace 成员）：请求体/头构造（双协议，含 system 位置与
  max_tokens 差异；serde 序列化为字节后 `.send(bytes)` + 手工
  content-type——`send_json` 在 json feature 门内不可用，§4.2）、SSE
  逐行解析纯函数（双协议 fixture：OpenAI delta/[DONE]/usage 尾 chunk；
  Anthropic message_start→delta→message_stop + 网关 [DONE] 兼容）、
  `spawn_chat_stream(config, key, messages, stop, tx)` 专用线程 runner
  （Agent 旋钮按 §4.4 清单：**`.http_status_as_error(false)`** 必须——
  否则非 2xx 折成 `Err(StatusCode)` 拿不到 retry-after 头与 error 体；
  proxy 空=显式 `.proxy(None)` 防环境变量兜底，非空保存期已校验、
  运行期失败走 Failed 不静默直连）、错误分类（401/404/429+retry-after/
  5xx 走 `Ok(Response).status()`，网络/代理解析失败走 `Err(Error)`）；
- 依赖仅：ureq（workspace 同版本）、serde/serde_json、flume——全部已在
  lock，零新增编译。
- 验证：`cargo test -p laterterm-ai`

### 步骤 3：设置面板「AI」分区与密钥环写入

- settings_ui.rs：`SettingsSection::Ai` + 两份 ALL + 三个无通配 match +
  settings_content 臂 + `ai_card`/`ai_row`（照 trigger_card，行内钮
  keyed）+ 启用 switch + 删除二次确认 + 空态 + 错误行；
- workspace.rs：`ai_dialog`/`ai_fields`/`ai_field_subscriptions` 三件套 +
  `begin_ai_edit`/`save_ai`（后台密钥环写入：留空保持、改名迁移、
  run_secret_op 包裹）/`cancel_ai`/`dismiss_ai`/`delete_ai`（联动删密钥）
  + `change_ai_setting` + `all_secret_accounts` 追加 ai 条目 +
  「测试连接」钮；
- workspace_tests.rs：配置 CRUD 持久化往返、sanitize、删除联动删密钥
  （注入 FileStore 临时目录，secret_store 注入口先例）。
- 验证：`cargo check -p laterterm-app && cargo test --workspace --lib --bins`

### 步骤 4：右面板「AI 助手」页签（会话与流式）

- workspace.rs：`RightPanelTab::Assistant` + label + ALL + `item_count`/
  `scroll_id`/面板 match 三处补臂 + 页签确认态复位 + §3.3 运行时字段 +
  flume 泵（非阻塞排空批量 notify）+ 停止标志；
- workspace/ai_assistant_ui.rs（新）：配置芯片行、消息列表渲染
  （用户/助手/思考段/流式光标/错误卡）、输入行 + 发送/停止、系统提示
  模板（含「命令放独立围栏块」约束）、多轮 messages 组装（Anthropic
  全量重发）；
- 快捷键绑定表（workspace.rs:10801-10810）加 AI 面板项。
- 验证：`cargo check -p laterterm-app && cargo test --workspace --lib --bins`

### 步骤 5：终端上下文附加

- laterterm-termview/src/view.rs：`TerminalView` 上新增
  `pub fn visible_text()`（§5.3 口径；挂 TerminalView——`state` 私有
  view.rs:541，TerminalState 跨 crate 不可达；内部 with_term 行列换算
  照 snapshot_for_search）+ 单测（构造含宽字符/回滚 offset 的 Term
  断言文本与 alt-screen None）；
- app：附加区 UI（当前终端/选择会话、块 chip 含 pane_id+24k 截断标注）、
  上下文拼接注入、发送后清空；「+ 当前终端」对焦点窗格备用屏/退出态的
  toast 拒绝路径。
- 验证：`cargo test -p laterterm-termview && cargo check -p laterterm-app`

### 步骤 6：命令执行闭环

- 命令卡渲染（围栏切分纯函数 + 单测）；`ai_cmd_confirm` + danger 确认
  弹窗（render_active_dialog 加分支：命令回显 + 目标会话选择——默认按
  附加块 `pane_id` 回指 > 焦点窗格 + 警示行）；确认执行
  `send_command_to_pane(…, true, window, cx)`、仅填入 `paste_to_pane`；
  确认后命令卡携带目标 `pane_id`，执行后「把终端输出作为上下文」手动
  回流钮按它定位窗格（§6）；顺手修正 paste_to_pane 陈旧 doc 注释
  （workspace.rs:4386 称「仓库无括号粘贴实现」与 view.rs:2033-2048
  实现相悖）。
- workspace_tests.rs：围栏提取、确认状态两段式、目标会话默认值推导
  （附加块 pane_id > 焦点窗格）。
- 验证：`cargo check -p laterterm-app && cargo test --workspace --lib --bins`

## 9. 明确不做（后续里程碑）

- 聊天记录落盘与会话管理（多会话/重命名/恢复）；
- 配置导入导出（随 WebDAV 同步已覆盖元数据，Key 各机自配密钥环）；
- 消息列表虚拟化（History 的 uniform_list 先例候着）；
- Markdown 富渲染（MVP 纯文本 + 围栏分块）、思考段折叠交互；
- 自动截取回流（升级条件见 §6）、函数调用/tool use、请求池与并发、
  SOCKS 代理、scrollback 全量附加、按 context_window 自动截断策略。

## 10. 修订记录

- v1（2026-12-21）：初稿。
- v2（2026-12-21）：按设计评审修订——
  B1：§4.4 旋钮清单补 `.http_status_as_error(false)`（默认 true 时
  非 2xx 折 `Err(StatusCode)`，retry-after 与 error body 不可达），
  §4.5 错误分类改写为 `Ok(Response)`/`Err(Error)` 双来源口径；
  B2：`AiContextBlock` 补 `pane_id`（标题动态可重复不可作回指键），
  §5.4 默认目标、§6 回流、命令卡状态、步骤 6 验收点全部改为按
  pane_id 推导；
  S1：§4.2 明示请求体走 `.send(bytes)`+手工 content-type（`send_json`
  被 json feature 门住）；S2：Proxy::new fallible 失败语义入 §4.4/§4.5
  （保存期校验拒存、运行期拒绝请求不静默直连），并补「空 = 显式
  `.proxy(None)`」防 `try_from_env` 环境变量兜底；S3：visible_text 挂载
  口径改为主锚 `TerminalView`（state 字段私有，TerminalState 跨 crate
  不可达），snapshot_for_search 降为实现口径参照；S4：「Zed anthropic.rs:
  815-822」标注为外部材料引证、本地未核实；S5：workspace.rs:4386 陈旧
  注释修正并入步骤 6；S6：§5.4 标注 send_command_to_pane 完整签名
  （含 window 参数）。
