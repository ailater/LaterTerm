# 串口支持设计（Serial · 定稿待评审）

> 状态：设计定稿，未实施。定稿 2026-12-28（同日两轮评审修订 v3）。定位：全新
> 能力（M3 后扩展项），仓库内无任何串口依赖或半成品——`grep -rniE 'serial'`
> 全仓实跑命中四处且均非串口实现：`crates/laterterm-xshell/src/lib.rs:57`
> （协议枚举注释 SSH/TELNET/SERIAL）、`crates/laterterm-transfer/src/lib.rs:465`
> 与 `:743`（`rzsz::serial::reader::ModemReader`，ZMODEM 模块名）、
> `crates/laterterm-app/src/workspace.rs:6943`（工作流重名去噪的局部计数器
> 变量 `serial`）、`crates/laterterm-app/src/import.rs:17`（「非 SSH 协议
> （TELNET/SERIAL…）跳过」注释）；其余命中为 `Serialize`/`serde` 的大小写
> 无关误配。
> 本文档依据勘察结果与本机核实数据撰写；所有代码锚点已逐条复读；
> serialport 4.10.1 的锁语义结论来自本会话下载 crate 源码包实读（见 §7.3）。

## 1. 背景与定位

串口（USB 转 TTL / RS-232）是嵌入式调试、交换机 Console、单板机串口终端
的高频入口。LaterTerm 的会话抽象早已为此铺路：

- `docs/architecture.md:7`：「远程不是另一个功能，只是换了 backend 的同一个终端」——
  串口就是「第三个 backend」，不是第四个功能；
- `crates/laterterm-xshell/src/lib.rs:57`：XShell 会话导入的 `protocol`
  字段原文含 `SERIAL`，导入器已把串口会话原样解析进中性结构，只等面板侧消费；
- `crates/laterterm-core/src/lib.rs:66-116` 的 `TerminalSession` 契约
  （take_streams/resize/kill）对字节流来源零假设，PTTY、SSH 通道、串口
  设备 fd 是同一层抽象下的三个实现。

**一句话定位：串口支持 = 新增 `BackendKind::Serial` 后端 + 一个薄 UI 入口，
VT 仿真、装饰器链、标签/分屏/审计全部复用，零仿真代码。**

### 目标（v1）

- macOS + Linux 枚举并打开串口设备，进标准终端标签（可分屏、可搜索、可审计）
- 波特率/数据位/校验/停止位/流控参数可配，默认 115200 8N1 无流控
- 常用设备参数可保存复用（`settings.toml`，零凭据）
- 拔线/设备消失时窗格优雅退出并如实提示（非用户关闭 = 非预期退出语义）
- 本机无真机硬件的前提下，单测覆盖除真实设备 I/O 外的全部逻辑

### 非目标（v1 明确不做）

- **热插拔自动监听**（v1 弹窗期手动刷新兜底，见 §8）
- 非预期退出自动重连（自动重连是 SSH 凭据语义，串口重连就是重新打开设备，直接点连接即可）
- 编码转换（GBK 等）——预留装饰器位，见 §5.4
- XShell SERIAL 会话导入的消费接线（解析器已就绪，等 v1 UI 落地后一个映射函数的事）
- Windows 验收（serialport crate 支持 Windows，但本仓库验收口径 Linux 优先 + macOS 开发机）
- 工作流/TOTP/隧道/SFTP 与串口的任何组合（语义不匹配，入口层面就不可达）

## 2. 方案对比

### 方案 A（推荐）：独立 `laterterm-serial` 后端 + `BackendKind::Serial` + 独立串口入口

- 新 crate `laterterm-serial`：依赖 `serialport`，`SerialSession` 实现
  `TerminalSession`（模板照抄 `laterterm-local`），字节流直接喂 termview
  既有读泵/写泵；
- `laterterm-core` 的 `BackendKind` 加 `Serial` 变体，核对全部 match 点
  （见 §5.3，grep 实测消费方清单）；
- app 层新增独立连接入口 `open_serial_connection`（不走 `ssh_request`
  请求槽、不进 `ServerEntry`），产物 `Arc<dyn TerminalSession>` 落进
  既有 `attach_pane` → 标签/装饰器链/退出事件全免改。

**优点**：

- 语义干净：串口无凭据/无跳板/无隧道/无进程概念，硬塞进服务器管道每层
  都要短路（凭据解析、`resolve_jump_chain`、隧道、TCP 探测、认证补输）；
- crate 边界与仓库纪律一致：core 刻意零依赖（`crates/laterterm-core/src/lib.rs:7-8`），
  传输实现进新 crate 是既定演进位（勘察记录「串口后端实现放新 crate」）；
- 实现量小：`SerialSession` 比本地 PTY 还薄——没有 spawn/回收线程/集成钩子。

**代价**：

- `BackendKind` 加变体要求核对所有 match（既有纪律，一次性成本）；
- UI 需要一个新弹窗（复用窗口级模态弹窗骨架，与 ServerDialog 平行不耦合）。

### 方案 B（备选）：串口作为 `ServerEntry` 的协议变体，复用整条 SSH 连接管道

`ServerEntry` 加 `protocol: Ssh | Serial`，`ConnectDest`/`SshRequest`/
`begin_workflow_connect`/`start_ssh_connect`/`finish_ssh_connect` 原样复用，
仅 `start_ssh_connect` 的后台线程按 protocol 分流（串口分支调
`SerialSession::spawn`）。

**优点**：连接管道、弹窗、请求槽、标签落位、测试连接按钮的 UI 骨架全部复用；
用户心智统一（「保存的连接」一个列表）。

**否决理由（择 A 的依据）**：

- `ServerEntry`（`crates/laterterm-config/src/servers.rs:138-171`）的全部
  字段对串口要么无意义要么有毒：`host`（占位为空串？）、`port`（串口
  的「端口」是设备路径不是 u16）、`auth`/`key_path`/`jump`/`tunnels`
  （串口零凭据零隧道）——每条消费路径（凭据解析、跳板链、隧道、SFTP）
  都要加 `if protocol == Serial { 短路 }`，分流散布 5+ 处；
- 「测试连接」`probe_server_tcp`（workspace.rs:21591-21630）是 TCP 连接 +
  SSH 横幅探测，对串口语义完全错位；
- 串口条目混进服务器列表还会污染密钥环纪律（服务器条目名即密钥环键，
  串口条目名无凭据却共享同一命名空间）；
- 方案 A 的 UI 增量只有一个弹窗 + 一个按钮，远小于 B 的全管道短路成本。

