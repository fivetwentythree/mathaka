//! One regression test per bug from the second review, plus the core invariant:
//! an incrementally maintained index always equals a fresh rebuild of the same sources.

use mathaka::ingest::{sync_all, SourceConfig};
use mathaka::store::{open_writable, search_memory, sql_memory, ReadOnlyDb, DEFAULT_TIMEOUT_MS, MAX_OUTPUT_BYTES};
use mathaka::util::{parse_iso8601_secs, sanitize_message, sanitize_tool_output, MAX_MESSAGE_BYTES};
use proptest::prelude::*;
use rusqlite::Connection;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};
use tempfile::TempDir;

fn ts_at(secs: u64) -> String {
    let d = secs % 50_000;
    format!("2026-12-06T{:02}:{:02}:{:02}Z", 10 + d / 3600, (d % 3600) / 60, d % 60)
}

fn codex_msg(ts: &str, role: &str, text: &str) -> String {
    serde_json::json!({"timestamp": ts, "type": "response_item",
        "payload": {"type": "message", "role": role, "content": text}})
    .to_string()
}

fn set_mtime(path: &Path, secs: u64, nanos: u32) {
    let f = OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::new(1_760_000_000 + secs, nanos)).unwrap();
}

fn rows(db: &Path, sql: &str) -> Vec<(i64, String)> {
    let c = Connection::open(db).unwrap();
    let mut s = c.prepare(sql).unwrap();
    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().flatten().collect()
}

