//! LaterTerm 串口会话：serialport 4.10 后端的 [`TerminalSession`] 实现。
//!
//! 职责边界（docs/serial-design.md §5）：设备打开、参数配置、读写桥全部
//! 收敛在本 crate；应用层只拿到 [`TerminalSession`] 契约与 [`device`] 的
//! 枚举结果，不接触任何 serialport 类型（§7.1「app 层不依赖 serialport」）。
//! 与本地 PTY / SSH 会话同层：字节流直接喂 termview 既有读泵/写泵，
//! VT 仿真、装饰器链、标签/分屏/审计全部复用，零仿真代码。
//!
//! 可测性（§9.1）：会话不直接持有 `serialport::SerialPort`，而是持有
//! [`PortHandle`] 注入 trait——生产侧 [`SerialPortHandle`] 适配 serialport，
//! 测试侧 `mock::MockPort` 内存回环 + 可编程错误注入，除「真实 fd 行为」
//! 外全部逻辑无硬件单测。

pub mod device;
#[cfg(test)]
mod mock;

use laterterm_core::{BackendKind, SessionStreams, TerminalSession};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 串口读超时档（设计 §5.2）：115200 波特 ≈ 11.5KB/s，100ms ≈ 1.2KB 数据
/// 粒度，交互延迟不可感知；CPU 侧每秒 10 次空轮询与 SSH 网络线程同级。
const READ_TIMEOUT: Duration = Duration::from_millis(100);

/// 写线程收束轮询档：`recv_timeout` 超时后复查 closing，kill 后至多一个
/// 档位内退出。与读端同一节奏，空闲时每秒 10 次空转可忽略。
const WRITE_POLL: Duration = Duration::from_millis(100);

/// 默认波特率：115200 8N1 无流控 = 业界事实标准（Arduino/树莓派/多数
/// 调试口，picocom/Termius/Tabby 同款，设计 §6.1）。
pub const DEFAULT_BAUD_RATE: u32 = 115_200;

/// 串口数据位（crate 自有枚举，不透出 serialport 类型，§7.1）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DataBits {
    Five,
    Six,
    Seven,
    #[default]
    Eight,
}

/// 串口校验位。默认无校验。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Parity {
    #[default]
    None,
    Odd,
    Even,
}

/// 串口停止位。默认 1 位。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StopBits {
    #[default]
    One,
    Two,
}

/// 串口流控。默认无流控；「硬件」需线缆含 RTS/CTS 线，缺线会导致发送
/// 停摆（写路径已线程化不冻结 UI，见 [`SerialWriter`] 注记）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlowControl {
    #[default]
    None,
    Software,
    Hardware,
}

impl From<DataBits> for serialport::DataBits {
    fn from(value: DataBits) -> Self {
        match value {
            DataBits::Five => serialport::DataBits::Five,
            DataBits::Six => serialport::DataBits::Six,
            DataBits::Seven => serialport::DataBits::Seven,
            DataBits::Eight => serialport::DataBits::Eight,
        }
    }
}

impl From<Parity> for serialport::Parity {
    fn from(value: Parity) -> Self {
        match value {
            Parity::None => serialport::Parity::None,
            Parity::Odd => serialport::Parity::Odd,
            Parity::Even => serialport::Parity::Even,
        }
    }
}

impl From<StopBits> for serialport::StopBits {
    fn from(value: StopBits) -> Self {
        match value {
            StopBits::One => serialport::StopBits::One,
            StopBits::Two => serialport::StopBits::Two,
        }
    }
}

impl From<FlowControl> for serialport::FlowControl {
    fn from(value: FlowControl) -> Self {
        match value {
            FlowControl::None => serialport::FlowControl::None,
            FlowControl::Software => serialport::FlowControl::Software,
            FlowControl::Hardware => serialport::FlowControl::Hardware,
        }
    }
}