### 方案 C（简述否决）：socat/picocom 桥进 `LocalSession`

`socat PTY,link=… /dev/ttyUSB0` 桥接后当本地 PTY 会话开。零契约改动，
但依赖外部二进制（macOS 默认没有）、进程探测/标题/集成钩子全错位、
参数配置无法 UI 化、错误传播隔了一层进程。toy 级方案，不立项。

**结论：方案 A。下文全部按 A 展开。**

## 3. 选定方案架构

### 3.1 分层图

```mermaid
flowchart TB
    subgraph app["laterterm-app"]
        UI["SerialDialog<br/>（设备下拉+参数+保存）"] --> OPS["open_serial_connection<br/>（后台线程 + flume 回传）"]
        OPS --> ATTACH["attach_pane → WorkspaceTab"]
        WS["wrap_session 装饰器链<br/>(workspace.rs:20973)"]
    end
    subgraph serial["laterterm-serial（新 crate）"]
        SESSION["SerialSession<br/>implements TerminalSession"]
        ENUM["list_serial_devices()<br/>（cfg 隔离：Linux/macOS）"]
        PORT["PortHandle 注入 trait<br/>（生产 = serialport，测试 = MockPort）"]
        SESSION --> PORT
    end
    subgraph view["laterterm-termview（零改动）"]
        TV["TerminalView<br/>读泵 read_stdout_blocking<br/>写泵 ensure_stdin_pump"]
        GRID["alacritty_terminal 网格<br/>VTE parser（零仿真代码）"]
    end
    ATTACH -->|"Arc&lt;dyn TerminalSession&gt;"| WS
    SESSION -->|"take_streams()"| WS
    WS --> TV
    TV --> GRID
    UI --> ENUM
```

### 3.2 会话数据流

```mermaid
sequenceDiagram
    participant U as 用户（SerialDialog）
    participant A as app 层 open_serial_connection
    participant S as SerialSession（laterterm-serial）
    participant D as /dev/ttyUSB0（serialport fd）
    participant V as termview 读泵/写泵（零改动）

    U->>A: 选设备+参数，点连接
    A->>S: SerialSession::spawn(SerialOptions)（后台线程）
    S->>D: open + 配置 115200 8N1（open_timeout 预算内）
    D-->>S: port fd ×2（try_clone：读/写各一份）
    S-->>A: Ok(session)
    A->>V: attach_pane → take_streams() 一次性移交
    loop 读泵（既有 read_stdout_blocking）
        V->>S: reader.read(4KiB)
        S->>D: port.read（100ms 超时循环）
        D-->>S: 字节 / TimedOut（内部重试）/ I/O 错误（致命）
        S-->>V: 字节（超时不回传；致命错→置 unexpected→Ok(0)=EOF）
    end
    loop 写泵（既有 ensure_stdin_pump）
        V->>S: writer.write_all(键入)
        S->>S: 入无界通道，立即返回（写线程桥，防主线程阻塞）
    end
    S->>D: 专属写线程 port 直写（异步）
    V->>S: resize → no-op Ok(())（串口对端无窗口概念）
    U->>S: 关闭窗格 → kill() → closing 置位 → reader 返回 Ok(0)
    V-->>A: TerminalEvent::Exit（既有退出管线）
```

要点：

- **termview 零改动**。读泵对 `Err(_) => break`（`crates/laterterm-termview/src/view.rs:1615-1618`）——
  所以串口读端的「超时重试」必须全部发生在 `SerialSession` 的 reader
  装饰器内部，只把致命结果（EOF 语义的 `Ok(0)`）交给读泵；写端走既有
  `ensure_stdin_pump`（view.rs:1930）与 `pty_write` 传输 gate（view.rs:1881），
  trzsz/ZMODEM 拦截、审计 tee、广播输入全部白得。
- **消费端合批免改**：读泵 4KiB 块 → flume → drain 合批至 256KiB
  （view.rs:1100-1135、`PTY_BATCH_LIMIT` view.rs:782），921600 波特洪泛
  下 UI 不卡的口径与本地/SSH 会话同一套。

## 4. crate 选型

### 4.1 核实数据（crates.io API，本机实查，2026-12-28）

| crate | 版本 | 更新 | 说明 |
|---|---|---|---|
| `serialport` | **4.10.1** | 2026-09-08 | 24,084,688 下载；MSRV 1.59；MPL-2.0 |
| `tokio-serial` | 5.5.0 | 2026-06-15 | serialport 之上的 tokio 异步包装 |
| `mio-serial` | 5.0.7 | 2026-06-15 | mio 异步包装 |
| `serialport2` / `serialport-rs` | — | — | crates.io API 实查：不存在 |

`serialport` 4.10.1 平台依赖面（crates.io 依赖清单实查）：

- **macOS**：`io-kit-sys 0.4` + `core-foundation(-sys)` + `mach2`（纯 Rust 绑定，
  无需本地工具链）；**unix 公共依赖 `nix 0.26` + `bitflags 2.4` 同样拉入**
  （crates.io 依赖清单的 target 是 `cfg(unix)` 而非 Linux，macOS 构建不豁免）
- **Linux**：公共 unix 依赖同上；非 musl 另有**非可选** `unescaper 0.1`
  （不在现存 Cargo.lock，为全新引入）；默认 feature `libudev`（可选，
  仅 USB 元数据增强，musl 目标自动不启用）
- **Windows**：`windows-sys 0.52`

**lock 增量预期（避免实施期对「零新增」落空）**：现存 Cargo.lock 已有
`nix` 0.28.0 / 0.29.0 / 0.31.3 三份副本（本机实查），`serialport` 的
`nix ^0.26` 将引入第 4 份（无版本冲突、纯增量）；加上 `unescaper` 与
serialport 自身，引入本能力不是零依赖增量——选型结论不变，账先记明。

关键 API（docs.rs 4.10.1 实查）：

- `pub trait SerialPort: Send + Read + Write` —— **直接满足**
  `SessionStreams` 的 `Box<dyn Read + Send>` / `Box<dyn Write + Send>`
  （`crates/laterterm-core/src/lib.rs:25-28`）；
- `try_clone()`：克隆端口（POSIX 侧 fd dup），读/写两线程各持一份互不阻塞——
  正好规避「单 fd Mutex 串行化」下写延迟被 100ms 读超时卡住的坑；
- `available_ports()`：跨平台枚举，USB 设备带 vid/pid/厂商/序列号（libudev）；
- `set_timeout(Duration)` + 配置族 `set_baud_rate/set_data_bits/set_parity/
  set_stop_bits/set_flow_control`；`write_request_to_send`/`write_data_terminal_ready`
  （DTR/RTS 显式控制，Arduino 上电复位敏感场景的保险丝）。