fn count(db: &Path, sql: &str) -> i64 {
    Connection::open(db).unwrap().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn sync(db: &Path, cfg: &SourceConfig) -> mathaka::ingest::SyncStats {
    let mut conn = open_writable(db).unwrap();
    sync_all(&mut conn, cfg).unwrap()
}

#[cfg(unix)]
#[test]
fn existing_parent_directory_permissions_are_preserved() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let shared = dir.path().join("projects");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
    open_writable(&shared.join("memory.db")).unwrap();
    assert_eq!(fs::metadata(&shared).unwrap().permissions().mode() & 0o777, 0o755);

    let fresh = dir.path().join("new-dir/memory.db");
    open_writable(&fresh).unwrap();
    assert_eq!(fs::metadata(fresh.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(fs::metadata(&fresh).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn structured_credentials_are_redacted() {
    let marker = "FixtureOnlyJsonCredential";
    for text in [
        format!("{{\"api_key\": \"{marker}\"}}"),
        format!("{{\\\"api_key\\\": \\\"{marker}\\\"}}"),
        format!("api-key: {marker}"),
        format!("\"client_secret\":\"{marker}\""),
        format!("password = '{marker}'"),
        format!("OPENAI_API_KEY={marker}"),
    ] {
        let msg = sanitize_message(&text, MAX_MESSAGE_BYTES).unwrap();
        assert!(!msg.contains(marker), "leaked via message path: {text} -> {msg}");
        let tool = sanitize_tool_output(&text).unwrap();
        assert!(!tool.contains(marker), "leaked via tool path: {text} -> {tool}");
    }

    let dir = TempDir::new().unwrap();
    let codex = dir.path().join("codex");
    fs::create_dir_all(&codex).unwrap();
    let body = serde_json::json!({"api_key": marker}).to_string();
    fs::write(codex.join("a.jsonl"), codex_msg(&ts_at(0), "user", &body) + "\n").unwrap();
    let db = dir.path().join("m.db");
    sync(&db, &SourceConfig { codex_roots: vec![codex], ..Default::default() });
    let ro = ReadOnlyDb::open(&db, DEFAULT_TIMEOUT_MS).unwrap();
    assert_eq!(search_memory(&ro, marker, None, None, None).unwrap().count, 0);
    assert_eq!(count(&db, &format!("SELECT COUNT(*) FROM events WHERE instr(content,'{marker}')>0")), 0);
}

#[test]
fn touching_a_resumed_file_never_duplicates_rows() {
    let dir = TempDir::new().unwrap();
    let codex = dir.path().join("codex");
    fs::create_dir_all(&codex).unwrap();
    let log = codex.join("resume.jsonl");
    let db = dir.path().join("m.db");
    let cfg = SourceConfig { codex_roots: vec![codex], ..Default::default() };

    fs::write(&log, codex_msg(&ts_at(1), "user", "repeat") + "\n").unwrap();
    set_mtime(&log, 1, 0);
    sync(&db, &cfg);
    writeln!(OpenOptions::new().append(true).open(&log).unwrap(), "{}", codex_msg(&ts_at(2), "user", "repeat")).unwrap();
    set_mtime(&log, 2, 0);
    sync(&db, &cfg);
    set_mtime(&log, 3, 0);
    let touched = sync(&db, &cfg);
    assert_eq!(touched.events_inserted, 0);
    assert_eq!(rows(&db, "SELECT seq, content FROM events ORDER BY seq"), vec![(1, "repeat".into()), (2, "repeat".into())]);
}

fn t3_fixture(path: &Path) -> Connection {
    let c = Connection::open(path).unwrap();
    c.execute_batch(
        "CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT, project_id TEXT, created_at TEXT, updated_at TEXT, deleted_at TEXT);
         CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT, role TEXT, created_at TEXT, payload_json TEXT, search_text TEXT, streaming INTEGER);",
    )
    .unwrap();
    c
}

#[test]
fn t3_streaming_completion_with_repeated_text_keeps_two_ordered_rows() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("t3.sqlite");
    let c = t3_fixture(&src);
    c.execute_batch(
        "INSERT INTO orchestration_v2_projection_threads VALUES ('live','p','2026-12-06T10:00:00Z','2026-12-06T10:00:00Z',NULL);
         INSERT INTO orchestration_v2_projection_messages VALUES ('live','assistant','2026-12-06T10:10:00Z','{\"text\":\"repeated message\"}',NULL,1);
         INSERT INTO orchestration_v2_projection_messages VALUES ('live','assistant','2026-12-06T10:10:01Z','{\"text\":\"repeated message\"}',NULL,0);",
    )
    .unwrap();
    drop(c);
    set_mtime(&src, 0, 0);
    let db = dir.path().join("m.db");
    let cfg = SourceConfig { t3_db_path: Some(src.clone()), ..Default::default() };
    sync(&db, &cfg);
    Connection::open(&src).unwrap().execute("UPDATE orchestration_v2_projection_messages SET streaming=0", []).unwrap();
    set_mtime(&src, 5, 0);
    sync(&db, &cfg);
    sync(&db, &cfg);
    let got = rows(&db, "SELECT seq, CAST(ts AS TEXT) FROM events WHERE session_id='live' ORDER BY seq");
    let t0 = parse_iso8601_secs("2026-12-06T10:10:00Z").unwrap();
    assert_eq!(got, vec![(1, t0.to_string()), (2, (t0 + 1).to_string())]);
}

#[test]
fn deleted_t3_threads_are_excluded_and_purged() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("t3.sqlite");
    let c = t3_fixture(&src);
    c.execute_batch(
        "INSERT INTO orchestration_v2_projection_threads VALUES ('keep','p','2026-12-06T10:00:00Z','2026-12-06T10:00:00Z',NULL);
         INSERT INTO orchestration_v2_projection_threads VALUES ('gone','p','2026-12-06T10:00:00Z','2026-12-06T10:00:00Z',NULL);
         INSERT INTO orchestration_v2_projection_threads VALUES ('dead','p','2026-12-06T10:00:00Z','2026-12-06T10:00:00Z','2026-12-06T10:00:00Z');
         INSERT INTO orchestration_v2_projection_messages VALUES ('keep','user','2026-12-06T10:01:00Z','{\"text\":\"kept marker\"}',NULL,0);
         INSERT INTO orchestration_v2_projection_messages VALUES ('gone','user','2026-12-06T10:01:00Z','{\"text\":\"later deleted marker\"}',NULL,0);
         INSERT INTO orchestration_v2_projection_messages VALUES ('dead','user','2026-12-06T10:01:00Z','{\"text\":\"already deleted marker\"}',NULL,0);",
    )
    .unwrap();
    drop(c);
    set_mtime(&src, 0, 0);
    let db = dir.path().join("m.db");
    let cfg = SourceConfig { t3_db_path: Some(src.clone()), ..Default::default() };
    sync(&db, &cfg);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM events WHERE session_id='dead'"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM events WHERE session_id='gone'"), 1);

    Connection::open(&src).unwrap()
        .execute("UPDATE orchestration_v2_projection_threads SET deleted_at='2026-12-06T11:00:00Z' WHERE thread_id='gone'", [])
        .unwrap();
    set_mtime(&src, 9, 0);
    sync(&db, &cfg);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM events WHERE session_id IN ('gone','dead')"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM sessions WHERE session_id IN ('gone','dead')"), 0);
    let ro = ReadOnlyDb::open(&db, DEFAULT_TIMEOUT_MS).unwrap();
    assert_eq!(search_memory(&ro, "deleted marker", None, None, None).unwrap().count, 0);
    assert_eq!(search_memory(&ro, "kept marker", None, None, None).unwrap().count, 1);
}

