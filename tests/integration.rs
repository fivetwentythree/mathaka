use mathaka::ingest::{sync_all, SourceConfig};
use mathaka::store::{open_writable, search_memory, sql_memory, ReadOnlyDb, DEFAULT_TIMEOUT_MS};
use mathaka::util::{cross_harness_key, event_content_hash};
use rusqlite::Connection;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use tempfile::TempDir;

fn make_t3_db(path: &Path, user_text: &str, assistant_text: &str, ts: &str) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT NOT NULL, workspace_root TEXT NOT NULL);
         CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL, default_provider TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, deleted_at TEXT);
         CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, role TEXT NOT NULL, streaming INTEGER NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL, search_text TEXT);
         CREATE TABLE orchestration_v2_projection_turn_items (turn_item_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, status TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL);",
    )
    .unwrap();
    conn.execute("INSERT INTO projection_projects VALUES ('p1', 'demo-repo', '/tmp/demo-repo')", []).unwrap();
    conn.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('t1', 'p1', 'Test', 'codex', ?1, ?1, NULL)", [ts]).unwrap();
    let u = serde_json::json!({ "text": user_text }).to_string();
    let a = serde_json::json!({ "text": assistant_text }).to_string();
    conn.execute("INSERT INTO orchestration_v2_projection_messages VALUES ('m1', 't1', 'user', 0, ?1, ?1, ?2, NULL)", [ts, &u]).unwrap();
    conn.execute("INSERT INTO orchestration_v2_projection_messages VALUES ('m2', 't1', 'assistant', 0, ?1, ?1, ?2, NULL)", [ts, &a]).unwrap();
}

#[test]
fn test_idempotency_and_active_writer_safety() {
    let dir = TempDir::new().unwrap();
    let codex_dir = dir.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let jsonl = codex_dir.join("rollout-2026-12-06-11111111-2222-3333-4444-555555555555.jsonl");

    let line1 = r#"{"timestamp":"2026-12-06T10:00:05Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"How do we tune SQLite WAL?"}]}}"#;
    let p1 = r#"{"timestamp":"2026-12-06T10:00:12Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Use journal_mode=WAL"#;
    let p2 = r#" and synchronous=NORMAL."}]}}"#;

    {
        let mut f = fs::File::create(&jsonl).unwrap();
        writeln!(f, "{line1}").unwrap();
        write!(f, "{p1}").unwrap();
    }

    let db_path = dir.path().join("memory.db");
    let mut conn = open_writable(&db_path).unwrap();
    let cfg = SourceConfig { codex_roots: vec![codex_dir], ..Default::default() };

    assert_eq!(sync_all(&mut conn, &cfg).unwrap().events_inserted, 1);
    assert_eq!(sync_all(&mut conn, &cfg).unwrap().events_inserted, 0);

    {
        let mut f = OpenOptions::new().append(true).open(&jsonl).unwrap();
        writeln!(f, "{p2}").unwrap();
    }
    assert_eq!(sync_all(&mut conn, &cfg).unwrap().events_inserted, 1);
    let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap();
    assert_eq!(cnt, 2);

    let s4 = sync_all(&mut conn, &cfg).unwrap();
    assert_eq!(s4.bytes_scanned, 0);
    assert_eq!(s4.events_inserted, 0);
}

#[test]
fn test_cross_harness_deduplication() {
    let dir = TempDir::new().unwrap();
    let shared_u = "Implement BLAKE3 cross-harness deduplication in Rust";
    let shared_a = "Added cross_harness_key with 90s proximity dedup.";

    let t3_path = dir.path().join("statev2.sqlite");
    make_t3_db(&t3_path, shared_u, shared_a, "2026-12-06T10:15:59Z");

    let codex_dir = dir.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("rollout-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl"),
        format!(
            "{}\n{}\n",
            serde_json::json!({"timestamp":"2026-12-06T10:16:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("  {shared_u}  ")}]}}),
            serde_json::json!({"timestamp":"2026-12-06T10:16:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":shared_a}]}})
        ),
    )
    .unwrap();

    let ag_brain = dir.path().join("ag_brain");
    let logs = ag_brain.join("conv-1234/.system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let wrapped = format!("<USER_REQUEST>\n<t3_code_instructions>\nBoilerplate\n</t3_code_instructions>\n<user_request>\n{shared_u}\n</user_request>\n</USER_REQUEST>");
    fs::write(
        logs.join("transcript.jsonl"),
        format!(
            "{}\n{}\n",
            serde_json::json!({"step_index":0,"type":"USER_INPUT","created_at":"2026-12-06T10:16:01Z","content":wrapped}),
            serde_json::json!({"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-06T10:16:05Z","content":shared_a})
        ),
    )
    .unwrap();

    let db_path = dir.path().join("memory.db");
    let mut conn = open_writable(&db_path).unwrap();
    let cfg = SourceConfig {
        t3_db_path: Some(t3_path),
        codex_roots: vec![codex_dir],
        antigravity_brain_dirs: vec![ag_brain],
        ..Default::default()
    };

    let stats = sync_all(&mut conn, &cfg).unwrap();
    assert_eq!(stats.events_parsed, 6);
    assert_eq!(stats.events_inserted, 2);
}

