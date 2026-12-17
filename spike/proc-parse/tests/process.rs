use std::time::{Duration, Instant};

use atlas_s0_proc_parse::process::{ProcessConfig, ProcessSession, StreamKind};

fn probe_bin() -> String {
    env!("CARGO_BIN_EXE_atlas-s0-proc-parse").to_owned()
}

#[test]
fn shell_mode_runs_and_reads_output() {
    let cfg = ProcessConfig::shell("echo hello-s0");
    let mut session = ProcessSession::spawn(&cfg).expect("spawn shell");
    let mut out = Vec::new();
    while let Some(pl) = session.next_line() {
        if pl.stream == StreamKind::Stdout {
            out.push(pl.line.raw);
        }
    }
    let status = session.wait().expect("wait");
    assert!(status.success(), "status={status:?}");
    assert!(out.iter().any(|l| l.contains("hello-s0")), "out={out:?}");
}

#[test]
fn exec_mode_and_concurrent_stdin_writes() {
    let cfg = ProcessConfig::exec(probe_bin(), ["xecho"]);
    let session = ProcessSession::spawn(&cfg).expect("spawn xecho");

    let mut handles = Vec::new();
    for t in 0..4 {
        let tx = session.stdin_sender();
        handles.push(std::thread::spawn(move || {
            for i in 0..25 {
                assert!(tx.send(format!("t{t}-{i}")).is_ok(), "stdin channel closed");
            }
        }));
    }
    for h in handles {
        h.join().expect("sender thread");
    }
    session.close_stdin();

    let mut got = Vec::new();
    while let Some(pl) = session.next_line() {
        if pl.stream == StreamKind::Stdout && pl.line.raw.starts_with("echo:") {
            got.push(pl.line.raw);
        }
    }
    let mut session = session;
    let status = session.wait().expect("wait");
    assert!(status.success(), "status={status:?}");
    got.sort();
    assert_eq!(got.len(), 100, "got={got:?}");
    for t in 0..4 {
        for i in 0..25 {
            assert!(got.contains(&format!("echo:t{t}-{i}")), "missing t{t}-{i}");
        }
    }
}

#[test]
fn mixed_utf8_and_gbk_output_is_decoded() {
    let cfg = ProcessConfig::exec(probe_bin(), ["xecho", "--mixed"]);
    let session = ProcessSession::spawn(&cfg).expect("spawn xecho --mixed");
    session.close_stdin();
    let mut texts = Vec::new();
    while let Some(pl) = session.next_line() {
        if pl.stream == StreamKind::Stdout {
            texts.push(pl.line.raw);
        }
    }
    let mut session = session;
    let _ = session.wait().expect("wait");
    assert!(texts.iter().any(|t| t == "utf8-中文"), "texts={texts:?}");
    assert!(texts.iter().any(|t| t == "gbk-中文"), "texts={texts:?}");
}

#[test]
fn kill_tree_terminates_descendant_process() {
    let cfg = ProcessConfig::exec(probe_bin(), ["xecho", "--spawn-child"]);
    let mut session = ProcessSession::spawn(&cfg).expect("spawn xecho --spawn-child");

    let mut child_pid: Option<u32> = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(pl) = session.next_line_timeout(Duration::from_millis(200)) {
            if let Some(rest) = pl.line.raw.strip_prefix("CHILD ") {
                if let Ok(pid) = rest.trim().parse::<u32>() {
                    child_pid = Some(pid);
                    break;
                }
            }
        }
    }
    let child_pid = child_pid.expect("expected CHILD <pid> from xecho");
    assert!(
        pid_alive(child_pid),
        "descendant {child_pid} should be alive before kill"
    );

    session.kill_tree();

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if !pid_alive(child_pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !pid_alive(child_pid),
        "descendant {child_pid} still alive after kill_tree"
    );
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &filter, "/FO", "CSV", "/NH"])
        .output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")),
        Err(_) => false,
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}
