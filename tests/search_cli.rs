use mathaka::store::open_writable;
use mathaka::util::{cross_harness_key, event_content_hash};
use rusqlite::params;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mathaka")
}

fn run(db: &Path, args: &[&str]) -> Output {
    Command::new(bin())
        .arg("--db")
        .arg(db)
        .args(args)
        .env("NO_COLOR", "1")
        .env_remove("MATHAKA_DB")
        .env_remove("MATHAKA_CONFIG")
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Insert a small deterministic corpus. `events.id` is assigned in insertion order.
fn seed(path: &Path) -> Vec<i64> {
    let mut conn = open_writable(path).unwrap();
    let tx = conn.transaction().unwrap();
    let rows = [
        ("s1", 1, "codex", Some("memory"), 1000, "user", "message", "first turn about rust"),
        ("s1", 2, "codex", Some("memory"), 1001, "assistant", "message", "neighbor-before sqlite wal notes"),
        ("s1", 3, "codex", Some("memory"), 1002, "user", "message", "target-content sqlite tuning"),
        ("s1", 4, "codex", Some("memory"), 1003, "assistant", "message", "neighbor-after sqlite checkpoint"),
        ("s1", 5, "codex", Some("memory"), 1004, "user", "message", "fifth turn"),
        ("s2", 1, "claude", Some("other"), 2000, "assistant", "message", "other-session sqlite unrelated"),
        ("s2", 2, "claude", Some("other"), 2001, "user", "message", "Use --limit to cap results."),
    ];
    let mut ids = Vec::new();
    for (session, seq, harness, repo, ts, role, kind, content) in rows {
        let ck = cross_harness_key(role, content);
        let hash = event_content_hash(harness, session, seq, ts, &ck);
        tx.execute(
            "INSERT INTO events(session_id,seq,harness,repo,ts,role,kind,content,content_hash)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![session, seq, harness, repo, ts, role, kind, content, hash.as_slice()],
        )
        .unwrap();
        ids.push(tx.last_insert_rowid());
    }
    tx.commit().unwrap();
    ids
}

#[test]
fn search_help_and_empty_query_do_not_create_db() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");

    for args in [
        &["search", "--help"][..],
        &["search"][..],
        &["query", "--help"][..],
        &["show", "--help"][..],
        &["show"][..],
    ] {
        let o = run(&db, args);
        assert!(!db.exists(), "created a database for {args:?}");
        if args.first() == Some(&"show") && args.len() == 1 {
            assert!(!o.status.success(), "missing show id should be an error");
            assert!(stderr(&o).contains("requires an event id"), "{}", stderr(&o));
        } else {
            assert!(o.status.success(), "{args:?}: {}", stderr(&o));
            assert!(stdout(&o).contains("EXAMPLES") || stdout(&o).contains("Examples"), "{}", stdout(&o));
        }
    }
}

#[test]
fn invalid_search_arguments_fail_before_creating_db() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");

    let cases: [(&[&str], &str); 6] = [
        (&["search", "foo", "--limit"], "requires a value"),
        (&["search", "foo", "--repo"], "requires a value"),
        (&["search", "foo", "--limit", "abc"], "invalid limit"),
        (&["search", "foo", "--limit", "0"], "invalid limit"),
        (&["search", "foo", "--limit", "51"], "invalid limit"),
        (&["search", "foo", "--wat"], "unknown option"),
    ];
    for (args, needle) in cases {
        let o = run(&db, args);
        assert!(!o.status.success(), "{args:?} unexpectedly succeeded");
        assert!(stderr(&o).contains(needle), "{args:?}: {}", stderr(&o));
        assert!(!db.exists(), "{args:?} created a database");
    }
}

