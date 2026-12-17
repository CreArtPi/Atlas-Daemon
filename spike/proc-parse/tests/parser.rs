use atlas_s0_proc_parse::encoding::{decode_line_bytes, DetectedEncoding};
use atlas_s0_proc_parse::parser::{parse_decoded, parse_stream, LogLevel};

#[test]
fn parses_vanilla_info_line() {
    let d = decode_line_bytes(
        b"[12:34:56] [Server thread/INFO]: Done (1.234s)! For help, type \"help\"",
    );
    let l = parse_decoded(&d.text, d.encoding, d.had_errors);
    assert_eq!(l.timestamp.as_deref(), Some("12:34:56"));
    assert_eq!(l.thread.as_deref(), Some("Server thread"));
    assert_eq!(l.level, LogLevel::Info);
    assert_eq!(l.message, "Done (1.234s)! For help, type \"help\"");
    assert_eq!(
        l.raw,
        "[12:34:56] [Server thread/INFO]: Done (1.234s)! For help, type \"help\""
    );
}

#[test]
fn parses_level_only_prefix() {
    let d = decode_line_bytes(b"[12:00:00] [WARN]: lagging");
    let l = parse_decoded(&d.text, d.encoding, d.had_errors);
    assert_eq!(l.timestamp.as_deref(), Some("12:00:00"));
    assert_eq!(l.thread, None);
    assert_eq!(l.level, LogLevel::Warn);
    assert_eq!(l.message, "lagging");
}

#[test]
fn malformed_line_keeps_raw_text() {
    let d = decode_line_bytes(b"this is not a standard log line");
    let l = parse_decoded(&d.text, d.encoding, d.had_errors);
    assert_eq!(l.timestamp, None);
    assert_eq!(l.thread, None);
    assert_eq!(l.level, LogLevel::Unknown);
    assert_eq!(l.message, "this is not a standard log line");
    assert_eq!(l.raw, "this is not a standard log line");
}

#[test]
fn non_time_bracket_is_not_treated_as_timestamp() {
    let d = decode_line_bytes(b"[Server] something happened");
    let l = parse_decoded(&d.text, d.encoding, d.had_errors);
    assert_eq!(l.timestamp, None);
    assert_eq!(l.message, "[Server] something happened");
}

#[test]
fn gbk_line_in_stream_is_parsed() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"[12:00:00] [Server thread/INFO]: Player1 joined the game\n");
    let (cow, _, _) =
        encoding_rs::GB18030.encode("[12:00:01] [Server thread/INFO]: 玩家1 加入了游戏\n");
    bytes.extend_from_slice(&cow);
    let lines = parse_stream(&bytes);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].message, "Player1 joined the game");
    assert_eq!(lines[1].message, "玩家1 加入了游戏");
    assert_eq!(lines[1].encoding, DetectedEncoding::Gb18030);
    assert_eq!(lines[1].level, LogLevel::Info);
    assert_eq!(lines[1].timestamp.as_deref(), Some("12:00:01"));
}

#[test]
fn long_line_is_kept_intact() {
    let msg = "x".repeat(100_000);
    let line = format!("[12:00:00] [Server thread/INFO]: {msg}\n");
    let lines = parse_stream(line.as_bytes());
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].message.len(), 100_000);
    assert_eq!(lines[0].message, msg);
}

#[test]
fn empty_lines_are_preserved() {
    let lines = parse_stream(b"\n\n");
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].raw, "");
    assert_eq!(lines[0].message, "");
}