/// 串口会话启动参数（设计 §5.1）。
///
/// TOML 字符串 → 枚举的解析与坏值回退在配置层完成（laterterm-config 的
/// `SerialConnection`，切片 1）；本结构只见已归位的合法枚举。
#[derive(Debug)]
pub struct SerialOptions {
    /// 设备路径（Linux `/dev/ttyUSB0`；macOS `/dev/cu.*`）。手填路径的
    /// 校验（绝对路径 + 非空 + 无控制字符）走 [`device::validate_manual_device_path`]。
    pub device: String,
    /// 波特率。0 视为坏值回退 [`DEFAULT_BAUD_RATE`]（config sanitize 同口径
    /// 的二道防线）；非标值（250000/921600）原样透传，打开失败由设备层
    /// 如实报错（设计 §6.1：不做白名单硬卡）。
    pub baud_rate: u32,
    /// 数据位（默认 8）。
    pub data_bits: DataBits,
    /// 校验位（默认无）。
    pub parity: Parity,
    /// 停止位（默认 1）。
    pub stop_bits: StopBits,
    /// 流控（默认无）。
    pub flow_control: FlowControl,
    /// 打开设备超时（秒；config 载入期钳制 1..=30）。
    ///
    /// **serialport 4.10 的 open() 无超时旋钮**（builder 的 `timeout` 字段
    /// 是读超时，源码 lib.rs:340「Amount of time to wait to receive data
    /// before timing out」；open 走 open(2)+TIOCEXCL 的快速 ioctl 路径）。
    /// spawn 本身不消费本字段——如实记录，不做假超时。真实消费点在 app
    /// 层连接管线（workspace 的 open_serial_connection_with）：以本字段为
    /// 「连接中」的**等待上限**预算，`recv_timeout` 到点即合成
    /// [`SerialOpenErrorClass::TimedOut`] 行内报错收场。注意预算语义 = app
    /// 层等多久，不是 open(2) 本身的超时：挂死在 open(2) 的工厂线程不可
    /// 取消（macOS 手填 `/dev/tty.*` 无载波即此形态，§7.1），随其最终返回
    /// 或进程退出回收。
    pub open_timeout_secs: u64,
}

/// 注入用端口句柄：serialport `SerialPort` 方法的最小子集投影（§9.1）。
///
/// 生产侧 [`SerialPortHandle`] 适配 serialport；测试侧 MockPort 内存回环。
/// `try_clone` 是投影的关键成员：读/写两线程各持一份 fd clone 互不阻塞，
/// 规避「单 fd Mutex 串行化」下写延迟被 100ms 读超时卡住的坑（§4.1）。
pub trait PortHandle: Read + Write + Send {
    /// 克隆端口句柄（POSIX 侧 fd dup；serialport `SerialPort::try_clone`
    /// 的投影）。克隆失败（fd 耗尽等）以 `io::Error` 如实上抛。
    fn try_clone(&self) -> io::Result<Box<dyn PortHandle>>;
}

/// 生产适配器：把 `serialport::SerialPort` trait 对象包成 [`PortHandle`]。
struct SerialPortHandle(Box<dyn serialport::SerialPort>);

impl Read for SerialPortHandle {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for SerialPortHandle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl PortHandle for SerialPortHandle {
    fn try_clone(&self) -> io::Result<Box<dyn PortHandle>> {
        // serialport::Error 已实现 From<..> for io::Error（crate 源码
        // lib.rs:128），直接转换保留 io::ErrorKind 语义。
        self.0
            .try_clone()
            .map(|port| Box::new(SerialPortHandle(port)) as Box<dyn PortHandle>)
            .map_err(io::Error::from)
    }
}

/// 串口设备会话。
///
/// 自身不持端口：读句柄随 [`SerialReader`]、写句柄随写线程，二者都在
/// [`take_streams`] 一次性移交/随会话收束析构（设计 §5.2 kill 行注记）。
pub struct SerialSession {
    /// 设备短名标题（`ttyUSB0` / `cu.usbserial-1423`）；OSC 0/2 覆写机制
    /// 原样生效（termview 侧既有逻辑）。
    title: String,
    streams: Mutex<Option<SessionStreams>>,
    /// 关闭标志：kill 置位；读端看到 → `Ok(0)` EOF 收束；写线程看到 → 退出。
    closing: Arc<AtomicBool>,
    /// 非预期退出（拔线/Linux EIO 等）：仅读端致命 I/O 错误置位；
    /// 用户 kill 与 kill 后的正常 EOF 不置位（§5.2，语义与 SSH 对齐）。
    unexpected_exit: Arc<AtomicBool>,
}

impl SerialSession {
    /// 打开串口设备并装配会话（设计 §5.2）。
    ///
    /// 打开即显式 `exclusive(true)`（决策显式化，不依赖 crate 默认值，
    /// §7.3——serialport 4.10.1 独占 = `TIOCEXCL` + `flock LOCK_EX|LOCK_NB`
    /// 双保险，源码 lib.rs:1057 默认 true）。打开失败按错误类别映射文案
    /// （§7.2 三分支，见 [`SerialOpenErrorClass`]）。
    pub fn spawn(options: SerialOptions) -> io::Result<Self> {
        let port = open_serial_port(&options)?;
        let title = device::device_short_name(&options.device);
        Self::assemble(port, title)
    }