### 4.2 为什么是 `serialport`

1. **事实标准**：2400 万下载、3 个月内仍在发版（4.10.1），嵌入式 Rust 生态
   默认选择；`tokio-serial`/`mio-serial` 都是它的包装——绕不开。
2. **阻塞 API 与本仓库会话模型同构**：`laterterm-local`/`laterterm-ssh` 的
   读路径都是「阻塞 Read + 专用线程」（laterterm-local/src/lib.rs:253-254、
   laterterm-ssh/src/lib.rs:687-694），`SerialPort: Read + Write` 直插
   `SessionStreams`，零胶水。
3. **平台面完整**：macOS/Linux 双栈一等公民（本仓库验收口径），Windows 顺带覆盖。

### 4.3 为什么不是别的

- **`tokio-serial`/`mio-serial`**：为 async 运行时而生。本仓库会话层刻意
  全阻塞 + 线程泵（SSH 的 tokio runtime 被隔离在专用网络线程内，
  laterterm-ssh/src/lib.rs:559-577），为串口引 runtime 是负资产。
- **自写 termios/IOKit**（std + libc 裸开 `/dev/ttyUSB0`）：macOS 侧要
  IOKit 枚举 + termios 配置两套平台代码，正是 AGENTS.md「禁止自造轮子」
  禁的场景——枚举/参数/BSD 契约的坑足够填一个季度。
- **`serialport2`**：crates.io 实查不存在（勘误：该名字只有历史传闻）。

**许可证注记**：`serialport` 为 MPL-2.0（文件级弱 copyleft）。作为依赖
链接进 MIT OR Apache-2.0 的应用合规无碍（不传染宿主仓库源码），与仓库
既有第三方依赖（keyring/notify 等含 MPL/Apache 系）同性质，记录在案即可；
`laterterm-serial` 自身代码保持仓库许可头不变。

## 5. 会话层映射（TerminalSession 实现）

### 5.1 新 crate `laterterm-serial`（模板 = laterterm-local）

```
crates/laterterm-serial/
├── Cargo.toml        # laterterm-core + serialport 4.10（workspace 依赖登记）
└── src/
    ├── lib.rs        # SerialOptions / SerialSession / TerminalSession impl
    ├── device.rs     # SerialDeviceInfo + list_serial_devices()（cfg 隔离）
    └── mock.rs       # MockPort（cfg(test)）：内存回环，全链路无硬件单测
```

### 5.2 契约逐方法映射

| 契约方法 | 串口实现 | 锚点 |
|---|---|---|
| `backend()` | `BackendKind::Serial`（core 加变体） | core lib.rs:14-19 |
| `title()` | 设备短名（`ttyUSB0` / `cu.usbserial-1423`）；OSC 0/2 覆写机制原样生效 | local lib.rs:278-280 同构 |
| `take_streams()` | 一次性移交（Mutex<Option<_>>.take，二次调用报错，防双读者）；reader=超时循环装饰器，writer=无界通道 + 写线程装饰（§5.2 写端） | local lib.rs:282-288 |
| `resize(cols,rows,px_w,px_h)` | **no-op `Ok(())`**：串口对端无窗口概念，像素参数无从生效；alacritty 网格缩放由 `TerminalView::resize` 本地完成（view.rs:2715-2739），回调转发到本方法即无害落地 | ssh lib.rs:658-670 形态 |
| `kill()` | `closing.swap(true)` 幂等（local lib.rs:303-312 同款）；**SerialSession 自身无可 drop 的端口**——两份 fd clone 已随 `take_streams` 移交进 SerialReader/SerialWriter，fd 随视图窗格销毁（流对象析构）释放；收束只靠 closing 标志 + 读线程下一轮超时看到 closing → `Ok(0)` | local lib.rs:303-312 |
| `probe_running()` | **不覆写**（默认 None = 不确认）：串口无进程概念，判据与 SSH「进程表在远端」同理（ssh lib.rs:632-634 注记口径） | core lib.rs:95-99 |
| `exit_unexpected()` | **覆写**：读线程遇致命 I/O 错误（拔线/Linux EIO）置位 `unexpected_exit`；用户 kill 与 kill 后的正常 EOF 不置位——语义与 SSH「连接层死亡 vs 用户 exit」完全对齐（契约语义注记 core lib.rs:101-109；SSH 覆写实现 ssh lib.rs:640-644，:113 是 prepare_private_key 区域不相关） | core lib.rs:101-109、ssh lib.rs:640-644 |

**读端超时循环装饰器（本设计的核心细节）**：

```
SerialReader { port: Box<dyn SerialPort>, closing: Arc<AtomicBool>, unexpected: Arc<AtomicBool> }
impl Read for SerialReader {
    fn read(&mut self, buf) -> io::Result<usize> {
        loop {
            if self.closing.load(Acquire) { return Ok(0); }        // 用户关闭 → EOF
            match self.port.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == TimedOut => continue,         // 静默期，重试
                Err(e) => {                                         // 拔线/EIO 等
                    self.unexpected.store(true, Release);           // 非预期退出置位
                    return Ok(0);                                   // 以 EOF 收束读泵
                }
            }
        }
    }
}
```

超时档 100ms：115200 波特 ≈ 11.5KB/s，100ms ≈ 1.2KB 数据粒度，交互延迟
不可感知；CPU 侧每秒 10 次空轮询与 SSH 网络线程同级，可忽略。
`Ok(0)` 收束对齐读泵 `Ok(0) => break`（view.rs:1601-1603）→ reader_task
发 `TerminalEvent::Exit` + `TerminalExited`（view.rs:1217-1226）——
窗格退出、标签回收、退出后缀整条既有管线零改动。

**写端**：`try_clone()` 的第二份 fd **不直包**——termview 对小块键入走主线程
同步直写（`pty_write` ≤ `STDIN_INLINE_MAX`=2KiB 时 `blocking_stdin_write`，
view.rs:796、1893-1904，自注释明言「对慢消费 PTY 可能无限阻塞」）；串口在
「启用硬件流控 + 线缆无 CTS 线」时 `write_all` 可无限期阻塞主线程、冻结整个
应用。因此 SerialWriter 采用 **SSH 写桥同款**（`ChannelWriter`：
阻塞 Write → 无界通道 → 专属写线程，laterterm-ssh/src/lib.rs:718-732 先例；
串口无 tokio，用 `std::sync::mpsc` 通道 + `std::thread` 等价实现）——主线程
`write` 永不阻塞（入队即返回），写失败异步化（写线程退出，拔线由读端 EIO
路径收束，§5.2 读装饰器同源）。流控停摆下无界缓冲的增长以人手速为界
（115200 波特消费能力 ≫ 键入速率），可忽略。
串口线路流控由内核/驱动按配置执行，无需装饰器。