#[test]
fn test_secret_redaction_events_and_fts() {
    let dir = TempDir::new().unwrap();
    let codex_dir = dir.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();

    let secrets = [
        "sk-proj-TestSecretOpenAIKey9876543210abcdef",
        "ghp_TestSecretGitHubToken1234567890abcdef",
        "AKIAIOSFODNN7EXAMPLE",
        "SuperSecretBearerToken9988776655",
        "AIzaSyTestSecretGoogleApiKey1234567890abc",
        "FixtureGenericSecretValue12345",
    ];
    let msg = format!(
        "OPENAI={} GH={} AWS={} GOOG={} Authorization: Bearer {} api_key = '{}'",
        secrets[0], secrets[1], secrets[2], secrets[4], secrets[3], secrets[5]
    );
    fs::write(
        codex_dir.join("secrets.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({"timestamp":"2026-12-06T11:00:00Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":msg}]}})
        ),
    )
    .unwrap();

    let db_path = dir.path().join("memory.db");
    let mut conn = open_writable(&db_path).unwrap();
    sync_all(&mut conn, &SourceConfig { codex_roots: vec![codex_dir], ..Default::default() }).unwrap();

    let ro = ReadOnlyDb::open(&db_path, DEFAULT_TIMEOUT_MS).unwrap();
    let stored: String = ro.conn.query_row("SELECT content FROM events LIMIT 1", [], |r| r.get(0)).unwrap();
    for s in secrets {
        assert!(!stored.contains(s), "leaked in events: {s}");
        assert_eq!(search_memory(&ro, s, None, None, Some(10)).unwrap().count, 0, "leaked in fts: {s}");
    }
    assert!(stored.contains("[REDACTED]"));
}

