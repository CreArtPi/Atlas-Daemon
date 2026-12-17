//! 子进程接管：shell / exec 两种形态、stdin 并发写、stdout/stderr 行解析、进程树终止。

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::log::encoding::{decode_line_bytes, LineSplitter};
use crate::log::parser::{parse_decoded, LogLine};

/// 启动形态：shell 经系统 shell 解释命令串，exec 直接拉起程序（不经 shell）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnMode {
    Shell,
    Exec,
}

/// 输出流来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Stdout,
    Stderr,
}

/// 一条从 stdout/stderr 读到的、已完成解码与解析的行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeLine {
    pub stream: StreamKind,
    pub line: LogLine,
}

/// 启动配置。
#[derive(Debug, Clone)]
pub struct ProcessConfig {
    pub program: String,
    pub args: Vec<String>,
    pub mode: SpawnMode,
    pub cwd: Option<PathBuf>,
}

impl ProcessConfig {
    /// shell 形态：`program` 作为命令串交给系统 shell（Windows `cmd /C`，其他 `sh -c`）。
    pub fn shell(command: impl Into<String>) -> Self {
        Self {
            program: command.into(),
            args: Vec::new(),
            mode: SpawnMode::Shell,
            cwd: None,
        }
    }

    /// exec 形态：直接拉起 `program`，参数逐个传入，不经 shell。
    pub fn exec(
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            mode: SpawnMode::Exec,
            cwd: None,
        }
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }
}

enum StdinMsg {
    Line(String),
    Close,
}

/// 一个被接管的子进程会话。
///
/// 生命周期：`spawn` → `send_line` / `next_line` → `kill_tree` 或等待自然退出。
/// `Drop` 会终止整棵进程树，避免测试或异常路径留下残留进程。
pub struct ProcessSession {
    child: Child,
    pid: u32,
    tree: Option<tree::Tree>,
    stdin_tx: Sender<StdinMsg>,
    lines_rx: Receiver<PipeLine>,
    reader_threads: Vec<JoinHandle<()>>,
}

fn build_command(cfg: &ProcessConfig) -> Command {
    let mut cmd = match cfg.mode {
        SpawnMode::Shell => {
            let cmdline = if cfg.args.is_empty() {
                cfg.program.clone()
            } else {
                format!("{} {}", cfg.program, cfg.args.join(" "))
            };
            #[cfg(windows)]
            {
                let mut c = Command::new("cmd.exe");
                c.arg("/C").arg(cmdline);
                c
            }
            #[cfg(unix)]
            {
                let mut c = Command::new("sh");
                c.arg("-c").arg(cmdline);
                c
            }
        }
        SpawnMode::Exec => {
            let mut c = Command::new(&cfg.program);
            c.args(&cfg.args);
            c
        }
    };
    if let Some(cwd) = &cfg.cwd {
        cmd.current_dir(cwd);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 子进程自成一个进程组，pgid = pid，终止时用 killpg 覆盖整棵树。
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 子进程自成进程组（CREATE_NEW_PROCESS_GROUP）：控制台 Ctrl-C/Ctrl-Break 不直接送达
        // 被托管服务端，由节点经 `server_stop_command` 优雅停止（与 Unix `process_group(0)` 对齐；
        // 服务端随节点退出由 Job Object `KILL_ON_JOB_CLOSE` 兜底）。
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    cmd
}

fn spawn_reader<R: Read + Send + 'static>(
    mut reader: R,
    stream: StreamKind,
    tx: Sender<PipeLine>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut splitter = LineSplitter::new();
        let mut buf = [0u8; 8192];
        let emit = |bytes: &[u8]| {
            let d = decode_line_bytes(bytes);
            let line = parse_decoded(&d.text, d.encoding, d.had_errors);
            let _ = tx.send(PipeLine { stream, line });
        };
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    for line in splitter.push(&buf[..n]) {
                        emit(&line);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if let Some(line) = splitter.finish() {
            if !line.is_empty() {
                emit(&line);
            }
        }
    })
}

impl ProcessSession {
    /// 启动子进程并把整棵进程树纳入管理。
    pub fn spawn(cfg: &ProcessConfig) -> io::Result<Self> {
        let mut child = build_command(cfg).spawn()?;
        let pid = child.id();

        // 把子进程放进 Job Object / 进程组；对瞬间退出的短命令，attach 可能因进程已退出而失败。
        let mut tree = None;
        if let Ok(t) = tree::Tree::attach(pid) {
            tree = Some(t);
        } else if child.try_wait()?.is_none() {
            // 子进程仍活着却挂不上：立即清理，避免留下不受控的进程。
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(format!(
                "failed to attach process tree management for pid {pid}"
            )));
        }

        let mut stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");