### 5.3 `BackendKind::Serial` 的消费方核对（grep 实测）

加变体后需逐一过下表。**注意口径**：全仓实测对 `BackendKind` 不存在任何
穷尽 match——仅 view.rs:2922 的 `!= Local` 比较点与各实现/装饰器的返回
构造，即加变体后**编译器不会逼出任何错误**，语义核对义务全在人，本表即
完整清单（v3 评审复核确认）：

| 位置 | 现状 | 串口语义 |
|---|---|---|
| `laterterm-termview/src/view.rs:2919-2926` cwd 门控 | `!= Local` 返回 None | **自动正确**：串口无 cwd，不参与本地 cwd 继承，零改动 |
| `laterterm-app/src/workspace.rs:20796`（TransferWrappedSession）与 `:21080`（AuditSession） | 装饰器转发 `backend()` | 返回内层结果即可，零改动（结构已透传） |
| 标签 SSH 徽标 `pane.ssh_link.is_some()` 口径（workspace.rs:8775-8798、15231-15265） | 串口窗格 ssh_link=None → 显示为普通终端 | v1 接受（标题即设备名，辨识够用）；「TTY」徽标列打磨片 |
| 断线自动重连（ReconnectState 挂 SshLink） | 串口窗格无 SshLink | 天然不进重连流程，符合 §1 非目标 |

**装饰器纪律**（core lib.rs:111-112 注记）：`SerialSession` 装配过
`wrap_session`（workspace.rs:20973-20988）的 transfer + audit 双层包装，
两层装饰器的 `probe_running`/`exit_unexpected` 已按 SSH 先例显式转发
（workspace.rs:20785 起的 TransferWrappedSession / audit.rs:182 起的
AuditSession）——串口只需复用既有转发，无新装饰器；评审 checklist 加一条
「SerialSession 的 exit_unexpected 必须穿透两层包装可达」。

### 5.4 编码转换预留位（v1 不做）

串口对端是遗留 GBK 环境的概率高于 SSH（嵌入式/PLC/工控）。既定演进位 =
SSH 编码装饰器同款「装饰 take_streams 返回值」（laterterm-ssh/src/lib.rs:604
`encoding.apply(streams)`，实现见 laterterm-ssh/src/encoding.rs:46-56）。
v1 UTF-8 lossy 直通（termview 全程 UTF-8，坏字节显示 U+FFFD 不卡死，
encoding.rs 读方向 lossy 语义同源）。后续若做：把 encoding.rs 从
laterterm-ssh 抽到独立小 crate（core 保持零依赖纪律，encoding_rs 不进 core），
serial 与 ssh 共享——记为可选切片 6，不阻塞 v1。

## 6. 配置 schema

### 6.1 落点：`settings.toml` 新节 `[serial]`

遵循 `#[serde(default)]` 全节缺省安全（crates/laterterm-config/src/lib.rs:52-113
Settings 样板）+ 小节样板（ReconnectSettings/ToolTabsSettings 同款）：

```toml
[serial]
# 打开设备超时（秒）。载入期钳制 1..=30（sanitize，样板=ReconnectSettings::sanitize）
open_timeout_secs = 3

[[serial.connections]]
name = "开发板"                # 展示名（列表唯一键）
device = "/dev/ttyUSB0"       # macOS: /dev/cu.usbserial-1423
baud_rate = 115200
data_bits = "eight"           # five | six | seven | eight
parity = "none"               # none | odd | even
stop_bits = "one"             # one | two
flow_control = "none"         # none | software | hardware
```

**默认值 115200 8N1 无流控**：业界事实标准（Arduino/树莓派/多数调试口），
picocom/Termius/Tabby 同款。

- `baud_rate`：存 u32；sanitize 校验非零即可（非标波特率是真实需求，
  如 250000/921600，不做白名单硬卡——打开失败由设备层如实报错）。
- **重名语义**：`name` 相同 = **覆盖（upsert）**，照 `Settings::upsert_command`
  先例（config lib.rs:506，同名原位替换；workspace 装配样板
  save_command workspace.rs:6724——改内存 → persist_settings → 失败回滚）。
  改名 = 以新 name 保存（旧条目残留），清理靠删除入口（§8.1）。
- 枚举字段：TOML 存字符串、Rust 侧解析失败回退默认并 sanitize（照
  「被手改坏的文件不至于让渲染层拿到 0 号字」的载入期钳制口径，
  config lib.rs:6）。
- **凭据纪律核对**：串口配置全部为设备参数，无任何密钥类内容，照
  `servers.rs` 的 ServerEntry 样板放明文节（勘察结论「无密钥部分不涉
  密钥环」），且天然满足「不进密钥环、可随 WebDAV 同步」。

### 6.2 统一持久化入口与测试防写盘

- 新增 `Settings.serial: SerialSettings`（`#[serde(default)]`）+ `sanitize()`
  挂进 `Settings::load` 的逐节 sanitize 链（config lib.rs:719-748）；
- 面板改动落盘走唯一入口 `WorkspaceView::persist_settings`
  （workspace.rs:6707-6722），失败回滚内存 + 报错（样板 save_command:
  6724-6737）；
- 测试防写盘三层既有防线直接兜住：gate 的 `XDG_CONFIG_HOME=$(mktemp -d)`
  隔离（script/gate.sh:18-20）、`persist_settings` 的 cfg(test) 最后防线
  （workspace.rs:6709-6715）、单测显式 `save_to(tempdir)`；
  serial 节单测按此口径写，不新增机制。

## 7. 设备枚举与刷新策略

### 7.1 枚举方式（`device.rs`，#[cfg] 隔离，Linux 优先）

`list_serial_devices() -> io::Result<Vec<SerialDeviceInfo>>`，内部
`serialport::available_ports()` + 过滤，返回**本 crate 自有轻量结构**
（不透出 serialport 类型，app 层不依赖 serialport）：

```rust
pub struct SerialDeviceInfo {
    pub path: String,          // 打开用：Linux /dev/ttyUSB0；macOS /dev/cu.*
    pub display: String,       // 展示：设备名 + USB 元数据（厂商/产品/序列号）
}
```

