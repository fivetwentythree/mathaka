use mathaka::browser::{
    read_native_message, run_native_host_io, validate_extension_id, write_native_message,
    DEFAULT_EXTENSION_ID,
};
use mathaka::store::{search_memory, ReadOnlyDb, DEFAULT_TIMEOUT_MS};
use serde_json::{json, Value};
use std::io::Cursor;
use tempfile::tempdir;

fn roundtrip(
    messages: &[Value],
    db_path: &std::path::Path,
    spool_root: &std::path::Path,
) -> Vec<Value> {
    let mut input = Vec::new();
    for m in messages {
        write_native_message(&mut input, m).expect("frame request");
    }
    let mut reader = Cursor::new(input);
    let mut output = Vec::new();
    run_native_host_io(&mut reader, &mut output, db_path, spool_root).expect("run native host");

    let mut out_reader = Cursor::new(output);
    let mut responses = Vec::new();
    while let Some(v) = read_native_message(&mut out_reader).expect("read response") {
        responses.push(v);
    }
    responses
}

#[test]
fn native_host_ping_sync_append_rewrite_and_redaction() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("memory.db");
    let spool = dir.path().join("browser");

    // 1. Ping + initial 2-turn chat with an embedded secret
    let resps = roundtrip(
        &[
            json!({"type": "ping"}),
            json!({
                "type": "sync_chat",
                "chat_id": "abc123_chat",
                "title": "Brave Native Bridge",
                "url": "https://gemini.google.com/app/abc123_chat",
                "turns": [
                    {"role": "user", "content": "How do we wire native messaging? token=ghp_1234567890abcdef1234567890abcdef1234", "ts": 1700000100},
                    {"role": "assistant", "content": "Use 4-byte little-endian length framing over stdio.", "ts": 1700000105}
                ]
            }),
        ],
        &db_path,
        &spool,
    );
    assert_eq!(resps.len(), 2);
    assert_eq!(resps[0]["ok"], true);
    assert_eq!(resps[1]["ok"], true);
    assert_eq!(resps[1]["written"], 2);
    assert_eq!(resps[1]["rewritten"], false);
    assert_eq!(resps[1]["synced_events"], 2);

    // 2. Identical resync should be a no-op
    let noop = roundtrip(
        &[json!({
            "type": "sync_chat",
            "chat_id": "abc123_chat",
            "title": "Brave Native Bridge",
            "turns": [
                {"role": "user", "content": "How do we wire native messaging? token=ghp_1234567890abcdef1234567890abcdef1234", "ts": 1700000999},
                {"role": "assistant", "content": "Use 4-byte little-endian length framing over stdio.", "ts": 1700000999}
            ]
        })],
        &db_path,
        &spool,
    );
    assert_eq!(noop[0]["ok"], true);
    assert_eq!(noop[0]["written"], 0);
    assert_eq!(noop[0]["synced_events"], 0);

    // 3. Pure append (3rd turn) should append incrementally
    let appended = roundtrip(
        &[json!({
            "type": "sync_chat",
            "chat_id": "abc123_chat",
            "title": "Brave Native Bridge",
            "turns": [
                {"role": "user", "content": "How do we wire native messaging? token=ghp_1234567890abcdef1234567890abcdef1234", "ts": 1700000999},
                {"role": "assistant", "content": "Use 4-byte little-endian length framing over stdio.", "ts": 1700000999},
                {"role": "user", "content": "Does Brave Shields block native messaging?", "ts": 1700000200}
            ]
        })],
        &db_path,
        &spool,
    );
    assert_eq!(appended[0]["ok"], true);
    assert_eq!(appended[0]["written"], 1);
    assert_eq!(appended[0]["rewritten"], false);
    assert_eq!(appended[0]["synced_events"], 1);

    // 4. Regenerated/edited 2nd turn should trigger atomic rewrite and purge stale row
    let rewritten = roundtrip(
        &[json!({
            "type": "sync_chat",
            "chat_id": "abc123_chat",
            "title": "Brave Native Bridge",
            "turns": [
                {"role": "user", "content": "How do we wire native messaging? token=ghp_1234567890abcdef1234567890abcdef1234", "ts": 1700000999},
                {"role": "assistant", "content": "Updated answer: use stdio NativeMessagingHosts JSON.", "ts": 1700000250},
                {"role": "user", "content": "Does Brave Shields block native messaging?", "ts": 1700000200}
            ]
        })],
        &db_path,
        &spool,
    );
    assert_eq!(rewritten[0]["ok"], true);
    assert_eq!(rewritten[0]["rewritten"], true);

    // Verify FTS5 search, harness filter, redaction, and exact 3-row count (no stale duplicates)
    let ro = ReadOnlyDb::open(&db_path, DEFAULT_TIMEOUT_MS).unwrap();
    let count: i64 = ro
        .conn
        .query_row("SELECT COUNT(*) FROM events WHERE harness = 'gemini_web'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 3);

    let hit = search_memory(&ro, "NativeMessagingHosts", None, Some("gemini_web"), Some(10)).unwrap();
    assert_eq!(hit.count, 1);
    assert_eq!(hit.hits[0].session_id, "gemini:abc123_chat");

    let stale = search_memory(&ro, "little-endian", None, Some("gemini_web"), Some(10)).unwrap();
    assert_eq!(stale.count, 0, "regenerated reply must purge previous draft");

    let secret = search_memory(&ro, "ghp_1234567890abcdef", None, None, Some(10)).unwrap();
    assert_eq!(secret.count, 0, "secrets pasted in Gemini web must be redacted");

    let title_hit = search_memory(&ro, "Brave Native Bridge", None, Some("gemini_web"), Some(10)).unwrap();
    assert_eq!(title_hit.count, 1, "chat title should be searchable");
}

#[test]
fn native_host_rejects_path_traversal_and_invalid_ext_ids() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("memory.db");
    let spool = dir.path().join("browser");

    let resps = roundtrip(
        &[json!({
            "type": "sync_chat",
            "chat_id": "../../etc/passwd",
            "turns": [{"role": "user", "content": "hi"}]
        })],
        &db_path,
        &spool,
    );
    assert_eq!(resps[0]["ok"], false);
    assert!(!spool.exists());

    assert!(validate_extension_id(DEFAULT_EXTENSION_ID).is_ok());
    assert!(validate_extension_id("not-a-valid-id").is_err());
    assert!(validate_extension_id("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
}