#[test]
fn cross_harness_dedup_respects_repos_and_codex_mirrors_collapse() {
    let dir = TempDir::new().unwrap();
    let codex = dir.path().join("codex");
    fs::create_dir_all(&codex).unwrap();
    let meta = serde_json::json!({"timestamp": ts_at(0), "type": "session_meta",
        "payload": {"id": "first", "cwd": "/opt/projects/fixture-alpha"}});
    let mirror = serde_json::json!({"timestamp": ts_at(5), "type": "event_msg",
        "payload": {"type": "user_message", "message": "provider mirrored message"}});
    fs::write(
        codex.join("one.jsonl"),
        format!("{meta}\n{}\n{}\n{mirror}\n", codex_msg(&ts_at(1), "user", "continue"), codex_msg(&ts_at(5), "user", "provider mirrored message")),
    )
    .unwrap();

    let ag = dir.path().join("ag/separate");
    fs::create_dir_all(&ag).unwrap();
    let probe = serde_json::json!({"type": "GENERIC", "content": "", "created_at": ts_at(1),
        "tool_calls": [{"path": "/opt/projects/fixture-beta/app.rs"}]});
    let turn = serde_json::json!({"step_index": 1, "type": "USER_INPUT", "content": "continue", "created_at": ts_at(2)});
    fs::write(ag.join("transcript.jsonl"), format!("{probe}\n{turn}\n")).unwrap();

    let db = dir.path().join("m.db");
    let cfg = SourceConfig { codex_roots: vec![codex], antigravity_brain_dirs: vec![dir.path().join("ag")], ..Default::default() };
    sync(&db, &cfg);
    let got = rows(&db, "SELECT COUNT(*), harness || ':' || COALESCE(repo,'-') || ':' || content FROM events GROUP BY 2 ORDER BY 2");
    assert_eq!(
        got,
        vec![
            (1, "antigravity:fixture-beta:continue".into()),
            (1, "codex:fixture-alpha:continue".into()),
            (1, "codex:fixture-alpha:provider mirrored message".into()),
        ]
    );
}

#[test]
fn legacy_database_upgrade_dedups_like_a_fresh_index() {
    let dir = TempDir::new().unwrap();
    let home = dir.path();
    let codex = home.join("codex");
    fs::create_dir_all(&codex).unwrap();
    let text = "upgrade baseline marker";
    let log = codex.join("first.jsonl");
    fs::write(&log, codex_msg("2026-12-06T10:15:20Z", "user", text) + "\n").unwrap();
    let ag = home.join("ag/copied");
    fs::create_dir_all(&ag).unwrap();
    let copy = serde_json::json!({"step_index": 1, "type": "USER_INPUT", "content": text, "created_at": "2026-12-06T10:15:20Z"});
    fs::write(ag.join("transcript.jsonl"), format!("{copy}\n")).unwrap();

    let legacy = home.join("legacy.db");
    {
        let (inode, size, mtime_ns) = mathaka::ingest::file_stat(&log).unwrap();
        let c = Connection::open(&legacy).unwrap();
        c.execute_batch(
            "CREATE TABLE sessions (session_id TEXT PRIMARY KEY, harness TEXT, repo TEXT, project_path TEXT, started_at INTEGER, updated_at INTEGER, source_path TEXT);
             CREATE TABLE events (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, seq INTEGER NOT NULL, harness TEXT NOT NULL, repo TEXT, ts INTEGER NOT NULL, role TEXT NOT NULL, kind TEXT NOT NULL, content TEXT NOT NULL, content_hash BLOB UNIQUE);
             CREATE TABLE watermarks (source_path TEXT PRIMARY KEY, inode INTEGER, byte_offset INTEGER, mtime INTEGER, last_rowid INTEGER);",
        )
        .unwrap();
        let ts = parse_iso8601_secs("2026-12-06T10:15:20Z").unwrap();
        c.execute("INSERT INTO sessions VALUES('first','codex',NULL,NULL,?1,?1,?2)", rusqlite::params![ts, log.to_string_lossy()]).unwrap();
        c.execute("INSERT INTO events VALUES (1,'first',7,'codex',NULL,?1,'user','message',?2,?3)", rusqlite::params![ts, text, vec![9u8; 32]]).unwrap();
        c.execute(
            "INSERT INTO watermarks VALUES(?1,?2,?3,?4,1)",
            rusqlite::params![log.to_string_lossy(), inode, size, mtime_ns / 1_000_000_000],
        )
        .unwrap();
    }
    let cfg = SourceConfig { codex_roots: vec![codex], antigravity_brain_dirs: vec![home.join("ag")], ..Default::default() };
    sync(&legacy, &cfg);
    let fresh = home.join("fresh.db");
    sync(&fresh, &cfg);
    let q = "SELECT seq, harness || ':' || content FROM events ORDER BY seq";
    assert_eq!(rows(&legacy, q), vec![(1, format!("codex:{text}"))]);
    assert_eq!(rows(&legacy, q), rows(&fresh, q));
    assert_eq!(count(&legacy, "PRAGMA user_version"), 2);
}