- **Linux**：收 `ttyUSB*`、`ttyACM*`（USB 转串口两大驱动族）；板载
  `ttyS*` 默认不列（老式 DB9 罕见且误点必挂，需要时手填设备路径——
  弹窗提供「手动输入路径」兜底）；libudev feature 提供厂商/产品名。
- **macOS**：IOKit 枚举（serialport 内建）。展示与打开统一用
  `/dev/cu.*`（callin 设备，无 DCD 握手等待，是 macOS 串口工具的惯例
  口径——`/dev/tty.*` 遇对端不发 DCD 会卡 open）。枚举实现按
  available_ports 实际返回过滤，**cu.* 过滤口径需真机确认**（列 §12 实机清单）。
- 手填路径兜底双平台一致：直开用户输入的绝对路径（校验绝对路径 +
  非空 + 无控制字符，口径照 local lib.rs:43-49 的 shell 路径校验）。

### 7.2 刷新策略：v1 明确**不做**热插拔监听，兜底如下

**决策**：v1 只在两处时机枚举——① 打开 SerialDialog 时；② 弹窗内
「刷新」按钮。**不做** notify/udev/IOKit 热插拔监听。

**理由（做不做的账）**：

- 热插拔监听是 per-OS 原生机制：Linux 要 udev netlink socket（notify 的
  inotify 在 devtmpfs 上既拿不到 USB 元数据、也无法映射到
  available_ports 的结果）；macOS 要 IOKit 通知端口（IONotificationPort
  一套 C 绑定）。两套平台代码 + 各自的测试，成本一周级；
- 串口是低频场景：设备选择发生在弹窗里的几秒钟，弹窗期手动刷新完全够
  用；没有任何用户路径会在「弹窗开着」之外关心设备到来；
- notify 监听 /dev 在 macOS FSEvents 下不可靠（/dev 非常规文件系统事件源），
  「用 notify 凑合」反而是半残方案。

**兜底闭环（明确到交互）**：

1. 弹窗打开时枚举一次；插上设备点「刷新」即见（交互成本 ≈ 0）；
2. 选中设备打开失败 → 弹窗内行内报错 + 自动重新枚举，**文案按错误类别分叉**
   （serialport 4.10.1 的 errno 映射已从 crate 源码实读核实，
   posix/error.rs:22-48：`ENOENT→io::NotFound`、`EACCES→io::PermissionDenied`、
   `EBUSY（TIOCEXCL 冲突）与 flock EWOULDBLOCK →serialport::ErrorKind::NoDevice`）：
   - `io::ErrorKind::NotFound` →「设备可能已拔出，请刷新后重选」；
   - `serialport::ErrorKind::NoDevice`（open 阶段）→「设备被占用：可能正被
     ModemManager 探测（发行版自带，插线后有数秒探测窗口）、brltty 或其他
     串口程序（picocom/minicom/本应用另一窗格）占用，请稍候重试；常驻误占
     可配置 udev 规则 `ENV{ID_MM_DEVICE_IGNORE}="1"` 排除（ModemManager
     文档化的排除接口）」——**不得**把这类报错引导向「拔线重插」；
   - `io::ErrorKind::PermissionDenied` →「权限不足：将用户加入 dialout 组
     （`sudo usermod -aG dialout $USER`）后重新登录」；
3. **会话中途拔线**：读线程致命错 → §5.2 的 `Ok(0)` + `exit_unexpected`
   路径，窗格退出且标题如实后缀（复用 SSH 退出管线的「连接断开」形态），
   v1 不自动重开；
4. 热插拔监听（udev + IOKit）列为 v2 演进位，仅当用户反馈强才立项。

**ModemManager 注记**：MM 对 USB 串口的探测窗口与 AT 指令乱码是目标用户
（Linux 桌面 + 嵌入式调试）的真实主流程陷阱；MM 自身是否以 TIOCEXCL 持锁
致 EBUSY 本机无法验证（无 Linux 桌面环境，MM 持锁形态各家报告不一），
占位在 §9.2 实机清单首项验证；文档化缓解（udev 排除规则）先写进报错文案，
不自动改用户系统。

### 7.3 同一设备互斥打开（活动设备注册表）

**问题**：termios 配置是**设备级**而非 fd 级——若同一设备被两个窗格打开，
第二次 open 的 `tcsetattr` 会当场改掉第一个窗格在用会话的波特率/流控，
两窗格读交叉、键入交错进硬件，表现为「已连接但乱码」这类最难排查的故障。
触发路径极短：连接按钮连点、「常用」一键重连再点、两条 device 相同的
保存项并存。

**crate 层事实（v3 修订，源码实读修正）**：serialport 4.10.1 **默认独占
打开**——builder `exclusive` 默认 `true`（lib.rs:1057、:424-432 文档
「By default, ports are opened with exclusive access」），独占模式 =
`TIOCEXCL` ioctl + `flock LOCK_EX|LOCK_NB` 双保险（posix/tty.rs:130-141、
flock.rs:11-21 非阻塞），锁失败映射 `ErrorKind::NoDevice`（error.rs:22-27），
close 时 best-effort 清 TIOCEXCL、flock 随 fd 全关自动释放（tty.rs:19-31）。
**因此「双开静默成功、互踩 termios」在 4.10.1 默认路径下不成立**——第二窗格
的 open 会在 syscall 层拿到 NoDevice 错误。但 crate 锁只是防御一层：
flock 属咨询锁（不感知的外部工具仍可并发）、macOS `tty.*`/`cu.*` 双节点
是否共享互斥未验证（flock 按 vnode，两个设备节点 vnode 不同）、且「默认
独占」是 crate 行为不是契约。故应用层仍加注册表：

- `open_serial_connection` 维护 `active_serial_devices: HashMap<设备键, PaneId>`：
  spawn **显式** `.exclusive(true)`（决策显式化，不依赖 crate 默认）成功后
  登记；释放挂点 = 窗格 `TerminalExited` 回收管线（`remove_pane_at`，
  workspace.rs:4286；订阅按实体重挂口径 workspace.rs:14966-14967）；
- **设备键**：Linux = 设备路径本身；macOS 把 `tty.` 归一为 `cu.`
  （同硬件的双节点，防「经手填路径绕过枚举过滤」的双开）；
- 注册表命中 → 行内报「设备已在窗格 N 打开」，**不发起 open**（省一次
  注定失败的打开，报错也比 crate 的 NoDevice 文案友好）；
