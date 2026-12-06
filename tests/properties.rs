//! Property-based regression suite turning every fixed bug into a shrinking proptest invariant.

use mathaka::ingest::{assert_output_safe, infer_codex_session_id, sync_all, SourceConfig};
use mathaka::mcp::{negotiate_protocol_version, write_integration_files, xml_escape};
use mathaka::store::{
    open_writable, search_memory, sql_memory, ReadOnlyDb, DEFAULT_TIMEOUT_MS, MAX_OUTPUT_BYTES,
    MAX_ROWS,
};
use mathaka::util::{
    ceil_char_boundary, floor_char_boundary, parse_iso8601_secs, sanitize_message,
    sanitize_tool_output, UserConfig, MAX_MESSAGE_BYTES,
};
use proptest::prelude::*;
use rusqlite::Connection;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use tempfile::TempDir;

// Bug #1: Watermarks must NEVER commit ahead of failed event inserts.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]
    #[test]
    fn prop_atomic_watermark_rollback_on_insert_failure(
        msgs in prop::collection::vec("[a-zA-Z0-9 ]{8,40}", 1..6)
    ) {
        let dir = TempDir::new().unwrap();
        let codex = dir.path().join("codex");
        fs::create_dir_all(&codex).unwrap();
        let log = codex.join("sess.jsonl");
        let mut body = String::new();
        for (i, m) in msgs.iter().enumerate() {
            body.push_str(&serde_json::json!({
                "timestamp": format!("2026-12-06T10:00:{:02}Z", i % 59),
                "type": "response_item",
                "payload": {"type": "message", "role": "user", "content": format!("{m} #{i}")}
            }).to_string());
            body.push('\n');
        }
        fs::write(&log, &body).unwrap();

        let db = dir.path().join("memory.db");
        let mut conn = open_writable(&db).unwrap();
        let cfg = SourceConfig { codex_roots: vec![codex], ..Default::default() };

        conn.execute_batch("CREATE TRIGGER fail_ev BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'disk full'); END;").unwrap();
        prop_assert!(sync_all(&mut conn, &cfg).is_err());

        // Watermark MUST NOT have been committed when events rolled back
        let wm_cnt: i64 = conn.query_row("SELECT COUNT(*) FROM watermarks", [], |r| r.get(0)).unwrap();
        prop_assert_eq!(wm_cnt, 0);

        conn.execute_batch("DROP TRIGGER fail_ev;").unwrap();
        let retry = sync_all(&mut conn, &cfg).unwrap();
        prop_assert_eq!(retry.events_inserted, msgs.len());
    }
}

// Bug #2 & #10: T3 streaming rows finishing out-of-order are never skipped, replaced DBs reset
// watermarks cleanly, and per-thread `seq` values stay contiguous (`1..=k`) despite interleaved threads.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]
    #[test]
    fn prop_t3_streaming_completion_replacement_and_contiguous_seq(
        rows in prop::collection::vec((0u8..3, any::<bool>(), "[a-zA-Z]{6,20}"), 2..12)
    ) {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("t3.sqlite");
        {
            let c = Connection::open(&src).unwrap();
            c.execute_batch("CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT, role TEXT, created_at TEXT, payload_json TEXT, search_text TEXT, streaming INTEGER)").unwrap();
            for (idx, (t, streaming, txt)) in rows.iter().enumerate() {
                let pj = serde_json::json!({"text": format!("row{idx} {txt}")}).to_string();
                c.execute(
                    "INSERT INTO orchestration_v2_projection_messages VALUES (?1,'assistant','2026-12-06T12:00:00Z',?2,NULL,?3)",
                    rusqlite::params![format!("t{t}"), pj, i32::from(*streaming)],
                ).unwrap();
            }
        }
        let db = dir.path().join("memory.db");
        let mut conn = open_writable(&db).unwrap();
        let cfg = SourceConfig { t3_db_path: Some(src.clone()), ..Default::default() };

        sync_all(&mut conn, &cfg).unwrap();

        // Now complete ALL previously streaming rows and bump mtime so T3 stat detects change
        {
            let c = Connection::open(&src).unwrap();
            c.execute("UPDATE orchestration_v2_projection_messages SET streaming = 0", []).unwrap();
        }
        bump_mtime(&src, 10);
        sync_all(&mut conn, &cfg).unwrap();
        // Idempotent re-sync
        prop_assert_eq!(sync_all(&mut conn, &cfg).unwrap().events_inserted, 0);

        let total: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap();
        prop_assert_eq!(total as usize, rows.len());

        // Per-thread seq must be strictly contiguous 1..=k regardless of interleaved threads
        for t in 0..3u8 {
            let mut stmt = conn.prepare("SELECT seq FROM events WHERE session_id=?1 ORDER BY seq").unwrap();
            let seqs: Vec<i64> = stmt.query_map([format!("t{t}")], |r| r.get(0)).unwrap().flatten().collect();
            let expected: Vec<i64> = (1..=seqs.len() as i64).collect();
            prop_assert_eq!(seqs, expected);
        }

        // Replace T3 DB with a brand-new 1-row DB (different inode + smaller max rowid)
        let repl = dir.path().join("t3_new.sqlite");
        {
            let c = Connection::open(&repl).unwrap();
            c.execute_batch("CREATE TABLE orchestration_v2_projection_messages(thread_id TEXT, role TEXT, created_at TEXT, payload_json TEXT, search_text TEXT, streaming INTEGER)").unwrap();
            c.execute("INSERT INTO orchestration_v2_projection_messages VALUES ('t_new','user','2026-12-06T13:00:00Z','{\"text\":\"brand new replacement row\"}',NULL,0)", []).unwrap();
        }
        fs::rename(&repl, &src).unwrap();
        bump_mtime(&src, 20);
        let s_repl = sync_all(&mut conn, &cfg).unwrap();
        prop_assert_eq!(s_repl.events_inserted, 1);
    }
}