#[test]
fn rewrites_are_detected_even_within_the_same_second_or_when_grown() {
    let dir = TempDir::new().unwrap();
    let codex = dir.path().join("codex");
    fs::create_dir_all(&codex).unwrap();
    let db = dir.path().join("m.db");
    let cfg = SourceConfig { codex_roots: vec![codex.clone()], ..Default::default() };

    let same = codex.join("same.jsonl");
    fs::write(&same, codex_msg(&ts_at(0), "user", "firstmarker") + "\n").unwrap();
    set_mtime(&same, 0, 123);
    sync(&db, &cfg);
    fs::write(&same, codex_msg(&ts_at(0), "user", "secondwords") + "\n").unwrap();
    set_mtime(&same, 0, 456);
    sync(&db, &cfg);

    let grow = codex.join("grow.jsonl");
    fs::write(&grow, codex_msg(&ts_at(10), "user", "original note") + "\n").unwrap();
    set_mtime(&grow, 10, 0);
    sync(&db, &cfg);
    let long = format!("updated note {}", "x".repeat(150));
    fs::write(&grow, format!("{}\n{}\n", codex_msg(&ts_at(11), "user", &long), codex_msg(&ts_at(12), "user", "a second new note"))).unwrap();
    set_mtime(&grow, 11, 0);
    sync(&db, &cfg);

    let fresh = dir.path().join("fresh.db");
    sync(&fresh, &cfg);
    let q = "SELECT seq, session_id || ':' || content FROM events ORDER BY session_id, seq";
    let got = rows(&db, q);
    assert_eq!(got, rows(&fresh, q));
    let contents: Vec<String> = got.into_iter().map(|(_, c)| c).collect();
    assert_eq!(contents, vec!["grow:".to_string() + &long, "grow:a second new note".into(), "same:secondwords".into()]);
}

#[test]
fn antigravity_artifact_does_not_break_repo_for_later_turns() {
    let dir = TempDir::new().unwrap();
    let conv = dir.path().join("brain/conv");
    let logs = conv.join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let tr = logs.join("transcript.jsonl");
    let line = |i: i64, c: &str| serde_json::json!({"step_index": i, "type": "USER_INPUT", "content": c, "created_at": ts_at(i as u64)}).to_string();
    fs::write(&tr, line(1, "Starting work in /opt/projects/fixture-alpha/app.rs") + "\n").unwrap();
    let db = dir.path().join("m.db");
    let cfg = SourceConfig { antigravity_brain_dirs: vec![dir.path().join("brain")], ..Default::default() };
    sync(&db, &cfg);
    fs::write(conv.join("plan.md"), "an artifact with no absolute path").unwrap();
    sync(&db, &cfg);
    writeln!(OpenOptions::new().append(true).open(&tr).unwrap(), "{}", line(2, "Later turn with no absolute path")).unwrap();
    sync(&db, &cfg);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM events WHERE repo IS NULL OR repo != 'fixture-alpha'"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM events"), 3);
}