    /// 用已打开的端口句柄装配会话（测试/mock 注入口，§9.1）。
    pub(crate) fn assemble(port: Box<dyn PortHandle>, title: String) -> io::Result<Self> {
        let closing = Arc::new(AtomicBool::new(false));
        let unexpected_exit = Arc::new(AtomicBool::new(false));

        // 写端：fd 克隆第二份 + 无界通道 + 专属写线程（SSH ChannelWriter
        // 同款思路的 std 版，§5.2）。主线程 write 只入队立即返回，硬件
        // 流控停摆（线缆缺 CTS 线时 write_all 可无限期阻塞）最多冻住写
        // 线程自己，永不冻结主线程/整个应用。
        let write_port = port
            .try_clone()
            .map_err(|error| io::Error::other(format!("串口句柄克隆失败: {error}")))?;
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let writer_closing = Arc::clone(&closing);
        std::thread::Builder::new()
            .name("laterterm-serial-writer".into())
            .spawn(move || writer_thread(write_port, rx, writer_closing))
            .map_err(io::Error::other)?;

        let streams = SessionStreams {
            reader: Box::new(SerialReader {
                port,
                closing: Arc::clone(&closing),
                unexpected: Arc::clone(&unexpected_exit),
            }),
            writer: Box::new(SerialWriter { tx }),
        };
        Ok(Self {
            title,
            streams: Mutex::new(Some(streams)),
            closing,
            unexpected_exit,
        })
    }
}

/// 打开串口设备（生产路径）：builder 链配置参数 + 显式独占 + 打开。
///
/// 失败时按 serialport 错误类别映射（[`SerialOpenErrorClass`]）——必须在
/// 转 io::Error 之前分类：crate 的 `From<Error> for io::Error` 会把
/// `NoDevice`（占用）折进 `NotFound`，转完再分就糊了（源码 lib.rs:128-140）。
fn open_serial_port(options: &SerialOptions) -> io::Result<Box<dyn PortHandle>> {
    let mut builder = serialport::new(&options.device, normalize_baud(options.baud_rate))
        .data_bits(options.data_bits.into())
        .parity(options.parity.into())
        .stop_bits(options.stop_bits.into())
        .flow_control(options.flow_control.into())
        .timeout(READ_TIMEOUT);
    // unix 独占打开（§7.3）；builder 的 exclusive 旋钮本身 `#[cfg(unix)]`。
    #[cfg(unix)]
    {
        builder = builder.exclusive(true);
    }
    match builder.open() {
        Ok(port) => Ok(Box::new(SerialPortHandle(port))),
        Err(error) => {
            let class = classify_serialport_error(&error);
            Err(class.into_io_error(error.description))
        }
    }
}

/// 波特率坏值回退：0 回退默认 115200（config sanitize 的二道防线；
/// 真非标值原样透传）。
pub(crate) fn normalize_baud(baud_rate: u32) -> u32 {
    if baud_rate == 0 {
        DEFAULT_BAUD_RATE
    } else {
        baud_rate
    }
}

/// 读端装饰器：100ms 超时循环（设计 §5.2 核心细节）。
///
/// termview 读泵对 `Err(_) => break`——所以「超时重试」必须全部发生在本
/// 装饰器内部，只把致命结果（EOF 语义的 `Ok(0)`）交给读泵：
/// - `closing` 置位（用户 kill）→ `Ok(0)`，`exit_unexpected` 不置位；
/// - `TimedOut`（硬件静默期）→ 内部重试，不回传；
/// - 其余错误（拔线/Linux EIO）→ 置位 unexpected → 以 `Ok(0)` EOF 收束。
struct SerialReader {
    port: Box<dyn PortHandle>,
    closing: Arc<AtomicBool>,
    unexpected: Arc<AtomicBool>,
}

impl Read for SerialReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.closing.load(Ordering::Acquire) {
                return Ok(0); // 用户关闭 → EOF
            }
            match self.port.read(buf) {
                Ok(n) => return Ok(n),
                Err(error) if error.kind() == io::ErrorKind::TimedOut => continue, // 静默期，重试
                Err(_error) => {
                    // 拔线/EIO 等致命错：非预期退出置位，以 EOF 收束读泵
                    self.unexpected.store(true, Ordering::Release);
                    return Ok(0);
                }
            }
        }
    }
}

/// 写端装饰器：无界通道 + 专属写线程桥（§5.2）。
///
/// 主线程 `write` 入队即返回（永不阻塞）；写失败异步化（写线程退出，
/// 拔线由读端致命错路径收束）。流控停摆下无界缓冲的增长以人手速为界
/// （115200 波特消费能力 ≫ 键入速率），可忽略。
struct SerialWriter {
    tx: std::sync::mpsc::Sender<Vec<u8>>,
}

