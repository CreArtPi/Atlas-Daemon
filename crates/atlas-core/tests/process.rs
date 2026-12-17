use std::time::Duration;

use atlas_core::process::{ProcessConfig, ProcessSession, StreamKind};

#[test]
fn shell_mode_runs_and_reads_decoded_lines() {
    let cfg = ProcessConfig::shell("echo hello-atlas");
    let mut session = ProcessSession::spawn(&cfg).expect("spawn shell");
    let mut out = Vec::new();
    while let Some(pl) = session.next_line() {
        if pl.stream == StreamKind::Stdout {
            out.push(pl.line.raw);
        }
    }
    let status = session.wait().expect("wait");
    assert!(status.success(), "status={status:?}");
    assert!(out.iter().any(|l| l.contains("hello-atlas")), "out={out:?}");
}

#[test]
fn kill_tree_stops_long_running_process() {
    #[cfg(windows)]
    let cfg = ProcessConfig::shell("ping -n 30 127.0.0.1");
    #[cfg(unix)]
    let cfg = ProcessConfig::shell("sleep 30");
    let mut session = ProcessSession::spawn(&cfg).expect("spawn long-running");
    std::thread::sleep(Duration::from_millis(200));
    session.kill_tree();
    let status = session
        .wait_with_timeout(Duration::from_secs(5))
        .expect("wait");
    assert!(
        status.is_some(),
        "process should have exited after kill_tree"
    );
}