#[test]
fn test_security_sandbox_and_query_plan() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("memory.db");
    {
        let mut conn = open_writable(&db_path).unwrap();
        let tx = conn.transaction().unwrap();
        for i in 0..300i64 {
            let content = format!("Event {i} discussing sqlite fts5 indexing and rust memory optimization.");
            let ck = cross_harness_key("assistant", &content);
            let h = event_content_hash("codex", "s1", i, 1_796_000_000 + i, &ck);
            tx.execute(
                "INSERT INTO events(session_id,seq,harness,repo,ts,role,kind,content,content_hash) VALUES ('s1',?1,'codex','memory',?2,'assistant','message',?3,?4)",
                rusqlite::params![i, 1_796_000_000 + i, content, h.as_slice()],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let ro = ReadOnlyDb::open(&db_path, DEFAULT_TIMEOUT_MS).unwrap();
    for evil in [
        "DROP TABLE events",
        "INSERT INTO events(session_id,seq,harness,ts,role,kind,content) VALUES ('x',1,'codex',1,'user','message','pwn')",
        "UPDATE events SET content = 'pwned'",
        "DELETE FROM events",
        "ATTACH DATABASE ':memory:' AS evil",
        "PRAGMA journal_mode = DELETE",
        "ALTER TABLE events ADD COLUMN evil TEXT",
    ] {
        assert!(sql_memory(&ro, evil).is_err(), "must reject {evil}");
    }

    let dos = sql_memory(&ro, "SELECT COUNT(*) FROM events a, events b, events c, events d");
    assert!(dos.is_err());
    assert!(dos.unwrap_err().to_lowercase().contains("interrupt"));

    let capped = sql_memory(&ro, "SELECT seq, content FROM events ORDER BY seq").unwrap();
    assert!(capped.row_count <= 50 && capped.truncated);

    let plan = sql_memory(
        &ro,
        "EXPLAIN QUERY PLAN SELECT e.id, e.session_id, e.seq, bm25(events_fts) FROM events_fts JOIN events e ON e.id = events_fts.rowid WHERE events_fts MATCH 'sqlite' ORDER BY bm25(events_fts) LIMIT 20",
    )
    .unwrap();
    let pt = serde_json::to_string(&plan.rows).unwrap();
    assert!(pt.contains("events_fts VIRTUAL TABLE INDEX"));
    assert!(pt.contains("INTEGER PRIMARY KEY"));
    assert!(!pt.contains("SCAN events\""));
}

#[test]
fn test_mcp_stdio_roundtrip() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("memory.db");
    {
        let mut conn = open_writable(&db_path).unwrap();
        let tx = conn.transaction().unwrap();
        let content = "MCP stdio test event: SQLite FTS5 bm25 ranking works cleanly.";
        let ck = cross_harness_key("assistant", content);
        let h = event_content_hash("codex", "mcp-sess-1", 1, 1_796_100_000, &ck);
        tx.execute(
            "INSERT INTO events(session_id,seq,harness,repo,ts,role,kind,content,content_hash) VALUES ('mcp-sess-1',1,'codex','memory',1796100000,'assistant','message',?1,?2)",
            rusqlite::params![content, h.as_slice()],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_mathaka"))
        .arg("mcp")
        .env("MATHAKA_DB", &db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let send_recv = |stdin: &mut std::process::ChildStdin, reader: &mut std::io::BufReader<std::process::ChildStdout>, req: serde_json::Value| -> serde_json::Value {
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };

    // Unsupported future protocolVersion must negotiate down to supported spec version
    let init = send_recv(&mut stdin, &mut reader, serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}));
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

    // Non-2.0 jsonrpc must return -32600 Invalid Request
    let bad = send_recv(&mut stdin, &mut reader, serde_json::json!({"jsonrpc":"1.0","id":2,"method":"ping"}));
    assert_eq!(bad["error"]["code"], -32600);

    writeln!(stdin, "{}", serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"})).unwrap();
    stdin.flush().unwrap();

    let list = send_recv(&mut stdin, &mut reader, serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}));
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 2);

    let search = send_recv(&mut stdin, &mut reader, serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"search_memory","arguments":{"query":"bm25","repo":"memory"}}}));
    assert_eq!(search["result"]["isError"], false);

    let evil = send_recv(&mut stdin, &mut reader, serde_json::json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"sql_memory","arguments":{"sql":"DROP TABLE events"}}}));
    assert_eq!(evil["result"]["isError"], true);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn test_claude_code_ingest_and_dedup() {
    let dir = TempDir::new().unwrap();
    let proj = dir.path().join("claude_projects/demo");
    fs::create_dir_all(&proj).unwrap();
    fs::write(
        proj.join("claude-sess-1.jsonl"),
        format!(
            "{}\n{}\n",
            serde_json::json!({"type":"user","sessionId":"claude-sess-1","cwd":"/tmp/demo","timestamp":"2026-12-06T12:00:05Z","message":{"role":"user","content":"Explain SQLite authorizers"}}),
            serde_json::json!({"type":"assistant","sessionId":"claude-sess-1","cwd":"/tmp/demo","timestamp":"2026-12-06T12:00:10Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"skip"},{"type":"text","text":"Authorizer callbacks inspect prepare-time actions."}]}})
        ),
    )
    .unwrap();

    let db_path = dir.path().join("memory.db");
    let mut conn = open_writable(&db_path).unwrap();
    let cfg = SourceConfig { claude_projects_dirs: vec![dir.path().join("claude_projects")], ..Default::default() };
    assert_eq!(sync_all(&mut conn, &cfg).unwrap().events_inserted, 2);

    let ro = ReadOnlyDb::open(&db_path, DEFAULT_TIMEOUT_MS).unwrap();
    assert_eq!(search_memory(&ro, "authorizer", None, Some("claude"), Some(10)).unwrap().count, 2);
}
