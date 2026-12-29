//! MockPort（docs/serial-design.md §9.1）：内存回环 + 可编程错误注入的
//! [`PortHandle`] 测试实现。仅测试编译；全链路无硬件。
//!
//! 行为保真口径（对本设计最关键的两条）：
//! - **空缓冲回 `TimedOut`，绝不回 `Ok(0)`**——配置超时后的真实串口就是
//!   回 TimedOut，读端装饰器据此内部重试；`Ok(0)` 是 EOF 语义，mock 若
//!   图省事回 Ok(0) 会把「超时误判 EOF」这个最易错的点测成假绿；
//! - `write_hang` 用 `thread::park` 永久挂起模拟硬件流控停摆（线缆缺
//!   CTS 线时真实 `write_all` 可无限期阻塞），钉住写线程桥的存在意义。

use super::PortHandle;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 可编程内部状态（所有 fd 克隆共享一份——真实串口的 fd dup 同理）。
#[derive(Default)]
struct MockInner {
    /// 回环缓冲：write 推入 → read 弹出（write→read 方向，模拟环回插头）。
    loopback: VecDeque<u8>,
    /// 按次消费的 read 错误注入（优先于回环数据判定）。
    read_errors: VecDeque<io::Error>,
    /// 按次消费的 write 错误注入。
    write_errors: VecDeque<io::Error>,
    /// 硬件流控停摆模拟：置位后 write 永久挂起。
    write_hang: bool,
    /// 空缓冲时的静默时长（模拟真实串口的超时等待窗口），随后回 TimedOut。
    idle_timeout_sleep: Duration,
}

/// 内存回环端口。`Clone` = 共享同一份内部状态的第二个「fd」。
#[derive(Clone, Default)]
pub(crate) struct MockPort {
    inner: Arc<Mutex<MockInner>>,
}

impl MockPort {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 注入下次 read 返回的错误（按次消费；模拟拔线 EIO 等）。
    pub(crate) fn push_read_error(&self, error: io::Error) {
        self.inner.lock().unwrap().read_errors.push_back(error);
    }

    /// 注入下次 write 返回的错误（按次消费；模拟写方向拔线）。
    pub(crate) fn push_write_error(&self, error: io::Error) {
        self.inner.lock().unwrap().write_errors.push_back(error);
    }

    /// 开关 write 永久挂起（硬件流控停摆模拟）。
    pub(crate) fn set_write_hang(&self, hang: bool) {
        self.inner.lock().unwrap().write_hang = hang;
    }

    /// 设置空缓冲静默时长（控制测试节奏，默认 0 = 立即回 TimedOut）。
    pub(crate) fn set_idle_timeout_sleep(&self, sleep: Duration) {
        self.inner.lock().unwrap().idle_timeout_sleep = sleep;
    }
}

impl Read for MockPort {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // 锁只在取数瞬间持有：静默睡眠不占锁，读写两线程不互堵。
        let mut inner = self.inner.lock().unwrap();
        if let Some(error) = inner.read_errors.pop_front() {
            return Err(error);
        }
        let n = inner.loopback.len().min(buf.len());
        if n > 0 {
            for slot in buf.iter_mut().take(n) {
                *slot = inner.loopback.pop_front().expect("长度已核对");
            }
            return Ok(n);
        }
        let sleep = inner.idle_timeout_sleep;
        drop(inner);
        if sleep > Duration::ZERO {
            std::thread::sleep(sleep);
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "mock 空缓冲（硬件静默期）",
        ))
    }
}

impl Write for MockPort {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let hang = {
                let mut inner = self.inner.lock().unwrap();
                if inner.write_hang {
                    true // 先放锁再挂起，别把状态锁一起拖进 park
                } else if let Some(error) = inner.write_errors.pop_front() {
                    return Err(error);
                } else {
                    inner.loopback.extend(buf.iter().copied());
                    return Ok(buf.len());
                }
            };
            if hang {
                // 模拟流控停摆：永久挂起。park 可能虚假唤醒，循环复查
                // write_hang 兜住（无人 unpark，常态是挂到进程退出）。
                std::thread::park();
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl PortHandle for MockPort {
    /// 克隆 = 共享同一份回环/注入状态的新句柄（fd dup 的内存等价物）。
    fn try_clone(&self) -> io::Result<Box<dyn PortHandle>> {
        Ok(Box::new(self.clone()))
    }
}
