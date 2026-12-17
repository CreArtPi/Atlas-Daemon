use atlas_s0_proc_parse::encoding::{
    decode_line_bytes, decode_stream, DetectedEncoding, LineSplitter,
};

#[test]
fn utf8_line_is_detected_as_utf8() {
    let d = decode_line_bytes("中文 utf8 行".as_bytes());
    assert_eq!(d.text, "中文 utf8 行");
    assert_eq!(d.encoding, DetectedEncoding::Utf8);
    assert!(!d.had_errors);
}

#[test]
fn gbk_line_decodes_losslessly() {
    // GBK: 你好 = C4 E3 BA C3
    let d = decode_line_bytes(&[0xC4, 0xE3, 0xBA, 0xC3]);
    assert_eq!(d.text, "你好");
    assert_eq!(d.encoding, DetectedEncoding::Gb18030);
    assert!(!d.had_errors);
}

#[test]
fn mixed_stream_is_detected_per_line() {
    let mut bytes = Vec::new();
    bytes.extend_from_slice("utf8 中文\n".as_bytes());
    bytes.extend_from_slice(&[0xC4, 0xE3, 0xBA, 0xC3]); // 你好 (GBK)
    bytes.push(b'\n');
    bytes.extend_from_slice(b"ascii line\r\n");
    bytes.extend_from_slice(b"no trailing newline");
    let lines = decode_stream(&bytes);
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0].text, "utf8 中文");
    assert_eq!(lines[0].encoding, DetectedEncoding::Utf8);
    assert_eq!(lines[1].text, "你好");
    assert_eq!(lines[1].encoding, DetectedEncoding::Gb18030);
    assert_eq!(lines[2].text, "ascii line");
    assert_eq!(lines[3].text, "no trailing newline");
}

#[test]
fn crlf_and_lf_are_both_accepted() {
    let lines = decode_stream(b"a\r\nb\nc\r\nd");
    let texts: Vec<_> = lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(texts, vec!["a", "b", "c", "d"]);
}

#[test]
fn invalid_bytes_are_lossy_and_flagged() {
    let d = decode_line_bytes(&[0xFF, 0xFE, 0xFD]);
    assert_eq!(d.encoding, DetectedEncoding::Lossy);
    assert!(d.had_errors);
    assert!(!d.text.is_empty());
}

#[test]
fn utf8_bom_is_stripped() {
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice("hello".as_bytes());
    let d = decode_line_bytes(&bytes);
    assert_eq!(d.text, "hello");
    assert_eq!(d.encoding, DetectedEncoding::Utf8);
}

#[test]
fn line_splitter_handles_chunk_boundaries() {
    let mut s = LineSplitter::new();
    assert!(s.push(b"hel").is_empty());
    assert_eq!(s.push(b"lo\nwor"), vec![b"hello".to_vec()]);
    assert_eq!(s.push(b"ld\r\n"), vec![b"world".to_vec()]);
    assert!(s.push(b"tail").is_empty());
    assert_eq!(s.finish(), Some(b"tail".to_vec()));
    assert_eq!(s.finish(), None);
}