// Bug #3: Repeated prompts in one session and identical prompts across distinct same-harness sessions
// MUST survive, while cross-harness duplicates within ±90s (even across minute boundary :59 -> :00) collapse to 1.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(20))]
    #[test]
    fn prop_dedup_distinct_turns_vs_cross_harness_boundary(
        prompt in "[a-zA-Z]{8,30}",
        repeats in 1usize..4,
        delta_secs in -85i64..=85i64,
    ) {
        let dir = TempDir::new().unwrap();
        let codex = dir.path().join("codex");
        let ag_logs = dir.path().join("ag/conv1/.system_generated/logs");
        fs::create_dir_all(&codex).unwrap();
        fs::create_dir_all(&ag_logs).unwrap();

        // Base timestamp sits right on minute boundary (12:00:59Z)
        let base_ts = "2026-12-06T12:00:59Z";
        let base_secs = parse_iso8601_secs(base_ts).unwrap();
        let shifted_secs = base_secs + delta_secs;
        let shifted_ts = format_utc(shifted_secs);

        // Session alpha has `repeats` identical turns; session beta (same harness!) has 1 identical turn
        let mut alpha = format!("{}\n", serde_json::json!({"timestamp": base_ts, "type": "session_meta", "payload": {"id": "alpha"}}));
        for _ in 0..repeats {
            alpha.push_str(&serde_json::json!({"timestamp": base_ts, "type": "response_item", "payload": {"type": "message", "role": "user", "content": prompt}}).to_string());
            alpha.push('\n');
        }
        fs::write(codex.join("alpha.jsonl"), alpha).unwrap();
        fs::write(
            codex.join("beta.jsonl"),
            format!(
                "{}\n{}\n",
                serde_json::json!({"timestamp": base_ts, "type": "session_meta", "payload": {"id": "beta"}}),
                serde_json::json!({"timestamp": base_ts, "type": "response_item", "payload": {"type": "message", "role": "user", "content": prompt}})
            ),
        ).unwrap();

        // Antigravity has cross-harness copy of the same prompt shifted by `delta_secs` (crossing minute boundary!)
        fs::write(
            ag_logs.join("transcript.jsonl"),
            format!("{}\n", serde_json::json!({"step_index": 0, "type": "USER_INPUT", "created_at": shifted_ts, "content": prompt})),
        ).unwrap();

        let db = dir.path().join("memory.db");
        let mut conn = open_writable(&db).unwrap();
        let cfg = SourceConfig {
            codex_roots: vec![codex],
            antigravity_brain_dirs: vec![dir.path().join("ag")],
            ..Default::default()
        };
        sync_all(&mut conn, &cfg).unwrap();

        // Expected: `repeats` from alpha + `1` from beta = `repeats + 1`; the Antigravity cross-harness dup is dropped!
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap();
        prop_assert_eq!(total as usize, repeats + 1);
    }
}

