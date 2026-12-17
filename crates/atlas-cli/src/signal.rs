//! 进程信号 / 控制台中断捕获（Ctrl-C、Ctrl-Break、SIGINT/SIGTERM）。
//!
//! 行为（FR-OPS / 阻塞型事件约束）：安装处理器后，首次（及后续每次）中断信号只做**原子置位**
//! （async-signal-safe），由 `run` 主循环按信号序号各处理一次：调用
//! [`NodeController::request_signal_exit`](atlas_core::controller::NodeController::request_signal_exit)
//! ——服务端运行中先经 `mcdr.server_stop` gate 停止服务端，再经 `mcdr.mcdr_stop` gate 退出节点
//! （`ExitReason::Signal`，退出码 0）；停止或退出被 gate 拒绝/超时时节点继续运行，可再次按
//! Ctrl-C 重试。处理函数不执行 I/O、不打印，避免在信号上下文做不安全操作。
//!
//! 平台实现：
//! - Windows：`SetConsoleCtrlHandler` 捕获 `CTRL_C_EVENT` / `CTRL_BREAK_EVENT` / `CTRL_CLOSE_EVENT` /
//!   `CTRL_LOGOFF_EVENT` / `CTRL_SHUTDOWN_EVENT` 并返回 TRUE（由主循环优雅退出，而不是被系统直接终止）；
//! - Unix：`signal(SIGINT/SIGTERM)` 置位（原型；生产实现可换 `sigaction` 并屏蔽信号窗口）；
//! - 其他平台：安装返回错误，主循环继续（保持默认系统行为）。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

static SIGNAL_RECEIVED: AtomicBool = AtomicBool::new(false);
static SIGNAL_COUNT: AtomicU32 = AtomicU32::new(0);

fn mark_signal() {
    SIGNAL_RECEIVED.store(true, Ordering::SeqCst);
    SIGNAL_COUNT.fetch_add(1, Ordering::SeqCst);
}

/// 是否已收到过中断信号。
pub fn received() -> bool {
    SIGNAL_RECEIVED.load(Ordering::SeqCst)
}

/// 已收到的中断信号次数（主循环据此按次数各处理一次，避免重复触发与忽略后续重试）。
pub fn count() -> u32 {
    SIGNAL_COUNT.load(Ordering::SeqCst)
}

#[cfg(windows)]
mod imp {
    use super::mark_signal;
    use windows_sys::Win32::System::Console::{
        SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT, CTRL_LOGOFF_EVENT,
        CTRL_SHUTDOWN_EVENT,
    };

    unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
            | CTRL_SHUTDOWN_EVENT => {
                mark_signal();
                1 // TRUE：已处理，不调用默认处理器（不直接终止进程）
            }
            _ => 0, // FALSE：交给后续处理器/默认行为
        }
    }

    pub fn install() -> Result<(), String> {
        // SAFETY: 注册进程级控制台处理器；`console_ctrl_handler` 只做原子写，异步安全。
        let ok = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), 1) };
        if ok == 0 {
            Err("SetConsoleCtrlHandler 返回失败".to_owned())
        } else {
            Ok(())
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::mark_signal;

    extern "C" fn unix_signal_handler(_signal: libc::c_int) {
        mark_signal();
    }

    pub fn install() -> Result<(), String> {
        // SAFETY: 安装仅做原子写的信号处理器；原型实现，后续可换 sigaction。
        unsafe {
            libc::signal(libc::SIGINT, unix_signal_handler as libc::sighandler_t);
            libc::signal(libc::SIGTERM, unix_signal_handler as libc::sighandler_t);
        }
        Ok(())
    }
}

#[cfg(not(any(windows, unix)))]
mod imp {
    pub fn install() -> Result<(), String> {
        Err("当前平台不支持中断信号捕获".to_owned())
    }
}

/// 安装中断信号处理器（重复调用幂等；失败时调用方应打印提示并继续以系统默认行为运行）。
pub fn install() -> Result<(), String> {
    imp::install()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_flag_and_count_are_recorded() {
        assert!(!received());
        assert_eq!(count(), 0);
        mark_signal();
        assert!(received());
        assert_eq!(count(), 1);
        mark_signal();
        assert_eq!(count(), 2);
        // 安装处理器本身应成功（实际信号投递由平台与主循环验证）。
        assert!(install().is_ok(), "install failed: {:?}", install());
    }
}