        let (line_tx, lines_rx) = mpsc::channel::<PipeLine>();
        let mut reader_threads = Vec::with_capacity(2);
        reader_threads.push(spawn_reader(stdout, StreamKind::Stdout, line_tx.clone()));
        reader_threads.push(spawn_reader(stderr, StreamKind::Stderr, line_tx));

        let (stdin_tx, stdin_rx) = mpsc::channel::<StdinMsg>();
        thread::spawn(move || {
            for msg in stdin_rx {
                match msg {
                    StdinMsg::Line(line) => {
                        if writeln!(stdin, "{line}").is_err() {
                            break;
                        }
                        if stdin.flush().is_err() {
                            break;
                        }
                    }
                    StdinMsg::Close => break,
                }
            }
            // 退出时丢弃 stdin，向子进程发出 EOF。
        });

        Ok(Self {
            child,
            pid,
            tree,
            stdin_tx,
            lines_rx,
            reader_threads,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// 取一个 stdin 发送端，可在多个线程中并发使用；通道保证写入串行化。
    pub fn stdin_sender(&self) -> Sender<String> {
        let (tx, rx) = mpsc::channel::<String>();
        let inner = self.stdin_tx.clone();
        // 桥接线程把公开的 Sender<String> 接到内部的 StdinMsg 通道。
        thread::spawn(move || {
            for line in rx {
                if inner.send(StdinMsg::Line(line)).is_err() {
                    break;
                }
            }
        });
        tx
    }

    /// 发送一行到子进程 stdin（不包含换行符，写入时补 `\n`）。
    pub fn send_line(&self, line: impl Into<String>) -> bool {
        self.stdin_tx.send(StdinMsg::Line(line.into())).is_ok()
    }

    /// 关闭 stdin，让子进程读到 EOF。
    pub fn close_stdin(&self) {
        let _ = self.stdin_tx.send(StdinMsg::Close);
    }

    /// 阻塞读取下一条输出行；两个输出流都关闭后返回 `None`。
    pub fn next_line(&self) -> Option<PipeLine> {
        self.lines_rx.recv().ok()
    }

    /// 带超时读取下一条输出行。
    pub fn next_line_timeout(&self, timeout: Duration) -> Option<PipeLine> {
        self.lines_rx.recv_timeout(timeout).ok()
    }

    pub fn try_next_line(&self) -> Option<PipeLine> {
        self.lines_rx.try_recv().ok()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    /// 等待子进程退出并返回退出状态。
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }

    /// 在超时内等待子进程退出；超时返回 `None`（进程仍在运行）。
    pub fn wait_with_timeout(&mut self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(Some(status));
            }
            if start.elapsed() >= timeout {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// 等待输出读取线程结束（通常在子进程退出后调用）。
    pub fn join_readers(&mut self) {
        for handle in self.reader_threads.drain(..) {
            let _ = handle.join();
        }
    }

    /// 强制终止整棵进程树（含孙进程），并等待直接子进程结束。
    pub fn kill_tree(&mut self) {
        if let Some(tree) = &self.tree {
            tree.kill();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ProcessSession {
    fn drop(&mut self) {
        if let Some(tree) = &self.tree {
            tree.kill();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
mod tree {
    use std::io;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// Windows Job Object：子进程加入 job，KILL_ON_JOB_CLOSE 保证句柄关闭即清理。
    pub struct Tree {
        job: HANDLE,
    }

    // 安全：HANDLE 仅在所属会话内使用，Drop 时关闭。
    unsafe impl Send for Tree {}

    impl Tree {
        pub fn attach(pid: u32) -> io::Result<Self> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    CloseHandle(job);
                    return Err(io::Error::last_os_error());
                }
                let process = OpenProcess(
                    PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                );
                if process.is_null() {
                    CloseHandle(job);
                    return Err(io::Error::last_os_error());
                }
                let ok = AssignProcessToJobObject(job, process);
                CloseHandle(process);
                if ok == 0 {
                    CloseHandle(job);
                    return Err(io::Error::last_os_error());
                }
                Ok(Self { job })
            }
        }

        pub fn kill(&self) {
            unsafe {
                TerminateJobObject(self.job, 1);
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            if !self.job.is_null() {
                unsafe {
                    CloseHandle(self.job);
                }
            }
        }
    }
}

#[cfg(unix)]
mod tree {
    use std::io;

    /// Unix 进程组：启动时 setsid/process_group(0)，终止时 killpg 覆盖整棵树。
    pub struct Tree {
        pgid: i32,
    }

    impl Tree {
        pub fn attach(pid: u32) -> io::Result<Self> {
            Ok(Self { pgid: pid as i32 })
        }

        pub fn kill(&self) {
            unsafe {
                libc::killpg(self.pgid, libc::SIGKILL);
            }
        }
    }
}