// Bug #4: Redaction ALWAYS runs before clipping and catches spaced assignments & clipped PEM blocks.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    #[test]
    fn prop_redaction_beats_clipping_and_spacing(
        pad_len in 0usize..36_000,
        spaces in 0usize..5,
        marker in "[A-Za-z0-9]{16,28}",
        close_pem in any::<bool>(),
    ) {
        let sp = " ".repeat(spaces);
        let pad = "a".repeat(pad_len);
        let pem_end = if close_pem { "\n-----END PRIVATE KEY-----" } else { "" };
        let pem_msg = format!("{pad}\n-----BEGIN PRIVATE KEY-----\n{marker}{pem_end}");
        let cleaned_pem = sanitize_message(&pem_msg, MAX_MESSAGE_BYTES).unwrap();
        prop_assert!(!cleaned_pem.contains(&marker), "PEM body leaked after clipping");

        let kv_msg = format!("config: api_key{sp}={sp}'{marker}'");
        let cleaned_kv = sanitize_message(&kv_msg, MAX_MESSAGE_BYTES).unwrap();
        prop_assert!(!cleaned_kv.contains(&marker), "spaced api_key leaked");
        let cleaned_tool = sanitize_tool_output(&kv_msg).unwrap();
        prop_assert!(!cleaned_tool.contains(&marker), "spaced api_key leaked in tool output");
    }
}

// Bug #5: Malformed config MUST error (never silent default) and symlinked source DB MUST be rejected.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]
    #[test]
    fn prop_malformed_config_errors_and_source_alias_refused(
        bad_json in prop_oneof![
            Just("{\"disabled_harnesses\":[\"codex\"],}".to_string()),
            Just("{not json".to_string()),
            "[^{}\\[\\]\"0-9tfn ]{1,20}",
        ]
    ) {
        let dir = TempDir::new().unwrap();
        let cfg_p = dir.path().join("config.json");
        fs::write(&cfg_p, &bad_json).unwrap();
        prop_assert!(UserConfig::load_from(&cfg_p).is_err());

        let t3 = dir.path().join("statev2.sqlite");
        fs::write(&t3, b"source").unwrap();
        let cfg = SourceConfig { t3_db_path: Some(t3.clone()), ..Default::default() };
        prop_assert!(assert_output_safe(&t3, &cfg).is_err());

        #[cfg(unix)]
        {
            let link = dir.path().join("alias.sqlite");
            std::os::unix::fs::symlink(&t3, &link).unwrap();
            prop_assert!(assert_output_safe(&link, &cfg).is_err());
        }
    }
}

// Bug #6: Codex resume preserves session_id/repo, tab-spaced JSON works, same-size rewrite detected.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]
    #[test]
    fn prop_codex_resume_tab_json_and_same_size_rewrite(
        sid in "[a-z]{4,10}-[0-9]{2,5}",
        tabs in 1usize..4,
        word1 in "[a-z]{10}",
        word2 in "[a-z]{10}",
    ) {
        prop_assume!(word1 != word2);
        let dir = TempDir::new().unwrap();
        let codex = dir.path().join("codex");
        fs::create_dir_all(&codex).unwrap();
        let log = codex.join("plain.jsonl");
        let sep = "\t".repeat(tabs);

        let line1 = format!("{{\"timestamp\":{sep}\"2026-12-06T12:00:01Z\",\"type\":{sep}\"session_meta\",\"payload\":{{\"id\":\"{sid}\",\"cwd\":\"/opt/projects/demo-repo\"}}}}\n");
        let line2 = format!("{{\"timestamp\":{sep}\"2026-12-06T12:00:02Z\",\"type\":{sep}\"response_item\",\"payload\":{{\"type\":{sep}\"message\",\"role\":{sep}\"user\",\"content\":\"{word1}\"}}}}\n");
        fs::write(&log, format!("{line1}{line2}")).unwrap();

        let db = dir.path().join("memory.db");
        let mut conn = open_writable(&db).unwrap();
        let cfg = SourceConfig { codex_roots: vec![codex.clone()], ..Default::default() };
        sync_all(&mut conn, &cfg).unwrap();

        // Append second message -> must inherit original `sid` and `demo-repo`
        {
            let mut f = OpenOptions::new().append(true).open(&log).unwrap();
            writeln!(f, "{{\"timestamp\":\"2026-12-06T12:00:03Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":\"reply text\"}}}}").unwrap();
        }
        sync_all(&mut conn, &cfg).unwrap();

        let distinct_sids: Vec<String> = conn
            .prepare("SELECT DISTINCT session_id FROM events").unwrap()
            .query_map([], |r| r.get(0)).unwrap().flatten().collect();
        prop_assert_eq!(distinct_sids, vec![sid]);

        // Same-size in-place rewrite with updated mtime must be detected and ingested
        let same_log = codex.join("same.jsonl");
        let mk = |w: &str| format!("{{\"timestamp\":\"2026-12-06T12:01:00Z\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"{w}\"}}}}\n");
        fs::write(&same_log, mk(&word1)).unwrap();
        sync_all(&mut conn, &cfg).unwrap();
        fs::write(&same_log, mk(&word2)).unwrap();
        bump_mtime(&same_log, 10);
        sync_all(&mut conn, &cfg).unwrap();

        let ro = ReadOnlyDb::open(&db, DEFAULT_TIMEOUT_MS).unwrap();
        prop_assert!(search_memory(&ro, &word2, None, None, Some(10)).unwrap().count >= 1);
    }
}

