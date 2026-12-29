//! LaterTerm 会话抽象层。
//!
//! [`TerminalSession`] 是本地 PTY、SSH 远程与串口设备的共同契约：终端视图
//! （laterterm-termview）只面向本 trait 编程，「远程」不是另一个功能，
//! 只是换了 backend 的同一个终端（见 docs/architecture.md）。
//!
//! 本 crate 刻意保持零第三方依赖（纯 std），保证 SSH/编码/trzsz 等后续
//! 扩展不会把传输实现细节泄漏进视图层。

use std::io::{self, Read, Write};

/// 会话后端类型。
///
/// **加变体核对纪律**（docs/serial-design.md §5.3，切片 1 实测复核）：全仓
/// 对本枚举**不存在穷尽 match**——唯一比较点是 view.rs:2922 的 `!= Local`，
/// 其余皆为实现方返回构造，因此加变体后编译器不会逼出任何错误，语义核对
/// 义务在人。`Serial` 变体的逐点核对结论（均已实读源码确认，零改动即正确）：
/// - **cwd 门控**（view.rs:2919-2926）：`!= Local` 一律返回 None——串口
///   无 cwd 语义，自动不参与本地 cwd 继承；
/// - **装饰器转发**：TransferWrappedSession（workspace.rs:20796）、
///   FlowSession（workspace.rs:21080）、AuditSession（audit.rs:188）的
///   `backend()` 都是 `self.inner.backend()` 透传——SerialSession 装配
///   wrap_session 双层包装后返回值自动正确（设计文档把 workspace.rs:21080
///   记作 AuditSession，实为 FlowSession 工作流装饰器，AuditSession 在
///   audit.rs:188；两处转发语义相同，不影响结论）；
/// - **SSH 徽标**：标签/选择会话按 `pane.ssh_link.is_some()` 判别
///   （workspace.rs:15262-15265、8783）——串口窗格不挂 SshLink，显示为
///   普通终端（v1 接受：标题即设备短名，辨识够用；「TTY」徽标列切片 5）；
/// - **断线自动重连**：ReconnectState 必持 SshLink（workspace.rs:426-432）
///   且仅 SSH 连接流构造之——串口窗格天然不进重连流程（§1 非目标：
///   串口重连 = 重新打开设备，不做自动重连）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// 本地 PTY（laterterm-local）。
    Local,
    /// SSH 远程会话（laterterm-ssh）。
    Ssh,
    /// 串口设备会话（laterterm-serial，切片 2 落地实现）。
    Serial,
}

/// 会话的字节流，由 [`TerminalSession::take_streams`] 一次性移交给视图。
///
/// reader 供视图的读泵线程阻塞读取（EOF 即会话结束信号）；
/// writer 供键盘输入与命令面板下发。
pub struct SessionStreams {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
}

/// 关闭二次确认探测到的「运行中进程」。
///
/// `name` 为探测到的进程名（如 `sleep`、`vim`）；仅用于弹窗如实展示，
/// 不承担精确诊断职责。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningProcess {
    /// 进程名（/proc 口径的 comm；读不到时由实现方给「未知进程」占位）。
    pub name: String,
}

/// 共享 /proc 快照的单条进程记录（`/proc/<pid>/stat` 的前几个字段 + comm）。
///
/// 纯数据、无平台依赖：trait 签名在任意平台编译，快照槽在非 Linux 下恒 None。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    /// 进程状态字符（如 `R`/`S`/`Z`）；`Z` = 僵尸，探测时排除。
    pub state: char,
    /// 进程名（stat 第 2 字段，内核截 15 字符）。
    pub comm: String,
}

/// 一次关闭请求共享的 /proc 全表快照。
///
/// 由首个需要子树判据（判据 b2）的会话惰性建立、同一请求内的其余窗格
/// 复用——N 个空闲窗格的窗口关闭至多一次全表扫描，而非每窗格一遍。
#[derive(Clone, Debug, Default)]
pub struct ProcessSnapshot {
    pub entries: Vec<ProcEntry>,
}

/// 终端会话契约。
///
/// 实现方保证：`resize`/`kill` 线程安全且 `kill` 幂等；`take_streams`
/// 只能成功一次（防止双读者把字节流分裂），二次调用返回错误。
pub trait TerminalSession: Send + Sync {
    /// 后端标识（状态行/徽标展示用）。
    fn backend(&self) -> BackendKind;

    /// 会话初始标题（如 shell 名；运行期标题仍以 OSC 0/2 上报为准）。
    fn title(&self) -> String;

    /// 一次性取出会话的字节流。
    fn take_streams(&self) -> io::Result<SessionStreams>;

    /// 视口尺寸变化。本地 = PTY resize；SSH = 窗口变更请求。
    ///
    /// 像素尺寸（格子数 × 单格像素）必须透传：TIOCSWINSZ 的 `ws_xpixel/
    /// ws_ypixel` 为 0 时，依赖像素密度计算绘制内容的应用（堡垒机二维码、
    /// 图片协议等）会误判窗口尺寸而拒绝渲染。
    fn resize(&self, cols: u16, rows: u16, pixel_width: u16, pixel_height: u16) -> io::Result<()>;

    /// 请求终止会话（幂等）。
    fn kill(&self);

    /// 探测会话内是否有「运行中」的前台/子进程（关闭二次确认用）。
    ///
    /// 返回 `None` = 无运行中进程 **或** 探测不可用/不可判定——调用方一律
    /// 视为无需确认直接放行（关闭优先于误拦截）。默认实现恒 `None`：
    /// 不覆写的后端（如 SSH 远程，进程表在远端）天然降级为不确认。
    ///
    /// `snapshot` 是调用方持有的共享 /proc 快照槽：实现方按需惰性建立
    /// （`get_or_insert_with`），同一次关闭请求内的多个窗格复用同一份，
    /// 把全表扫描收敛到每请求至多一次。
    fn probe_running(&self, snapshot: &mut Option<ProcessSnapshot>) -> Option<RunningProcess> {
        // 触碰参数防止未用告警；默认实现不读快照。
        let _ = snapshot;
        None
    }

    /// 会话是否为「非预期退出」——连接层死亡而非用户主动退出/关闭。
    ///
    /// 判别语义由后端自定义（本地 PTY 无从区分，默认恒 false，shell exit 是
    /// 正常生命周期）；SSH 覆写：网络线程在两处连接层死亡路径置位——
    /// channel `wait()` 返回 None（russh 0.65 channels/mod.rs：None = 通道/
    /// 连接已关闭）与 window_change 失败；`Eof|Close` = 远端 shell 正常退出
    /// （用户 exit / 优雅踢下线）不置位，协议层无法与 exit 区分，如实接受。
    /// 写任务失败不是判别点（它只自行退出，该路径由 wait None 迟到兜住，
    /// keepalive 30s×3 把检测期封顶约 90s）。
    ///
    /// **装饰器纪律**：默认方法不会自动穿透包装层，`TransferWrappedSession`
    /// 与 `AuditSession` 必须显式转发——漏转发则静默恒 false、重连永不触发。
    fn exit_unexpected(&self) -> bool {
        false
    }
}