impl Write for SerialWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.tx
            .send(buf.to_vec())
            .map_err(|_| io::Error::other("串口会话已结束"))?;
        Ok(buf.len())
    }

    /// no-op：数据随内核异步排空。刻意不调用 serialport 的 flush（其语义
    /// 为 tcdrain 等待发空——硬件流控停摆时会把写线程也堵住，与逐键阻塞
    /// 同病，无收益）。
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 专属写线程主循环：消费通道 → 端口直写。
///
/// 退出条件：`closing` 置位（kill）、通道断开（SerialWriter 全部析构）、
/// 写失败（拔线）。通道断开依赖 SerialWriter 析构——收束以 closing 为主
/// 判据，析构只是兜底。
fn writer_thread(
    mut port: Box<dyn PortHandle>,
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    closing: Arc<AtomicBool>,
) {
    loop {
        if closing.load(Ordering::Acquire) {
            return;
        }
        match rx.recv_timeout(WRITE_POLL) {
            Ok(data) => {
                if let Err(error) = port.write_all(&data) {
                    // 写失败异步化：写线程自行退出，fd 随之释放；会话层
                    // 的收束由读端致命错路径完成（§5.2）。
                    eprintln!("串口写入失败，写线程退出: {error}");
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// 打开失败的错误类别（设计 §7.2 兜底 2 的三分支 + 兜底 + 连接超时）。
///
/// serialport 4.10.1 的 errno 映射（crate 源码 posix/error.rs:22-48 实读）：
/// `ENOENT → Io(NotFound)`、`EACCES → Io(PermissionDenied)`、
/// `EBUSY（TIOCEXCL 冲突）与 flock EWOULDBLOCK → NoDevice`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerialOpenErrorClass {
    /// 设备不存在（ENOENT：可能已拔出）。
    DeviceGone,
    /// 设备被占用（NoDevice：ModemManager 探测窗口 / brltty / 其他串口
    /// 程序 / 本应用另一窗格）。
    DeviceBusy,
    /// 权限不足（EACCES：Linux dialout 组）。
    PermissionDenied,
    /// 连接超时（app 层预算耗尽的合成类别，[`SerialOptions::
    /// open_timeout_secs`] 的消费产物；spawn 自身不产生——open(2) 无超时
    /// 旋钮，挂死线程由 app 层按等待上限放弃等待）。
    TimedOut,
    /// 其余错误，透传原始描述。
    Other,
}

impl SerialOpenErrorClass {
    /// 弹窗行内报错文案（§7.2 分叉口径）。**占用类不得引导「拔线重插」**
    /// ——那是把用户推向死胡同（风险清单 #9）。
    pub fn hint(self) -> &'static str {
        match self {
            SerialOpenErrorClass::DeviceGone => "设备可能已拔出，请刷新后重选",
            SerialOpenErrorClass::DeviceBusy => {
                "设备被占用：可能正被 ModemManager 探测（插线后有数秒探测窗口）、\
                 brltty 或其他串口程序（picocom/minicom/本应用另一窗格）占用，请稍候重试；\
                 常驻误占可配置 udev 规则 ENV{ID_MM_DEVICE_IGNORE}=\"1\" 排除"
            }
            SerialOpenErrorClass::PermissionDenied => {
                "权限不足：将用户加入 dialout 组（sudo usermod -aG dialout $USER）后重新登录"
            }
            SerialOpenErrorClass::TimedOut => "连接超时：设备打开长时间未返回",
            SerialOpenErrorClass::Other => "串口打开失败",
        }
    }

    /// 装配成 io::Error：类别编进 [`io::ErrorKind`]（占用 → `ResourceBusy`，
    /// 拔出 → `NotFound`，权限 → `PermissionDenied`），文案 = 类别提示 +
    /// 原始描述。[`open_error_class`] 可从产物无损还原类别。
    pub(crate) fn into_io_error(self, description: String) -> io::Error {
        let kind = match self {
            SerialOpenErrorClass::DeviceGone => io::ErrorKind::NotFound,
            SerialOpenErrorClass::DeviceBusy => io::ErrorKind::ResourceBusy,
            SerialOpenErrorClass::PermissionDenied => io::ErrorKind::PermissionDenied,
            SerialOpenErrorClass::TimedOut => io::ErrorKind::TimedOut,
            SerialOpenErrorClass::Other => io::ErrorKind::Other,
        };
        let message = match self {
            SerialOpenErrorClass::Other => format!("{}: {description}", self.hint()),
            _ => format!("{}（{description}）", self.hint()),
        };
        io::Error::new(kind, message)
    }
}

/// serialport 错误 → 类别（spawn 内部判定，§7.2 三分支）。
fn classify_serialport_error(error: &serialport::Error) -> SerialOpenErrorClass {
    match error.kind {
        serialport::ErrorKind::Io(io::ErrorKind::NotFound) => SerialOpenErrorClass::DeviceGone,
        serialport::ErrorKind::Io(io::ErrorKind::PermissionDenied) => {
            SerialOpenErrorClass::PermissionDenied
        }
        serialport::ErrorKind::NoDevice => SerialOpenErrorClass::DeviceBusy,
        _ => SerialOpenErrorClass::Other,
    }
}

/// 从 spawn 产物的 io::Error 还原错误类别（app 层切片 3 消费入口；
/// spawn 已把类别编进 ErrorKind，见 [`SerialOpenErrorClass::into_io_error`]；
/// app 层预算超时的合成失败以 `TimedOut` 编码，同走此口还原）。
pub fn open_error_class(error: &io::Error) -> SerialOpenErrorClass {
    match error.kind() {
        io::ErrorKind::NotFound => SerialOpenErrorClass::DeviceGone,
        io::ErrorKind::ResourceBusy => SerialOpenErrorClass::DeviceBusy,
        io::ErrorKind::PermissionDenied => SerialOpenErrorClass::PermissionDenied,
        io::ErrorKind::TimedOut => SerialOpenErrorClass::TimedOut,
        _ => SerialOpenErrorClass::Other,
    }
}

impl std::fmt::Debug for SerialSession {
    /// 手工实现：端口句柄不可 Debug；调试输出只给标志位现场。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerialSession")
            .field("title", &self.title)
            .field("closing", &self.closing.load(Ordering::Acquire))
            .field(
                "unexpected_exit",
                &self.unexpected_exit.load(Ordering::Acquire),
            )
            .finish()
    }
}

impl TerminalSession for SerialSession {
    fn backend(&self) -> BackendKind {
        BackendKind::Serial
    }

    fn title(&self) -> String {
        self.title.clone()
    }

    /// 一次性移交字节流（契约 take-once，防双读者把字节流分裂）。
    fn take_streams(&self) -> io::Result<SessionStreams> {
        self.streams
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::other("会话字节流已被取走（take_streams 只能调用一次）"))
    }

    /// no-op `Ok(())`：串口对端无窗口概念，行列/像素参数无从生效；alacritty
    /// 网格缩放由 `TerminalView::resize` 本地完成（设计 §5.2）。
    fn resize(
        &self,
        _cols: u16,
        _rows: u16,
        _pixel_width: u16,
        _pixel_height: u16,
    ) -> io::Result<()> {
        Ok(())
    }

    /// 请求终止会话（幂等）。
    ///
    /// 只置 closing 标志：会话自身无可 drop 的端口——读句柄活在读装饰器
    /// （已随 take_streams 移交）、写句柄活在写线程。读端下一轮循环看到
    /// closing → `Ok(0)` EOF；写线程至多一个 [`WRITE_POLL`] 档位内退出，
    /// fd 随线程退出/流对象析构释放（§5.2 kill 行注记）。
    fn kill(&self) {
        self.closing.swap(true, Ordering::AcqRel);
    }

    /// 非预期退出判别：读线程致命 I/O 错误（拔线/Linux EIO）置位；
    /// 用户 kill 与 kill 后的正常 EOF 不置位（core lib.rs:122-136 契约
    /// 语义注记、SSH lib.rs:640-644 同形）。
    fn exit_unexpected(&self) -> bool {
        self.unexpected_exit.load(Ordering::Acquire)
    }

    // probe_running 刻意不覆写：串口无进程概念，走 trait 默认 None =
    // 不确认直接放行（设计 §5.2，判据口径同 SSH「进程表在远端」）。
}

impl Drop for SerialSession {
    /// 兜底收束（SshSession 同款）：会话对象析构即 kill，保证写线程与
    /// 读端不至于在视图侧漏拿引用时滞留。幂等，kill 后各端按既定路径退出。
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::mock::MockPort;
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Instant;

    /// 建好默认 mock（空缓冲回 TimedOut，静默睡 10ms 控测试 CPU）并装配会话。
    fn mock_session(label: &str) -> (SerialSession, MockPort) {
        let port = MockPort::new();
        port.set_idle_timeout_sleep(Duration::from_millis(10));
        let session =
            SerialSession::assemble(Box::new(port.clone()), label.into()).expect("mock 装配失败");
        (session, port)
    }

    /// §9.1 行 1：MockPort 回环——writer 写入 → reader 读出，字节流方向
    /// 正确、无交叉污染。
    #[test]
    fn mock_loopback_writer_to_reader() {
        let (session, _port) = mock_session("ttyUSB0");
        let mut streams = session.take_streams().expect("take_streams");
        streams.writer.write_all(b"hello serial").expect("写入");

        let got = read_until(&mut streams.reader, b"hello serial", Duration::from_secs(5));
        assert!(
            got.windows(12).any(|w| w == b"hello serial"),
            "回环输出: {got:?}"
        );
    }

    /// §5.2 写端「写失败异步化」：注入 write 错误 → 写线程自行退出 →
    /// 后续主线程 write 收到 Err（通道断开）；写端失败**不**置位
    /// unexpected——拔线收束由读端致命错路径负责，写端只管自己退场。
    #[test]
    fn writer_thread_exits_on_write_error_without_unexpected() {
        let (session, port) = mock_session("ttyUSB0");
        let mut streams = session.take_streams().expect("take_streams");
        port.push_write_error(io::Error::from_raw_os_error(5)); // EIO

        // 首条写入触发写线程错误退出（入队本身仍应立即成功）
        streams.writer.write_all(b"boom").expect("入队应成功");

        // 轮询等写线程退出（rx 断开）后，后续 write 返回 Err
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if streams.writer.write_all(b"x").is_err() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "写线程应因写错误退出（通道断开后 write 应报错）"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !session.exit_unexpected(),
            "写端失败不置位非预期退出（由读端收束）"
        );
        session.kill();
    }

    /// §9.1 行 2：take_streams 二次调用报错（契约 take-once）。
    #[test]
    fn take_streams_is_take_once() {
        let (session, _port) = mock_session("ttyUSB0");
        assert!(session.take_streams().is_ok(), "首次 take_streams 应成功");
        // SessionStreams 无 Debug，手动展开取 Err（不用 expect_err）
        let error = match session.take_streams() {
            Ok(_) => panic!("二次 take_streams 应报错"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("只能调用一次"), "{error}");
    }

    /// §9.1 行 3 + 行 4 后半：kill 后 reader 返回 Ok(0)，且
    /// `exit_unexpected() == false`（用户关闭 ≠ 非预期退出）；kill 幂等。
    #[test]
    fn kill_makes_reader_return_eof_with_unexpected_false() {
        let (session, _port) = mock_session("ttyUSB0");
        let mut streams = session.take_streams().expect("take_streams");
        session.kill();
        session.kill(); // 幂等：二次调用不应 panic

        let mut buf = [0u8; 16];
        let read = streams.reader.read(&mut buf).expect("kill 后读不应报错");
        assert_eq!(read, 0, "kill 后 reader 应以 Ok(0) EOF 收束");
        assert!(
            !session.exit_unexpected(),
            "用户 kill 路径不得置位非预期退出"
        );
    }

    /// §9.1 行 4 前半：MockPort 注入 EIO → reader 以 Ok(0) 收束且
    /// `exit_unexpected() == true`（拔线语义）。
    #[test]
    fn injected_read_error_sets_unexpected_exit() {
        let (session, port) = mock_session("ttyUSB0");
        let mut streams = session.take_streams().expect("take_streams");
        // EIO = errno 5（拔线/Linux 上 USB 串口消失的真实错误形态）
        port.push_read_error(io::Error::from_raw_os_error(5));

        let mut buf = [0u8; 16];
        let read = streams.reader.read(&mut buf).expect("致命错应折叠为 Ok(0)");
        assert_eq!(read, 0, "致命 I/O 错应以 Ok(0) EOF 收束读泵");
        assert!(session.exit_unexpected(), "拔线（EIO）应置位非预期退出");
    }

    /// §9.1 行 5：超时期间 reader 阻塞不返回 Ok(0)——TimedOut 不得误判
    /// EOF（本设计最易错的点）。空缓冲 mock 持续回 TimedOut，读线程在
    /// 观察窗口内必须无任何返回；随后回环注入数据，同一阻塞调用应拿到
    /// 数据而非 0。
    #[test]
    fn timeout_never_misjudged_as_eof() {
        let (session, mut port) = mock_session("ttyUSB0");
        let mut streams = session.take_streams().expect("take_streams");

        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            let result = streams.reader.read(&mut buf);
            let _ = tx.send((result, buf.to_vec()));
        });

        // 观察窗口内不得有任何返回（若 TimedOut 被误判为 Ok(0)，此处的
        // recv_timeout 会立即收到 (Ok(0), ..) 而非超时）
        let observed = rx.recv_timeout(Duration::from_millis(300));
        assert!(
            matches!(observed, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
            "TimedOut 静默期不得让 read 返回，实际: {observed:?}"
        );

        // 静默期结束后注入数据：同一阻塞调用应拿到字节
        port.write_all(b"data-after-idle").expect("注入回环数据");
        let (result, buf) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("读线程应收到数据后返回");
        let n = result.expect("读数据不应报错");
        assert_eq!(&buf[..n], b"data-after-idle", "应读到注入数据而非 EOF");
        session.kill();
    }

    /// §9.1 行 11：MockPort write 挂起（模拟硬件流控停摆）→ 主线程
    /// `writer.write_all` 立即返回不阻塞（写线程桥路径，§5.2 写端）。
    #[test]
    fn writer_hang_does_not_block_main_thread() {
        let (session, port) = mock_session("ttyUSB0");
        port.set_write_hang(true);
        let mut streams = session.take_streams().expect("take_streams");

        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = streams.writer.write_all(b"stuck");
            let _ = tx.send(result);
        });
        // 写线程此刻已在硬件流控处挂死；主线程（模拟 termview 写泵）的
        // 入队路径必须立即返回 Ok
        let result = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("write_all 应立即入队返回而非被流控阻塞");
        result.expect("入队路径应成功");

        session.kill();
        // 会话对象析构（Drop → kill）后测试结束；写线程仍挂在 mock 的
        // park 里，随测试进程退出回收——真实硬件下该线程挂在内核 write
        // 上，语义相同（流控解除即释放）。
    }

    /// §9.1 行 6（参数映射半边）+ 坏值回退：crate 枚举 → serialport 枚举
    /// 全变体逐一映射；波特率 0 回退默认 115200（配置层 TOML 字符串解析
    /// 与坏值回退在 laterterm-config 切片 1，此处是二道防线）。
    #[test]
    fn parameter_mapping_covers_all_variants_and_baud_fallback() {
        assert_eq!(DataBits::default(), DataBits::Eight);
        for (local, remote) in [
            (DataBits::Five, serialport::DataBits::Five),
            (DataBits::Six, serialport::DataBits::Six),
            (DataBits::Seven, serialport::DataBits::Seven),
            (DataBits::Eight, serialport::DataBits::Eight),
        ] {
            assert_eq!(serialport::DataBits::from(local), remote);
        }
        for (local, remote) in [
            (Parity::None, serialport::Parity::None),
            (Parity::Odd, serialport::Parity::Odd),
            (Parity::Even, serialport::Parity::Even),
        ] {
            assert_eq!(serialport::Parity::from(local), remote);
        }
        for (local, remote) in [
            (StopBits::One, serialport::StopBits::One),
            (StopBits::Two, serialport::StopBits::Two),
        ] {
            assert_eq!(serialport::StopBits::from(local), remote);
        }
        for (local, remote) in [
            (FlowControl::None, serialport::FlowControl::None),
            (FlowControl::Software, serialport::FlowControl::Software),
            (FlowControl::Hardware, serialport::FlowControl::Hardware),
        ] {
            assert_eq!(serialport::FlowControl::from(local), remote);
        }
        assert_eq!(normalize_baud(0), DEFAULT_BAUD_RATE, "0 波特率回退默认");
        assert_eq!(normalize_baud(115_200), 115_200);
        assert_eq!(normalize_baud(921_600), 921_600, "非标值原样透传");
    }

    /// §9.1 行 13：打开错误三分支判定——`NotFound` / `NoDevice` / `EACCES`
    /// 各自归入正确类别、文案按 §7.2 分叉；类别经 io::Error 无损往返
    /// （app 层切片 3 的消费前提）。
    #[test]
    fn open_error_three_branches_classified_and_hints_diverge() {
        let gone = classify_serialport_error(&serialport::Error::new(
            serialport::ErrorKind::Io(io::ErrorKind::NotFound),
            "No such file or directory (os error 2)",
        ));
        let busy = classify_serialport_error(&serialport::Error::new(
            serialport::ErrorKind::NoDevice,
            "Device or resource busy (os error 16)",
        ));
        let denied = classify_serialport_error(&serialport::Error::new(
            serialport::ErrorKind::Io(io::ErrorKind::PermissionDenied),
            "Permission denied (os error 13)",
        ));
        let other = classify_serialport_error(&serialport::Error::new(
            serialport::ErrorKind::InvalidInput,
            "bad parameter",
        ));
        assert_eq!(gone, SerialOpenErrorClass::DeviceGone);
        assert_eq!(busy, SerialOpenErrorClass::DeviceBusy);
        assert_eq!(denied, SerialOpenErrorClass::PermissionDenied);
        assert_eq!(other, SerialOpenErrorClass::Other);

        // 文案分叉：拔出类引导刷新；占用类引导「稍候重试」，绝不引导拔线
        assert!(gone.hint().contains("刷新"), "{:?}", gone.hint());
        assert!(busy.hint().contains("占用"), "{:?}", busy.hint());
        assert!(
            !busy.hint().contains("拔出"),
            "占用类不得引导拔线重插: {:?}",
            busy.hint()
        );
        assert!(denied.hint().contains("dialout"), "{:?}", denied.hint());
        // 超时类别（app 层预算耗尽的合成类别，spawn 不产生）：文案引导查
        // 设置预算，不得引导拔线重插
        let timeout = SerialOpenErrorClass::TimedOut;
        assert!(timeout.hint().contains("超时"), "{:?}", timeout.hint());
        assert!(
            !timeout.hint().contains("拔出"),
            "超时类不得引导拔线重插: {:?}",
            timeout.hint()
        );

        // io::Error 产物类别无损往返（ResourceBusy 承载占用语义）
        for (class, kind) in [
            (SerialOpenErrorClass::DeviceGone, io::ErrorKind::NotFound),
            (
                SerialOpenErrorClass::DeviceBusy,
                io::ErrorKind::ResourceBusy,
            ),
            (
                SerialOpenErrorClass::PermissionDenied,
                io::ErrorKind::PermissionDenied,
            ),
            (SerialOpenErrorClass::TimedOut, io::ErrorKind::TimedOut),
            (SerialOpenErrorClass::Other, io::ErrorKind::Other),
        ] {
            let error = class.into_io_error("原始描述".into());
            assert_eq!(error.kind(), kind, "{class:?} 应编进 ErrorKind");
            assert!(
                error.to_string().contains("原始描述"),
                "文案应携带原始描述: {error}"
            );
            assert_eq!(open_error_class(&error), class, "类别应无损往返");
        }
    }

    /// 生产打开路径的错误映射端到端：打开不存在的设备路径 → `NotFound`
    /// 类别 + `NotFound` ErrorKind（无硬件依赖：ENOENT 是平台通用的
    /// open(2) 语义；这同时钉死「分类发生在 io 转换之前」——若先转
    /// io::Error 再分，`NoDevice` 与 ENOENT 会被 crate 的 From 实现折并）。
    #[test]
    fn spawn_nonexistent_device_maps_to_device_gone() {
        let error = SerialSession::spawn(SerialOptions {
            device: "/dev/laterterm-no-such-serial-device".into(),
            baud_rate: DEFAULT_BAUD_RATE,
            data_bits: DataBits::Eight,
            parity: Parity::None,
            stop_bits: StopBits::One,
            flow_control: FlowControl::None,
            open_timeout_secs: 3,
        })
        .expect_err("不存在的设备应打开失败");
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert_eq!(
            open_error_class(&error),
            SerialOpenErrorClass::DeviceGone,
            "{error}"
        );
    }

    /// §5.2 契约表逐点：backend=Serial、title=设备短名、resize no-op
    /// Ok(())、probe_running 不覆写（默认 None = 不确认）。
    #[test]
    fn contract_basics_title_resize_probe() {
        let (session, _port) = mock_session("cu.usbserial-1423");
        assert_eq!(session.backend(), BackendKind::Serial);
        assert_eq!(session.title(), "cu.usbserial-1423", "标题 = 设备短名");
        session
            .resize(80, 24, 640, 480)
            .expect("串口 resize 应为 no-op Ok(())");
        let mut snapshot = None;
        assert!(
            session.probe_running(&mut snapshot).is_none(),
            "串口无进程概念，probe_running 必须保持默认 None"
        );
    }

    /// 设备短名判定（title 语义的另一半；全路径形态见 device.rs 测试）。
    #[test]
    fn device_short_name_takes_basename() {
        assert_eq!(device::device_short_name("/dev/ttyUSB0"), "ttyUSB0");
        assert_eq!(
            device::device_short_name("/dev/cu.usbserial-1423"),
            "cu.usbserial-1423"
        );
        assert_eq!(device::device_short_name("ttyACM0"), "ttyACM0");
    }

    /// 轮询读直到出现 `needle`（时序敏感路径不做固定 sleep；提前 EOF/
    /// 异常/超时一律 panic 并带现场）。
    fn read_until(reader: &mut dyn Read, needle: &[u8], timeout: Duration) -> Vec<u8> {
        let deadline = Instant::now() + timeout;
        let mut acc = Vec::new();
        let mut chunk = [0u8; 64];
        while Instant::now() < deadline {
            match reader.read(&mut chunk) {
                Ok(0) => panic!("读端提前 EOF，已收: {acc:?}"),
                Ok(n) => {
                    acc.extend_from_slice(&chunk[..n]);
                    if acc.windows(needle.len()).any(|w| w == needle) {
                        return acc;
                    }
                }
                Err(error) => panic!("意外读错误: {error}，已收: {acc:?}"),
            }
        }
        panic!("读超时未等到 {needle:?}，已收: {acc:?}");
    }
}