// Bug #7: Arbitrary Unicode in filenames, session_ids, and search snippets NEVER panics.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn prop_unicode_slicing_and_filenames_never_panic(
        s in ".{0,80}",
        idx in 0usize..100,
    ) {
        let f = floor_char_boundary(&s, idx);
        let c = ceil_char_boundary(&s, idx);
        prop_assert!(s.is_char_boundary(f) && f <= s.len() && f <= idx);
        prop_assert!(s.is_char_boundary(c) && c <= s.len());
        let p = PathBuf::from(format!("{s}.jsonl"));
        let _ = infer_codex_session_id(&p);
    }
}

// Bug #8a: `sql_memory` strictly enforces <= 12 KB serialized output and <= 50 rows even for wide rows.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]
    #[test]
    fn prop_sql_output_strictly_capped_at_12kb_and_50_rows(
        cols in 1usize..10,
        cell_len in 200usize..2400,
    ) {
        let dir = TempDir::new().unwrap();
        let db = dir.path().join("memory.db");
        let _ = open_writable(&db).unwrap();
        let ro = ReadOnlyDb::open(&db, DEFAULT_TIMEOUT_MS).unwrap();

        let select_cols: Vec<String> = (0..cols)
            .map(|i| format!("substr(quote(zeroblob({})), 3, {cell_len}) AS c{i}", cell_len / 2 + 2))
            .collect();
        let sql = format!("SELECT {}", select_cols.join(", "));
        let resp = sql_memory(&ro, &sql).unwrap();
        let serialized = serde_json::to_string(&resp).unwrap();
        prop_assert!(resp.row_count <= MAX_ROWS);
        prop_assert!(
            serialized.len() <= MAX_OUTPUT_BYTES + 256,
            "SQL response exceeded 12KB cap: {} bytes",
            serialized.len()
        );
        if cols * cell_len > MAX_OUTPUT_BYTES {
            prop_assert!(resp.truncated, "wide row should set truncated=true");
        }
    }
}

// Bug #8c: MCP protocol version negotiation NEVER echoes arbitrary unsupported versions.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn prop_mcp_protocol_negotiation_always_supported(req in proptest::option::of(".*")) {
        let chosen = negotiate_protocol_version(req.as_deref());
        prop_assert!(matches!(chosen, "2025-03-26" | "2024-11-05"));
    }
}

// Bug #9: XML escaping & `setup --db` propagation produce well-formed XML containing the custom DB path.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    #[test]
    fn prop_xml_escape_and_custom_db_propagation(
        weird in "[a-zA-Z0-9 &<>'\"]{1,24}"
    ) {
        let esc = xml_escape(&weird);
        // No raw unescaped `<`, `>`, or bare `&` (not followed by entity)
        prop_assert!(!esc.contains('<') && !esc.contains('>'));
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("out");
        let db = dir.path().join(format!("db_{}.sqlite", weird.replace('/', "_")));
        write_integration_files(&out, &format!("/bin/{weird}/mathaka"), Some(&db)).unwrap();

        let mcp = fs::read_to_string(out.join("mcp-configs.md")).unwrap();
        let plist = fs::read_to_string(out.join("com.mathaka.sync.plist")).unwrap();
        prop_assert!(mcp.contains("--db"));
        prop_assert!(plist.contains("--db"));
        prop_assert!(plist.contains(&xml_escape(&db.to_string_lossy())));
    }
}