#[test]
fn mirrored_antigravity_brain_dirs_are_read_once() {
    let dir = TempDir::new().unwrap();
    for (brain, lines) in [("a", 1), ("b", 2)] {
        let p = dir.path().join(brain).join("conv-x");
        fs::create_dir_all(&p).unwrap();
        let body: String = (0..lines)
            .map(|i| serde_json::json!({"type": "USER_INPUT", "content": format!("turn {i}"), "created_at": ts_at(i)}).to_string() + "\n")
            .collect();
        fs::write(p.join("transcript.jsonl"), body).unwrap();
    }
    let db = dir.path().join("m.db");
    let cfg = SourceConfig { antigravity_brain_dirs: vec![dir.path().join("a"), dir.path().join("b")], ..Default::default() };
    sync(&db, &cfg);
    assert_eq!(rows(&db, "SELECT seq, content FROM events ORDER BY seq"), vec![(1, "turn 0".into()), (2, "turn 1".into())]);
}

fn read_plist_args(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn setup_writes_absolute_db_paths_and_refuses_source_dirs() {
    let dir = TempDir::new().unwrap();
    // Windows current_dir uses drive paths, while canonicalize adds a verbatim prefix.
    let home = if cfg!(windows) {
        dir.path().to_path_buf()
    } else {
        fs::canonicalize(dir.path()).unwrap()
    };
    fs::create_dir_all(home.join(".codex/sessions")).unwrap();
    let bin = env!("CARGO_BIN_EXE_mathaka");
    let run = |envs: &[(&str, &Path)], args: &[&str]| {
        let mut cmd = Command::new(bin);
        cmd.current_dir(&home).env("HOME", &home).env_remove("MATHAKA_DB").env_remove("MATHAKA_CONFIG")
            .env_remove("T3_STATE_DB").env_remove("CODEX_HOME").env_remove("CLAUDE_PROJECTS_DIR").env_remove("ANTIGRAVITY_BRAIN_DIRS");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.args(args).output().unwrap()
    };

    let out = run(&[], &["--db", "relative.sqlite", "setup", "--no-daemon", "--out-dir", "configs"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let abs = home.join("relative.sqlite");
    assert!(abs.exists());
    let plist = read_plist_args(&home.join("configs/com.mathaka.sync.plist"));
    assert!(plist.contains(&format!("<string>{}</string>", abs.display())), "{plist}");
    let mcp = fs::read_to_string(home.join("configs/mcp-configs.md")).unwrap();
    assert!(mcp.contains(&abs.display().to_string()));

    let env_db = home.join("override.sqlite");
    let out = run(&[("MATHAKA_DB", &env_db)], &["setup", "--no-daemon", "--out-dir", "configs2"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let plist = read_plist_args(&home.join("configs2/com.mathaka.sync.plist"));
    assert!(plist.contains(&format!("<string>{}</string>", env_db.display())), "{plist}");

    let inside: PathBuf = home.join(".codex/sessions/fixtures");
    let out = run(&[], &["setup", "--no-daemon", "--out-dir", inside.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(!inside.exists());
}

#[test]
fn output_caps_hold_with_zero_rows() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("m.db");
    open_writable(&db).unwrap();
    let ro = ReadOnlyDb::open(&db, DEFAULT_TIMEOUT_MS).unwrap();

    let resp = search_memory(&ro, &"q".repeat(15_000), None, None, None).unwrap();
    assert!(serde_json::to_vec(&resp).unwrap().len() <= MAX_OUTPUT_BYTES);

    let alias = format!("SELECT 1 AS \"{}\"", "a".repeat(15_000));
    let resp = sql_memory(&ro, &alias).unwrap();
    assert!(serde_json::to_vec(&resp).unwrap().len() <= MAX_OUTPUT_BYTES);
    assert!(resp.truncated);

    let many: Vec<String> = (0..800).map(|i| format!("{i} AS \"column_with_a_long_name_{i:04}\"")).collect();
    let resp = sql_memory(&ro, &format!("SELECT {}", many.join(", "))).unwrap();
    assert!(serde_json::to_vec(&resp).unwrap().len() <= MAX_OUTPUT_BYTES);
    assert!(resp.truncated);
}

#[derive(Debug, Clone)]
enum Op {
    Append(Vec<usize>),
    Touch,
    Rewrite(Vec<usize>),
}

fn op_strategy() -> impl Strategy<Value = Op> {
    let words = prop::collection::vec(0usize..4, 0..4);
    prop_oneof![
        3 => words.clone().prop_map(Op::Append),
        1 => Just(Op::Touch),
        1 => words.prop_map(Op::Rewrite),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    /// Core invariant: whatever sequence of appends, touches, and in-place rewrites a log goes
    /// through, the incrementally synced index equals a fresh rebuild of the final file.
    #[test]
    fn prop_incremental_sync_equals_fresh_rebuild(ops in prop::collection::vec(op_strategy(), 1..10)) {
        const WORDS: [&str; 4] = ["continue", "yes", "fix the bug", "continue"];
        let dir = TempDir::new().unwrap();
        let codex = dir.path().join("codex");
        fs::create_dir_all(&codex).unwrap();
        let log = codex.join("s.jsonl");
        fs::write(&log, "").unwrap();
        let db = dir.path().join("inc.db");
        let cfg = SourceConfig { codex_roots: vec![codex], ..Default::default() };

        let (mut clock, mut tick) = (0u64, 0u64);
        let mut line = |w: usize| { clock += 1; codex_msg(&ts_at(clock), "user", WORDS[w]) + "\n" };
        for op in &ops {
            match op {
                Op::Append(ws) => {
                    let mut f = OpenOptions::new().append(true).open(&log).unwrap();
                    for &w in ws { f.write_all(line(w).as_bytes()).unwrap(); }
                }
                Op::Rewrite(ws) => {
                    let body: String = ws.iter().map(|&w| line(w)).collect();
                    fs::write(&log, body).unwrap();
                }
                Op::Touch => {}
            }
            tick += 1;
            set_mtime(&log, tick, (tick * 7) as u32);
            sync(&db, &cfg);
        }
        let fresh = dir.path().join("fresh.db");
        sync(&fresh, &cfg);
        let q = "SELECT seq, CAST(ts AS TEXT) || ':' || content FROM events ORDER BY seq";
        let inc = rows(&db, q);
        prop_assert_eq!(&inc, &rows(&fresh, q));
        let seqs: Vec<i64> = inc.iter().map(|(s, _)| *s).collect();
        prop_assert_eq!(seqs, (1..=inc.len() as i64).collect::<Vec<_>>());
    }
}

#[test]
fn setup_auto_wires_preserves_symlinks_and_uninstall_reverts_cleanly() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();

    // 1. Seed Codex TOML (0600), symlinked Antigravity JSON, Claude JSON (0600), and AGENTS.md
    fs::create_dir_all(home.join(".codex/sessions")).unwrap();
    let codex_cfg = home.join(".codex/config.toml");
    let orig_codex = "model = \"gpt-6.1-sol\"\n\n[features]\nmulti_agent = true\n";
    fs::write(&codex_cfg, orig_codex).unwrap();

    fs::create_dir_all(home.join(".gemini/config")).unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity")).unwrap();
    let ag_real = home.join(".gemini/config/mcp_config.json");
    let ag_link = home.join(".gemini/antigravity/mcp_config.json");
    fs::write(&ag_real, "{\n  \"mcpServers\": {\n    \"browse\": {\n      \"command\": \"/bin/browse\",\n      \"args\": [\"mcp\"]\n    }\n  }\n}\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&ag_real, &ag_link).unwrap();
    #[cfg(not(unix))]
    fs::copy(&ag_real, &ag_link).unwrap();

    let claude_cfg = home.join(".claude.json");
    fs::write(&claude_cfg, "{\"mcpServers\":{\"browse\":{\"type\":\"stdio\",\"command\":\"/bin/browse\",\"args\":[\"mcp\"]}}}\n").unwrap();

    let agents_md = home.join("AGENTS.md");
    fs::write(&agents_md, "# Global Instructions\n\nKeep code lean.\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&codex_cfg, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&claude_cfg, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let bin = env!("CARGO_BIN_EXE_mathaka");
    let run = |args: &[&str]| {
        Command::new(bin)
            .current_dir(&home)
            .env("HOME", &home)
            .env("MATHAKA_SKIP_DAEMON_ACTIVATION", "1")
            .env_remove("MATHAKA_DB")
            .env_remove("MATHAKA_CONFIG")
            .env_remove("T3_STATE_DB")
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_PROJECTS_DIR")
            .env_remove("ANTIGRAVITY_BRAIN_DIRS")
            .args(args)
            .output()
            .unwrap()
    };

    // Dry-run must NOT modify any file or create memory.db
    let dry = run(&["setup", "--dry-run", "--agents-md"]);
    assert!(dry.status.success(), "{}", String::from_utf8_lossy(&dry.stderr));
    assert!(!home.join(".mathaka/memory.db").exists());
    assert_eq!(fs::read_to_string(&codex_cfg).unwrap(), orig_codex);

    // Real setup (run twice to verify strict idempotency)
    for _ in 0..2 {
        let out = run(&["setup", "--agents-md"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    let codex_after = fs::read_to_string(&codex_cfg).unwrap();
    assert!(codex_after.contains("model = \"gpt-6.1-sol\""));
    assert!(codex_after.contains("[features]"));
    assert_eq!(codex_after.matches("[mcp_servers.mathaka]").count(), 1);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert!(fs::symlink_metadata(&ag_link).unwrap().file_type().is_symlink(), "symlink must be preserved");
        assert_eq!(fs::metadata(&codex_cfg).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&claude_cfg).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let ag_json: serde_json::Value = serde_json::from_str(&fs::read_to_string(&ag_link).unwrap()).unwrap();
    assert!(ag_json["mcpServers"]["browse"].is_object());
    assert!(ag_json["mcpServers"]["mathaka"]["command"].is_string());

    let claude_json: serde_json::Value = serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
    assert!(claude_json["mcpServers"]["browse"].is_object());
    assert_eq!(claude_json["mcpServers"]["mathaka"]["type"], "stdio");

    let agents_after = fs::read_to_string(&agents_md).unwrap();
    assert!(agents_after.contains("Keep code lean."));
    assert_eq!(agents_after.matches("<!-- mathaka:start -->").count(), 1);

    // Uninstall --purge-db must revert every config cleanly while keeping user settings
    let un = run(&["uninstall", "--purge-db"]);
    assert!(un.status.success(), "{}", String::from_utf8_lossy(&un.stderr));
    assert!(!home.join(".mathaka").exists());

    let codex_clean = fs::read_to_string(&codex_cfg).unwrap();
    assert!(codex_clean.contains("model = \"gpt-6.1-sol\""));
    assert!(!codex_clean.contains("mcp_servers.mathaka"));

    let ag_clean: serde_json::Value = serde_json::from_str(&fs::read_to_string(&ag_link).unwrap()).unwrap();
    assert!(ag_clean["mcpServers"]["browse"].is_object());
    assert!(ag_clean["mcpServers"].get("mathaka").is_none());

    let claude_clean: serde_json::Value = serde_json::from_str(&fs::read_to_string(&claude_cfg).unwrap()).unwrap();
    assert!(claude_clean["mcpServers"]["browse"].is_object());
    assert!(claude_clean["mcpServers"].get("mathaka").is_none());

    let agents_clean = fs::read_to_string(&agents_md).unwrap();
    assert!(agents_clean.contains("Keep code lean."));
    assert!(!agents_clean.contains("mathaka"));
}

#[test]
fn first_run_search_auto_syncs_without_prior_setup() {
    let dir = TempDir::new().unwrap();
    let home = fs::canonicalize(dir.path()).unwrap();
    let codex = home.join(".codex/sessions");
    fs::create_dir_all(&codex).unwrap();
    fs::write(codex.join("hello.jsonl"), codex_msg(&ts_at(1), "user", "zero friction onboarding test") + "\n").unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_mathaka"))
        .current_dir(&home)
        .env("HOME", &home)
        .env_remove("MATHAKA_DB")
        .env_remove("MATHAKA_CONFIG")
        .env_remove("T3_STATE_DB")
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_PROJECTS_DIR")
        .env_remove("ANTIGRAVITY_BRAIN_DIRS")
        .args(["search", "onboarding", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let body: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["count"], 1);
    assert!(home.join(".mathaka/memory.db").is_file());
}