#[test]
fn search_prints_show_commands_and_honors_queries_filters_and_json() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let ids = seed(&db);

    // Unquoted multiword query.
    let o = run(&db, &["search", "sqlite", "tuning"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("target-content"), "{out}");
    assert!(out.contains(&format!("show {}", ids[2])), "{out}");

    // Quoted multiword query arrives as one argument.
    let o = run(&db, &["search", "sqlite tuning"]);
    assert!(stdout(&o).contains("target-content"), "{}", stdout(&o));

    // Custom --db paths produce copyable show commands too.
    let o = run(&db, &["search", "sqlite"]);
    let out = stdout(&o);
    assert!(out.contains("--db"), "{out}");
    assert!(out.contains(&format!("show {}", ids[1])), "{out}");

    // Harness filter.
    let o = run(&db, &["search", "sqlite", "--harness", "claude"]);
    let out = stdout(&o);
    assert!(out.contains("other-session"), "{out}");
    assert!(!out.contains("neighbor-before"), "{out}");

    // Repo filter.
    let o = run(&db, &["search", "sqlite", "--repo", "memory"]);
    let out = stdout(&o);
    assert!(out.contains("neighbor-before"), "{out}");
    assert!(!out.contains("other-session"), "{out}");

    // Limit is validated and honored.
    let o = run(&db, &["search", "sqlite", "--limit", "1"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let show_lines = stdout(&o).lines().filter(|l| l.contains(" show ")).count();
    assert_eq!(show_lines, 1, "{}", stdout(&o));

    // JSON carries the real event id.
    let o = run(&db, &["search", "sqlite", "--json"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let v: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
    let hit_ids: Vec<i64> = v["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_i64().unwrap())
        .collect();
    assert!(hit_ids.contains(&ids[1]), "{hit_ids:?}");

    // `--` makes an option-looking argument literal query text.
    let o = run(&db, &["search", "--", "--limit"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stdout(&o).contains("cap results"), "{}", stdout(&o));
}

#[test]
fn zero_matches_gives_recovery_advice() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    seed(&db);

    let o = run(&db, &["search", "zzzznotfound"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("No hits"), "{out}");
    assert!(out.contains("Try:"), "{out}");
    assert!(out.contains("mathaka sync"), "{out}");
    assert!(out.contains("mathaka stats"), "{out}");

    let o = run(&db, &["search", "zzzznotfound", "--repo", "memory"]);
    assert!(stdout(&o).contains("drop the --repo"), "{}", stdout(&o));
}

#[test]
fn show_marks_the_hit_and_keeps_context_in_one_session() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let ids = seed(&db);
    // Indexed messages can have intervening tool events removed or share a sequence number.
    let conn = open_writable(&db).unwrap();
    conn.execute_batch("UPDATE events SET seq = CASE WHEN seq IN (2, 3) THEN 20 ELSE seq * 10 END WHERE session_id = 's1'").unwrap();
    drop(conn);
    let target = ids[2];

    let o = run(&db, &["show", &target.to_string()]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains(&format!("Event {target}")), "{out}");
    assert!(out.contains("matched event"), "{out}");
    assert!(out.contains("neighbor-before"), "{out}");
    assert!(out.contains("target-content"), "{out}");
    assert!(out.contains("neighbor-after"), "{out}");
    assert!(!out.contains("other-session"), "leaked another session: {out}");
    let before = out.find("neighbor-before").unwrap();
    let hit = out.find("target-content").unwrap();
    let after = out.find("neighbor-after").unwrap();
    assert!(before < hit && hit < after, "{out}");

    let o = run(&db, &["show", "999999"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("no event with id 999999"), "{}", stderr(&o));

    let o = run(&db, &["show", "abc"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("invalid event id"), "{}", stderr(&o));

    let o = run(&db, &["show", "0"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("must be a positive"), "{}", stderr(&o));
}

#[test]
fn first_run_search_still_syncs_into_the_database() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let db = dir.path().join("memory.db");

    let o = Command::new(bin())
        .arg("--db")
        .arg(&db)
        .args(["search", "anything"])
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("NO_COLOR", "1")
        .env_remove("MATHAKA_DB")
        .env_remove("MATHAKA_CONFIG")
        .env_remove("T3_STATE_DB")
        .env_remove("CODEX_HOME")
        .env_remove("CLAUDE_PROJECTS_DIR")
        .env_remove("ANTIGRAVITY_BRAIN_DIRS")
        .env_remove("MATHAKA_BROWSER_DIR")
        .output()
        .unwrap();

    assert!(o.status.success(), "{}", stderr(&o));
    assert!(db.exists(), "first run did not create the database");
    assert!(stderr(&o).contains("first run"), "{}", stderr(&o));
}