- 注册表与 crate 独占锁的关系：crate 锁是硬保证（同 crate 双开必失败），
  注册表是 UX 层 + 跨节点覆盖 + 行为版本无关的兜底，两者叠加不互斥。

## 8. UI 形态

### 8.1 与服务器弹窗的关系：平行不耦合

- **入口**：右侧「服务器」面板头部工具行新增「串口」按钮。工具行现状为
  「新建服务器/导入/导出」三钮（workspace.rs:20060-20101，按钮间距有布局
  测试钉住：server-new-button/server-export-button，workspace.rs:21987-21994；
  「测试连接」在编辑/连接弹窗内、用当前弹窗的主机/端口探测——
  workspace.rs:10980 注记，不在工具行）。
  **不以「命令面板」承载**：命令面板条目是用户自定义模板
  `CommandTemplate{name, template, shortcut, confirm}`
  （crates/laterterm-config/src/commands.rs:20-26），语义是把文本发进
  焦点窗格，装不下「打开弹窗」类内置动作；内置动作的真实挂点是
  `BuiltinAction` 注册表（workspace.rs:1295-1305，现 NewTab/ClosePane/
  Split 等九项）——可选为其加 `NewSerial` 内置动作（与 NewTab 同款机制，
  用户可自行绑快捷键；v1 非必需，列切片 4 可选项）。
  不进 ServerDialog、不进服务器列表（方案 A 的核心取舍：服务器列表是
  SSH 语义区）。
- **SerialDialog**（窗口级模态弹窗骨架，与 ServerDialog::Connect 同模式）：
  - 设备下拉（`list_serial_devices()` 结果，display 文案含 USB 元数据）
    + 「刷新」按钮 + 「手动输入路径」折叠项；
  - 参数行：波特率下拉（9600/19200/38400/57600/115200/230400/460800/921600
    预设 + 手填）、数据位/校验/停止位/流控四个小下拉（默认 8-N-1-无）；
    流控选「硬件」时旁注提示「需线缆含 RTS/CTS 线，缺线会导致发送停摆」
    （§5.2 写线程化已兜住 UI 不冻结，提示防的是会话半死不活）；
  - 「保存为常用」复选 + 名称输入 → `[[serial.connections]]`；
    **同名 = 覆盖**（upsert 语义，§6.1）；
  - 弹窗顶部「常用」下拉：已保存连接预填表单一键重连；每项带**删除钮**
    （二次确认，照 delete_command workspace.rs:6739 口径）——存错名的条目
    必须有清理路径；
- **产物落位**：`open_serial_connection` 后台线程 spawn 成功 →
  `attach_pane(设备短名, session)` 新标签（后续可加 SplitPane 去向，
  与 connect_server_split 同构，v1 不做）；失败 → 弹窗内行内报错。

### 8.2 串口窗格内的既有能力（免费白得）

分屏/缩放/回滚搜索/审计日志/trzsz 拦截 gate（对串口是纯旁路，串口
不会有 ZMODEM 但拦截层只认字节序列，无害）/快捷命令模板（串口调试
发命令是真需求——模板填入走 pty_write 统一入口）/广播输入。

v1 明确不接：cwd 继承（view.rs:2922 门控自动排除）、自动重连、工作流、
SFTP。

## 9. 测试与验收口径（本机无真机硬件）

### 9.1 无硬件单测的切面（`PortHandle` 注入边界）

`SerialSession` 不直接持有 `serialport::SerialPort`，而是持有本 crate
注入 trait：

```rust
pub trait PortHandle: Read + Write + Send { /* serialport 方法的最小子集投影 */ }
// 生产：SerialPortPort(Box<dyn SerialPort>) 适配 serialport
// 测试：MockPort（内存队列回环 + 可编程错误注入）
```

单测覆盖（mock 全链路，gate 三件套口径 `cargo test --workspace --lib --bins`）：

| 用例 | 钉住的语义 |
|---|---|
| MockPort 回环：writer 写入 → reader 读出 | 字节流方向正确、无交叉污染 |
| `take_streams` 二次调用报错 | 契约 take-once（local lib.rs:850 同款断言） |
| kill 后 reader 返回 Ok(0) | closing → EOF 收束路径 |
| MockPort 注入 `Err(EIO)` → reader Ok(0) 且 `exit_unexpected()==true` | 拔线语义；再注一例 kill 路径 `exit_unexpected()==false`（区分用户关闭） |
| 超时期间 reader 阻塞不返回 Ok(0) | TimedOut 不得误判 EOF（本设计最易错的点） |
| `SerialOptions` 参数映射：TOML 字符串 → 枚举 + 坏值回退 | 配置解析纯函数 |
| `list_serial_devices` 过滤逻辑：注入假端口列表（ttyUSB/ttyACM/ttyS/tty.usb/cu.usb） | cfg 无关的过滤纯函数 |
| SerialSettings serde 往返 + sanitize 钩制（open_timeout 1..=30 等） | config 层（gate XDG 隔离兜底） |
| 活动设备注册表（§7.3）：登记 → 同键冲突命中；模拟 TerminalExited 释放 → 可重开；macOS `tty.`→`cu.` 键归一 | 纯 HashMap 逻辑，无硬件 |
| MockPort write 挂起（模拟硬件流控停摆）→ 主线程 `writer.write_all` 立即返回不阻塞 | §5.2 写端「无界通道 + 写线程」路径 |
| 打开错误三分支判定：`NotFound` / `NoDevice` / `PermissionDenied` → 各自文案 | §7.2 兜底 2 的错误映射纯函数 |
| open_timeout 预算：工厂挂死 → 超时行内报错、在途位释放可重试；同键在途连点拒绝 | app 层预算监督线程（§6.1 字段消费点，评审修复注记见 §11） |
| app 层：SerialDialog 参数校验/保存归一化（含同名 upsert 覆盖）；mock session 走 attach_pane 冒烟 | workspace 既有 mock TerminalSession 先例（workspace.rs:22626 起大量同款） |

### 9.2 实机验收清单（无真机缺口，全部待补）

- [ ] macOS：插 USB 转串口（CH340/FT232 各一），枚举显示含 USB 元数据；
  确认 cu.* 过滤口径与 open 不卡 DCD（§7.1 未决项）
