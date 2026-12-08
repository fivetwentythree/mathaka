//! Search UX for conversational questions. A question should behave like its topic words,
//! while literal/technical searches, advanced FTS, filters and limits keep their meaning.

use mathaka::store::{
    open_writable, prepare_fts_query, search_memory, sql_memory, ReadOnlyDb, DEFAULT_TIMEOUT_MS,
};
use tempfile::TempDir;

fn fixture() -> (TempDir, ReadOnlyDb) {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("memory.db");
    let conn = open_writable(&db).unwrap();
    for (session, harness, repo, content) in [
        (
            "s-plan",
            "codex",
            "alpha",
            "We planned the cleaning tasks for the kitchen.",
        ),
        (
            "s-budget",
            "codex",
            "alpha",
            "The planning meeting covered the quarterly roadmap and budget.",
        ),
        (
            "s-garage",
            "codex",
            "alpha",
            "Cleaning the garage shelves took all afternoon.",
        ),
        (
            "s-where",
            "claude",
            "beta",
            "The SQL WHERE clause filters rows.",
        ),
        (
            "s-plan-office",
            "claude",
            "beta",
            "We planned the cleaning tasks for the office.",
        ),
    ] {
        conn.execute(
            "INSERT INTO events(session_id, seq, harness, repo, ts, role, kind, content, content_hash)
             VALUES (?1, 1, ?2, ?3, 0, 'user', 'message', ?4, randomblob(32))",
            rusqlite::params![session, harness, repo, content],
        ).unwrap();
    }
    drop(conn);
    let ro = ReadOnlyDb::open(&db, DEFAULT_TIMEOUT_MS).unwrap();
    (dir, ro)
}

fn sessions(resp: &mathaka::store::SearchResponse) -> Vec<&str> {
    resp.hits.iter().map(|h| h.session_id.as_str()).collect()
}

#[test]
fn question_finds_planned_cleaning_event_without_false_matches() {
    let (_dir, ro) = fixture();
    let resp = search_memory(
        &ro,
        "where did we plan cleaning tasks?",
        None,
        None,
        Some(10),
    )
    .unwrap();

    // Intro words are gone, but "plan" (a topic word) is still part of the BM25 match.
    assert_eq!(resp.query, "plan cleaning tasks");
    let found = sessions(&resp);
    assert!(found.contains(&"s-plan"), "sessions={found:?}");
    assert!(found.contains(&"s-plan-office"), "sessions={found:?}");
    // "planning" alone, or "cleaning" alone, must not be enough.
    assert!(!found.contains(&"s-budget"), "sessions={found:?}");
    assert!(!found.contains(&"s-garage"), "sessions={found:?}");

    let target = resp.hits.iter().find(|h| h.session_id == "s-plan").unwrap();
    let expected_id: i64 = ro
        .conn
        .query_row("SELECT id FROM events WHERE session_id='s-plan'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(target.id, expected_id);
    assert!(
        target.snippet.to_ascii_lowercase().contains("plan"),
        "snippet should show the matching term: {}",
        target.snippet
    );
}

#[test]
fn technical_where_search_keeps_where_as_a_term() {
    let (_dir, ro) = fixture();
    let resp = search_memory(&ro, "where clause", None, None, Some(10)).unwrap();

    for literal in [
        "CAN bus",
        "do while",
        "IT support",
        "my account",
        "the plan",
    ] {
        assert_eq!(prepare_fts_query(literal, false), literal);
    }
    assert_eq!(resp.query, "where clause");
    assert_eq!(sessions(&resp), vec!["s-where"]);
}

#[test]
fn advanced_and_quoted_queries_are_not_rewritten() {
    let (_dir, ro) = fixture();
    for q in [
        "\"quarterly roadmap\"",
        "clean*",
        "\"cleaning tasks\" OR garage",
    ] {
        let resp = search_memory(&ro, q, None, None, Some(10)).unwrap();
        assert_eq!(resp.query, q, "advanced query must be echoed unchanged");
        assert!(!resp.hits.is_empty(), "expected matches for {q}");
    }

    // Even a question-shaped input keeps explicit phrase syntax.
    let q = "where did we plan \"cleaning tasks\"?";
    assert_eq!(prepare_fts_query(q, false), q);
}

#[test]
fn filters_and_limits_still_bound_question_search() {
    let (_dir, ro) = fixture();
    let q = "where did we plan cleaning tasks?";

    assert_eq!(
        search_memory(&ro, q, Some("alpha"), None, Some(10))
            .unwrap()
            .count,
        1
    );
    assert_eq!(
        search_memory(&ro, q, None, Some("codex"), Some(10))
            .unwrap()
            .count,
        1
    );
    let beta = search_memory(&ro, q, Some("beta"), None, Some(10)).unwrap();
    assert_eq!(sessions(&beta), vec!["s-plan-office"]);
    assert_eq!(
        search_memory(&ro, q, Some("gamma"), None, Some(10))
            .unwrap()
            .count,
        0
    );

    let limited = search_memory(&ro, q, None, None, Some(1)).unwrap();
    assert_eq!(limited.count, 1);
    assert!(limited.truncated);

    let filtered = search_memory(&ro, q, Some("alpha"), None, Some(1)).unwrap();
    assert_eq!(filtered.count, 1);
    assert!(!filtered.truncated);
}

#[test]
fn hit_id_is_usable_for_a_followup_lookup() {
    let (_dir, ro) = fixture();
    let mut resp = search_memory(
        &ro,
        "where did we plan cleaning tasks?",
        Some("alpha"),
        None,
        Some(5),
    )
    .unwrap();
    let hit = resp.hits.remove(0);

    let followup = sql_memory(
        &ro,
        &format!("SELECT id, session_id FROM events WHERE id = {}", hit.id),
    )
    .unwrap();
    assert_eq!(followup.row_count, 1);
    assert_eq!(followup.rows[0][0], serde_json::json!(hit.id));
    assert_eq!(followup.rows[0][1], serde_json::json!(hit.session_id));
}

#[test]
fn question_query_stays_on_the_fts_index() {
    let (_dir, ro) = fixture();
    let fts = prepare_fts_query("where did we plan cleaning tasks?", false);
    let plan = sql_memory(
        &ro,
        &format!(
            "EXPLAIN QUERY PLAN SELECT e.id, e.session_id, bm25(events_fts) \
             FROM events_fts JOIN events e ON e.id = events_fts.rowid \
             WHERE events_fts MATCH '{fts}' ORDER BY bm25(events_fts) LIMIT 20"
        ),
    )
    .unwrap();
    let text = serde_json::to_string(&plan.rows).unwrap();
    assert!(text.contains("events_fts VIRTUAL TABLE INDEX"), "{text}");
    assert!(!text.contains("SCAN events\""), "{text}");
}