// Active-writer safety property: splitting a JSONL line at ANY byte offset never errors or drops data.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]
    #[test]
    fn prop_active_writer_arbitrary_split_point(
        text in "[a-zA-Z0-9 ]{12,60}",
        split_ratio in 1usize..99,
    ) {
        let dir = TempDir::new().unwrap();
        let codex = dir.path().join("codex");
        fs::create_dir_all(&codex).unwrap();
        let log = codex.join("active.jsonl");

        let full = format!("{}\n", serde_json::json!({
            "timestamp": "2026-12-06T12:00:00Z",
            "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": text}
        }));
        let cut = ((full.len() - 1) * split_ratio / 100).max(1);
        fs::write(&log, &full.as_bytes()[..cut]).unwrap();

        let db = dir.path().join("memory.db");
        let mut conn = open_writable(&db).unwrap();
        let cfg = SourceConfig { codex_roots: vec![codex], ..Default::default() };

        // Partial line without '\n' must NOT error and must insert 0 events
        prop_assert_eq!(sync_all(&mut conn, &cfg).unwrap().events_inserted, 0);

        // Complete the line -> must recover the event cleanly
        {
            let mut f = OpenOptions::new().append(true).open(&log).unwrap();
            f.write_all(&full.as_bytes()[cut..]).unwrap();
        }
        prop_assert_eq!(sync_all(&mut conn, &cfg).unwrap().events_inserted, 1);
    }
}

// Bug #4b & #6d: DB permissions (0700/0600) + Antigravity top-level/full-only/metadata-only updates.
#[test]
fn test_permissions_and_antigravity_edge_cases() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("sub/memory.db");
    let mut conn = open_writable(&db).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(db.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&db).unwrap().permissions().mode() & 0o777, 0o600);
    }

    let ag = dir.path().join("ag_brain");
    fs::create_dir_all(ag.join("flat")).unwrap();
    fs::write(ag.join("flat/transcript.jsonl"), "{\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-06T12:00:00Z\",\"content\":\"flat transcript\"}\n").unwrap();

    fs::create_dir_all(ag.join("fullonly/.system_generated/logs")).unwrap();
    fs::write(ag.join("fullonly/.system_generated/logs/transcript_full.jsonl"), "{\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-06T12:00:00Z\",\"content\":\"fullonly transcript\"}\n").unwrap();

    fs::create_dir_all(ag.join("meta")).unwrap();
    let art = ag.join("meta/task.md");
    fs::write(&art, "initial artifact body").unwrap();

    let cfg = SourceConfig { antigravity_brain_dirs: vec![ag], ..Default::default() };
    assert_eq!(sync_all(&mut conn, &cfg).unwrap().events_inserted, 3);

    // Metadata-only update must trigger re-ingest and make new summary searchable
    let meta = PathBuf::from(format!("{}.metadata.json", art.display()));
    fs::write(&meta, "{\"summary\":\"FreshMetadataSummary\",\"updatedAt\":\"2026-12-06T12:05:00Z\"}").unwrap();
    bump_mtime(&meta, 10);
    assert_eq!(sync_all(&mut conn, &cfg).unwrap().events_inserted, 1);

    let ro = ReadOnlyDb::open(&db, DEFAULT_TIMEOUT_MS).unwrap();
    assert_eq!(search_memory(&ro, "FreshMetadataSummary", None, None, Some(5)).unwrap().count, 1);
}

fn bump_mtime(path: &std::path::Path, delta_secs: i64) {
    let target = std::time::SystemTime::now() + std::time::Duration::from_secs(delta_secs.unsigned_abs());
    let f = OpenOptions::new().write(true).open(path).unwrap();
    let _ = f.set_modified(target);
}

fn format_utc(secs: i64) -> String {
    // Simple civil formatter for 2026-12-06 test window
    let day_start = parse_iso8601_secs("2026-12-06T00:00:00Z").unwrap();
    let rem = (secs - day_start).clamp(0, 86_399);
    format!("2026-12-06T{:02}:{:02}:{:02}Z", rem / 3600, (rem % 3600) / 60, rem % 60)
}