- [ ] 115200 8N1 双机对通：本机 ↔ 树莓派/另一台机串口 console，互发字符与转义序列
- [ ] 波特率三档实通（9600 / 115200 / 921600）+ 一档奇校验（8E1）
- [ ] 硬件流控（RTS/CTS）开启且对端支持时实通
- [ ] 拔线：窗格退出 + 「串口已断开」如实提示（exit_unexpected 路径实测）
- [ ] 拔线后重插：弹窗刷新可见、重开成功
- [ ] Linux：不在 dialout 组时的报错文案清晰（提示 `sudo usermod -aG dialout`）
- [ ] **Ubuntu 桌面版 ModemManager 探测窗口实测**：插线 → 刷新 → 连接全流程，
  窗口期连接的报错形态是否命中「设备被占用」分支（EBUSY→NoDevice 映射，
  §7.2）；会话首字节是否出现 MM 发出的 AT 指令乱码响应；udev 规则
  `ENV{ID_MM_DEVICE_IGNORE}="1"` 排除后是否恢复正常；MM 持锁形态
  （是否 TIOCEXCL）如实记录——本机无 Linux 桌面环境，此项为该风险唯一验证途径
- [ ] 同设备双开防护（§7.3）：开一窗格后同设备再点连接 → 行内报「设备已在
  窗格 N 打开」；关闭该窗格后可重新打开（注册表释放路径）
- [ ] 921600 连续洪泛（`cat /dev/urandom > /dev/ttyUSB0`）不卡 UI、合批生效
- [ ] Arduino/ESP32：打开串口时 DTR/RTS 复位行为确认；必要时补「打开时拉低 DTR/RTS」
  高级选项（serialport API 已具备 `write_data_terminal_ready`/`write_request_to_send`）
- [ ] 高吞吐交互下输入回显延迟可感知度（100ms 读超时档的体感验证）

## 10. 实施切片（按依赖排序）

| # | 切片 | 改动 | 验收标准 |
|---|---|---|---|
| 1 | core 变体 + config 节 | `laterterm-core/src/lib.rs` 加 `BackendKind::Serial`（编译器逼出全部 match，按 §5.3 表核对语义）；`laterterm-config/src/lib.rs` 加 `serial: SerialSettings` + `sanitize()` + 单测 | gate 三件套绿；手写 `[serial]` TOML 往返测试通过 |
| 2 | laterterm-serial crate | 新 crate 入 workspace（根 Cargo.toml members）；`PortHandle` 注入 trait、`SerialOptions`、`SerialSession`（§5.2 全契约，spawn 显式 `.exclusive(true)`，§7.3）、`device.rs` cfg 隔离枚举、`mock.rs` + §9.1 全部单测 | crate 单测全绿且**零硬件依赖**；`cargo tree -p laterterm-serial` 确认依赖面仅 core+serialport |
| 3 | app 连接管道 | `workspace.rs` 加 `open_serial_connection`（后台线程 + flume 回传骨架照 start_ssh_connect 形态，无请求槽无凭据）；**活动设备注册表（§7.3，登记/释放挂 TerminalExited 回收管线）**；产物走既有 `attach_pane`；拔线 toast（exit_unexpected 消费）；打开错误三分支文案（§7.2）；open_timeout 预算监督（§6.1 字段消费点）+ 连接中同键去重 | mock session 单测：attach 成功落新标签；spawn 失败行内报错不弹窗；注册表冲突命中/释放后可重开（§9.1）；错误三分支文案判定；预算超时行内报错 + 在途连点拒绝（评审修复，注记见 §11） |
| 4 | SerialDialog UI | 弹窗（设备下拉/刷新/手填/参数/保存常用）、服务器面板工具行「串口」按钮（与新建/导入/导出同排，布局测试同步扩展）；persist_settings 接线。可选：`BuiltinAction` 注册表加 `NewSerial`（与 NewTab 同款，用户可绑键） | 弹窗交互实机走查；保存的 connection 重启后预填可用；若做可选动作，注册后可在设置→快捷键页看到并绑定 |
| 5 | 打磨 + 文档 | 标签「TTY」徽标（ssh_link 判别旁新增 serial 判别）、README/roadmap 更新、XShell SERIAL 导入映射留 TODO | gate 绿；roadmap 增补条目 |
| 6（可选） | 编码装饰器抽取 | encoding.rs 从 laterterm-ssh 抽独立 crate，serial 接 GBK | ssh/serial 双回归绿 |

切片 1、2 落地即可全量单测验收（无硬件可测面 100%）；切片 3 起的 app 层
交互与 §9.2 实机清单并行推进。

## 11. 已核对的事实与未决项

**本会话实跑核实**：

- **serialport 4.10.1 锁语义（v3，crate 源码包实读）**：下载
  `https://static.crates.io/crates/serialport/serialport-4.10.1.crate`
  解包逐行读——`exclusive` 默认 `true`（src/lib.rs:1057、:424-432）、
  独占 = `TIOCEXCL` + `flock LockExclusiveNonblock`（src/posix/tty.rs:130-141、
  flock.rs:11-21）、锁失败/EBUSY → `ErrorKind::NoDevice`、
  `ENOENT→io::NotFound`、`EACCES→io::PermissionDenied`（error.rs:22-48）、
  close best-effort 清 TIOCEXCL（tty.rs:19-31）——§7.3 与 §7.2 错误分叉的
  全部依据；

- crates.io API：`serialport` 4.10.1（2026-09-08，MPL-2.0，MSRV 1.59，
  下载量 24,084,688）及全部平台依赖清单（含 target 逐条：`nix ^0.26`/
  `bitflags ^2.4` 为 `cfg(unix)`、`unescaper ^0.1` 仅 Linux 非 musl 且
  非可选）；`tokio-serial` 5.5.0、`mio-serial` 5.0.7；
  `serialport2`/`serialport-rs` 不存在；
- Cargo.lock 实查：现存 `nix` 0.28.0 / 0.29.0 / 0.31.3 三份副本，
  `unescaper` 尚未在 lock（`grep -A1 'name = "nix"' Cargo.lock` 三行
  version，unescaper 无命中）——§4.1 lock 增量预期的依据；
- 全仓 grep（v2 修订复核）：`grep -rniE 'serial' crates --include="*.rs"`
  串口相关命中仅三处非串口语义（transfer/src/lib.rs:465、:743 的
  ZMODEM 模块名 `rzsz::serial::reader::ModemReader`；app/src/import.rs:17
  的跳过注释；xshell/src/lib.rs:57 协议枚举注释），其余为 `Serialize`
  大小写误配——「无串口依赖或半成品」结论维持（见文档头）；
- UI 挂点实查（v2 修订复核）：`BuiltinAction` 枚举九项
  （workspace.rs:1295-1305）、`CommandTemplate{name, template, shortcut,
  confirm}`（config/src/commands.rs:20-26）、服务器工具行三钮
  （workspace.rs:20060-20101）与布局测试（workspace.rs:21987-21994）、
  「测试连接」在弹窗内（workspace.rs:10980）；
- 锚点勘误记录（v2）：`docs/architecture.md` 引文实为 :7（v1 误 :5，
  已改）；`exit_unexpected` 语义注记实为 core lib.rs:101-109 + ssh
  lib.rs:640-644（v1 误引 ssh lib.rs:113，该行是 prepare_private_key
  区域，已改）；config lib.rs「被手改坏…0 号字」引文经本次
  `sed -n '6,7p'` 复核在 **:6**（评审建议 :7 与实文不符，:7 是
  「保存走临时文件+rename」条，维持 :6）；
- docs.rs：`SerialPort: Send + Read + Write`、`try_clone`、配置族方法、
  `available_ports`、DTR/RTS 控制 API；
- 仓库锚点：core 契约（core/lib.rs:14-19,25-28,66-116）、本地模板
  （local/lib.rs:216-340）、SSH 对照（ssh/lib.rs:595-685）、termview 读泵
  （view.rs:1592-1621）、合批（view.rs:782,1100-1135）、装饰器装配
  （workspace.rs:20973-20988）、连接流（workspace.rs:11996-12417）、
  config Settings 与持久化（config/lib.rs:51-113,719-801；workspace.rs:6707-6737）、
  gate 口径（script/gate.sh:11-20）。
- **门禁基线（勘察实测转记）**：`cargo test --workspace --lib --bins`
  隔离 XDG 后 978 passed / 0 failed / 5 ignored；本设计未重跑（本次无代码改动），
  实施切片 1 完成时以 `script/gate.sh` 复跑为准。clippy 腿勘察期未跑，同样留切片 1。
- **评审修复（2026-12-29，open_timeout 预算缺口）**：代码评审发现
  `SerialOptions::open_timeout_secs` 的字段注释承诺「app 层连接管线作『连
  接中』状态的兜底预算」，但切片 3 落地的 `open_serial_connection_with`
  未实现任何预算——字段成死数据；真实危害路径：macOS 手填 `/dev/tty.*`
  （dialin 节点，device.rs:14-16 自证无载波卡 open）→ open(2) 永久挂起 →
  UI 无行内报错、连接钮可连点、每次泄漏一个挂死在 open(2) 的线程直到进程
  退出。修复：`open_serial_connection_with` 加预算监督线程
  `recv_timeout(open_timeout_secs)`，到点合成 `SerialOpenErrorClass::
  TimedOut` 行内报错（文案带预算秒数与 macOS cu.* 提示）；同键「连接中」
  去重集合拦连点，结果消费（成功/失败/超时）即释放在途位。**预算语义 =
  app 层等待上限，不是 open(2) 本身的超时**——serialport open 无旋钮，
  挂死的工厂线程不可取消，随其最终返回（通道断开口径 kill 游魂会话）或
  进程退出回收，字段注释如实记录。§6.1 只定义了字段、原切片 3 验收未列
  预算项，§9.1/§10 已补。

**未决项（实施时定，不阻塞设计）**：

- macOS cu.* 过滤口径与 IOKit 元数据形态（§9.2 首项，需真机）；
- 读超时档 100ms 是否需要可配（默认写死，实机体感后决定）；
- 串口会话是否参与「关闭二次确认」以外的退出提示差异化文案（v1 复用
  SSH 退出管线文案模板）。

## 12. 风险清单

| # | 风险 | 等级 | 缓解 |
|---|---|---|---|
| 1 | **无真机硬件验收缺口**：本机所有串口 I/O 路径仅 mock 验证；真实设备枚举形态（macOS IOKit 设备名/元数据）、DTR/RTS 上电行为（Arduino 自动复位踩坑高发）、拔线错误形态（Linux EIO vs macOS 差异）、高波特率稳定性全部待 §9.2 清单实机补验 | **高** | PortHandle 切面把不可测面压到「真实 fd 行为」一层；实机清单在切片 2 完成后即可并行执行；DTR/RTS 显式控制 API 已具备，必要时加高级选项 |
| 2 | macOS cu.*/tty.* 语义未实测（open 卡 DCD 或枚举缺设备） | 中 | 列 §9.2 首项；手填路径兜底可先解阻塞 |
| 3 | 读超时轮询模式在高吞吐下的延迟/CPU 权衡（非事件驱动） | 低 | 100ms 档量化论证（§5.2）；256KiB 合批既有口径兜住洪泛；115200 常态下余量 3 个数量级 |
| 4 | `BackendKind` 加变体的 match 语义核对遗漏（编译器只保证穷尽不保证正确） | 低 | §5.3 已列全 grep 结果；切片 1 验收含逐点核对 |
| 5 | libudev 缺失发行版（musl/精简容器）的枚举降级：可用但 USB 元数据缺失 | 低 | feature 本就可选；display 文案降级为裸设备名，手填兜底 |
| 6 | MPL-2.0 依赖与仓库 MIT OR Apache-2.0 的许可关系需要一次性记录 | 低 | §4.3 已论证合规（依赖级弱 copyleft 不传染），记录在案 |
| 7 | 广播输入会把键入写进串口窗格（既有 broadcast 不分 backend） | 低 | v1 接受（串口调试场景反而有用——多板同时发命令）；若误触投诉再加 backend 过滤 |
| 8 | 工作流/自动重连等 SSH 专属功能被误期待于串口 | 低 | §1 非目标 + UI 不提供入口；文档写明 |
| 9 | 设备占用类故障（ModemManager 探测窗口 / brltty 抢占 / 其他串口工具 / 本应用另一窗格）：报错若一刀切写「设备可能已拔出」会把用户引向拔线重插死胡同；MM 探测窗口的 AT 指令还会污染会话首字节 | 中 | §7.2 错误三分支文案（EBUSY/锁冲突→NoDevice→「设备被占用」分支）+ §7.3 注册表对同应用双开前置拦截 + udev 排除规则文档化进文案；MM 持锁形态与乱码实测列 §9.2 首项（本机无 Linux 桌面，唯一验证途径） |
| 10 | 同设备双开互踩 termios（设备级配置被第二次 open 改写 →「已连接但乱码」） | 中（已多层缓解） | serialport 4.10.1 默认独占（TIOCEXCL+独占 flock，源码实读 §7.3）为硬保证；§7.3 应用层注册表补 UX 报错/macOS 双节点/版本行为无关三层；残留面 = 不感知 flock 的外部工具先开后的并发（实机清单 §9.2 覆盖） |
