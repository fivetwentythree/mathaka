use crate::util::{
    ceil_char_boundary, cross_harness_key, default_data_dir, expand_tilde, floor_char_boundary,
    now_millis, UserConfig,
};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, ToSql, Transaction};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub const DEFAULT_TIMEOUT_MS: u64 = 250;
pub const MAX_ROWS: usize = 50;
pub const MAX_OUTPUT_BYTES: usize = 12 * 1024;
pub const SCHEMA_VERSION: i64 = 2;
const CROSS_DEDUP_WINDOW_SECS: i64 = 90;
const MAX_COLUMN_NAME_BYTES: usize = 64;
const MAX_COLUMNS_BYTES: usize = 4096;
const MAX_ECHO_QUERY_BYTES: usize = 256;

#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub session_id: String,
    pub harness: String,
    pub repo: Option<String>,
    pub project_path: Option<String>,
    pub started_at: i64,
    pub updated_at: i64,
    pub source_path: String,
}

/// An event as parsed from a source. `seq` is not part of it: per-session sequence numbers are
/// assigned at commit time so they stay contiguous and ordered no matter how sync slices land.
#[derive(Debug, Clone)]
pub struct EventRecord {
    pub session_id: String,
    pub harness: String,
    pub repo: Option<String>,
    pub ts: i64,
    pub role: String,
    pub kind: String,
    pub content: String,
    pub content_hash: [u8; 32],
    pub cross_key: [u8; 32],
}

#[derive(Debug, Clone, Default)]
pub struct Watermark {
    pub source_path: String,
    pub inode: i64,
    pub byte_offset: i64,
    /// Nanoseconds since the Unix epoch, so same-second rewrites are still noticed.
    pub mtime: i64,
    pub last_rowid: i64,
    /// Content fingerprint of the consumed prefix (0 = unknown, e.g. pre-v2 watermark).
    pub fp: i64,
}

/// Rows that a unit makes obsolete. Applied in the same transaction as the unit's inserts.
#[derive(Debug, Clone)]
pub enum Purge {
    /// Drop every event and the session row (e.g. a T3 thread that was deleted).
    Session { harness: String, session_id: String },
    /// A log was rewritten and fully re-read: drop non-artifact rows the re-read did not emit.
    StaleMessages { harness: String, session_id: String },
    /// An artifact changed: drop older versions of the same artifact.
    StaleArtifact { session_id: String, name: String },
}

#[derive(Debug, Default)]
pub struct SourceUnit {
    pub bytes_read: u64,
    pub sessions: Vec<SessionRecord>,
    pub events: Vec<EventRecord>,
    pub watermarks: Vec<Watermark>,
    pub purges: Vec<Purge>,
}

pub fn default_db_path() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("MATHAKA_DB") {
        if !p.trim().is_empty() {
            return Ok(expand_tilde(Path::new(p.trim())));
        }
    }
    if let Some(p) = UserConfig::load_default()?.db_path {
        return Ok(expand_tilde(&p));
    }
    Ok(default_data_dir().join("memory.db"))
}

pub fn open_writable(path: &Path) -> rusqlite::Result<Connection> {
    // Only tighten permissions on things this call creates. Never chmod a directory or file the
    // user already owns: that could lock collaborators or services out of a shared project dir.
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.exists() {
            let _ = std::fs::create_dir_all(parent);
            restrict_mode(parent, 0o700);
        }
    }
    let created = !path.exists();
    let conn = Connection::open(path)?;
    if created {
        restrict_mode(path, 0o600);
    }
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA mmap_size=268435456;
         PRAGMA cache_size=-65536; PRAGMA temp_store=MEMORY; PRAGMA busy_timeout=5000;
         CREATE TABLE IF NOT EXISTS sessions (
             session_id TEXT PRIMARY KEY, harness TEXT, repo TEXT, project_path TEXT,
             started_at INTEGER, updated_at INTEGER, source_path TEXT);
         CREATE TABLE IF NOT EXISTS events (
             id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, seq INTEGER NOT NULL,
             harness TEXT NOT NULL, repo TEXT, ts INTEGER NOT NULL, role TEXT NOT NULL,
             kind TEXT NOT NULL, content TEXT NOT NULL, content_hash BLOB UNIQUE);
         CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(
             content, content='events', content_rowid='id', tokenize='porter unicode61');
         CREATE TRIGGER IF NOT EXISTS events_ai AFTER INSERT ON events BEGIN
             INSERT INTO events_fts(rowid, content) VALUES (new.id, new.content); END;
         CREATE TRIGGER IF NOT EXISTS events_ad AFTER DELETE ON events BEGIN
             INSERT INTO events_fts(events_fts, rowid, content)
             VALUES('delete', old.id, old.content); END;
         CREATE INDEX IF NOT EXISTS idx_events_repo_ts ON events(repo, ts DESC);
         CREATE INDEX IF NOT EXISTS idx_events_session_seq ON events(session_id, seq);
         CREATE TABLE IF NOT EXISTS watermarks (
             source_path TEXT PRIMARY KEY, inode INTEGER, byte_offset INTEGER, mtime INTEGER,
             last_rowid INTEGER, fp INTEGER);",
    )?;
    if created {
        for suffix in ["-wal", "-shm"] {
            let side = PathBuf::from(format!("{}{suffix}", path.display()));
            if side.exists() {
                restrict_mode(&side, 0o600);
            }
        }
    }
    migrate(&conn)?;
    Ok(conn)
}

/// Bring any older database up to `SCHEMA_VERSION` in place, so an upgraded index behaves like a
/// freshly built one (cross-harness dedup keys backfilled, sequences renumbered).
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }
    let has_fp = conn
        .prepare("SELECT 1 FROM pragma_table_info('watermarks') WHERE name='fp'")?
        .exists([])?;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let res = (|| -> rusqlite::Result<()> {
        if !has_fp {
            conn.execute_batch("ALTER TABLE watermarks ADD COLUMN fp INTEGER")?;
        }
        // Only content changes must touch FTS; renumbering seq must not rewrite the index.
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS events_au;
             CREATE TRIGGER events_au AFTER UPDATE OF content ON events BEGIN
                 INSERT INTO events_fts(events_fts, rowid, content)
                 VALUES('delete', old.id, old.content);
                 INSERT INTO events_fts(rowid, content) VALUES (new.id, new.content); END;
             DROP TABLE IF EXISTS dedup_keys;
             CREATE TABLE dedup_keys (
                 event_id INTEGER PRIMARY KEY, cross_key BLOB NOT NULL, harness TEXT NOT NULL,
                 repo TEXT, ts INTEGER NOT NULL);
             CREATE INDEX idx_dedup_key ON dedup_keys(cross_key);",
        )?;
        {
            let mut read = conn.prepare("SELECT id, harness, repo, ts, role, content FROM events")?;
            let mut ins = conn.prepare(
                "INSERT INTO dedup_keys(event_id, cross_key, harness, repo, ts) VALUES (?1,?2,?3,?4,?5)",
            )?;
            let mut rows = read.query([])?;
            while let Some(r) = rows.next()? {
                let (role, content): (String, String) = (r.get(4)?, r.get(5)?);
                let key = cross_harness_key(&role, &content);
                ins.execute(params![
                    r.get::<_, i64>(0)?,
                    key.as_slice(),
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?
                ])?;
            }
        }
        conn.execute_batch(
            "UPDATE events SET seq = r.rn FROM (
                 SELECT id, ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY ts, id) AS rn
                 FROM events) AS r
             WHERE events.id = r.id AND events.seq != r.rn;",
        )?;
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
    })();
    match res {
        Ok(()) => conn.execute_batch("COMMIT"),
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

#[cfg(unix)]
fn restrict_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn restrict_mode(_path: &Path, _mode: u32) {}

pub fn load_watermarks(conn: &Connection) -> rusqlite::Result<HashMap<String, Watermark>> {
    let mut stmt = conn.prepare(
        "SELECT source_path, COALESCE(inode,0), COALESCE(byte_offset,0), COALESCE(mtime,0),
                COALESCE(last_rowid,0), COALESCE(fp,0) FROM watermarks",
    )?;
    let mut map = HashMap::new();
    for w in stmt.query_map([], |r| {
        Ok(Watermark {
            source_path: r.get(0)?,
            inode: r.get(1)?,
            byte_offset: r.get(2)?,
            mtime: r.get(3)?,
            last_rowid: r.get(4)?,
            fp: r.get(5)?,
        })
    })? {
        let w = w?;
        map.insert(w.source_path.clone(), w);
    }
    Ok(map)
}

/// Commit units in transactions of ~5,000 events. A unit's watermarks, purges, and events land
/// in the same transaction, so a failed write never advances a watermark past lost events.
pub fn commit_units(conn: &mut Connection, units: &[SourceUnit]) -> rusqlite::Result<usize> {
    let mut inserted = 0usize;
    let mut idx = 0;
    while idx < units.len() {
        let start = idx;
        let mut count = 0usize;
        while idx < units.len() && (idx == start || count + units[idx].events.len() <= 5_000) {
            count += units[idx].events.len();
            idx += 1;
        }
        let tx = conn.transaction()?;
        inserted += commit_batch(&tx, &units[start..idx])?;
        tx.commit()?;
    }
    Ok(inserted)
}

fn commit_batch(tx: &Transaction<'_>, units: &[SourceUnit]) -> rusqlite::Result<usize> {
    let mut s_stmt = tx.prepare_cached(
        "INSERT INTO sessions(session_id, harness, repo, project_path, started_at, updated_at, source_path)
         VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(session_id) DO UPDATE SET
           repo=COALESCE(excluded.repo, sessions.repo),
           project_path=COALESCE(excluded.project_path, sessions.project_path),
           started_at=MIN(COALESCE(sessions.started_at, excluded.started_at), excluded.started_at),
           updated_at=MAX(COALESCE(sessions.updated_at, excluded.updated_at), excluded.updated_at),
           source_path=COALESCE(sessions.source_path, excluded.source_path)",
    )?;
    let mut repo_fill =
        tx.prepare_cached("UPDATE events SET repo=?2 WHERE session_id=?1 AND repo IS NULL")?;
    // Same turn mirrored by another harness: same content, nearby time, compatible repo.
    let mut d_chk = tx.prepare_cached(
        "SELECT 1 FROM dedup_keys WHERE cross_key=?1 AND harness!=?2 AND ts BETWEEN ?3 AND ?4
           AND (repo IS NULL OR ?5 IS NULL OR repo=?5) LIMIT 1",
    )?;
    let mut d_ins = tx.prepare_cached(
        "INSERT INTO dedup_keys(event_id, cross_key, harness, repo, ts) VALUES(?1,?2,?3,?4,?5)",
    )?;
    let mut tail_q = tx.prepare_cached(
        "SELECT seq, ts FROM events WHERE session_id=?1 ORDER BY seq DESC LIMIT 1",
    )?;
    let mut e_stmt = tx.prepare_cached(
        "INSERT OR IGNORE INTO events(session_id,seq,harness,repo,ts,role,kind,content,content_hash)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
    )?;
    let mut w_stmt = tx.prepare_cached(
        "INSERT INTO watermarks(source_path,inode,byte_offset,mtime,last_rowid,fp)
         VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT(source_path) DO UPDATE SET inode=excluded.inode,
           byte_offset=excluded.byte_offset, mtime=excluded.mtime,
           last_rowid=excluded.last_rowid, fp=excluded.fp",
    )?;

    let mut inserted = 0usize;
    // session -> (last seq, max ts); sessions whose order or density changed get renumbered.
    let mut tails: HashMap<String, (i64, i64)> = HashMap::new();
    let mut renumber: HashSet<String> = HashSet::new();

    for u in units {
        for s in &u.sessions {
            s_stmt.execute(params![
                s.session_id,
                s.harness,
                s.repo,
                s.project_path,
                s.started_at,
                s.updated_at,
                s.source_path
            ])?;
            if let Some(ref r) = s.repo {
                repo_fill.execute(params![s.session_id, r])?;
            }
        }
        for e in &u.events {
            let lo = e.ts.saturating_sub(CROSS_DEDUP_WINDOW_SECS);
            let hi = e.ts.saturating_add(CROSS_DEDUP_WINDOW_SECS);
            if d_chk.exists(params![e.cross_key.as_slice(), e.harness, lo, hi, e.repo])? {
                continue;
            }
            if !tails.contains_key(&e.session_id) {
                let t = tail_q
                    .query_row([&e.session_id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?
                    .unwrap_or((0, i64::MIN));
                tails.insert(e.session_id.clone(), t);
            }
            let tail = tails.get_mut(&e.session_id).expect("tail cached above");
            let seq = tail.0 + 1;
            let changed = e_stmt.execute(params![
                e.session_id,
                seq,
                e.harness,
                e.repo,
                e.ts,
                e.role,
                e.kind,
                e.content,
                e.content_hash.as_slice()
            ])?;
            if changed == 0 {
                continue;
            }
            d_ins.execute(params![
                tx.last_insert_rowid(),
                e.cross_key.as_slice(),
                e.harness,
                e.repo,
                e.ts
            ])?;
            if e.ts < tail.1 {
                renumber.insert(e.session_id.clone());
            }
            *tail = (seq, tail.1.max(e.ts));
            inserted += 1;
        }
        let keep: HashSet<[u8; 32]> = u.events.iter().map(|e| e.content_hash).collect();
        for p in &u.purges {
            if let Some(sid) = apply_purge(tx, p, &keep)? {
                tails.remove(&sid);
                renumber.insert(sid);
            }
        }
        for w in &u.watermarks {
            w_stmt.execute(params![
                w.source_path,
                w.inode,
                w.byte_offset,
                w.mtime,
                w.last_rowid,
                w.fp
            ])?;
        }
    }

    let mut renum = tx.prepare_cached(
        "UPDATE events SET seq = r.rn FROM (
             SELECT id, ROW_NUMBER() OVER (ORDER BY ts, id) AS rn FROM events WHERE session_id=?1
         ) AS r WHERE events.id = r.id AND events.seq != r.rn",
    )?;
    for sid in &renumber {
        renum.execute([sid])?;
    }
    Ok(inserted)
}

/// Returns the session id when any row was removed (so the caller renumbers it).
fn apply_purge(
    tx: &Transaction<'_>,
    p: &Purge,
    keep: &HashSet<[u8; 32]>,
) -> rusqlite::Result<Option<String>> {
    let (sid, ids): (&str, Vec<i64>) = match p {
        Purge::Session { harness, session_id } => {
            tx.execute(
                "DELETE FROM sessions WHERE session_id=?1 AND harness=?2",
                params![session_id, harness],
            )?;
            let mut s = tx.prepare_cached("SELECT id FROM events WHERE session_id=?1 AND harness=?2")?;
            let ids = s
                .query_map(params![session_id, harness], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            (session_id.as_str(), ids)
        }
        Purge::StaleMessages { harness, session_id } => {
            let mut s = tx.prepare_cached(
                "SELECT id, content_hash FROM events
                 WHERE session_id=?1 AND harness=?2 AND kind != 'artifact'",
            )?;
            let ids = stale_ids(&mut s, params![session_id, harness], keep, |_: &str| true)?;
            (session_id.as_str(), ids)
        }
        Purge::StaleArtifact { session_id, name } => {
            let mut s = tx.prepare_cached(
                "SELECT id, content_hash, content FROM events
                 WHERE session_id=?1 AND harness='antigravity' AND kind='artifact'",
            )?;
            let (plain, tagged) = (format!("{name}\n"), format!("[{name}] "));
            let ids = stale_ids(&mut s, params![session_id], keep, |content: &str| {
                content.starts_with(&plain) || content.starts_with(&tagged)
            })?;
            (session_id.as_str(), ids)
        }
    };
    if ids.is_empty() {
        return Ok(None);
    }
    let mut del_k = tx.prepare_cached("DELETE FROM dedup_keys WHERE event_id=?1")?;
    let mut del_e = tx.prepare_cached("DELETE FROM events WHERE id=?1")?;
    for id in &ids {
        del_k.execute([id])?;
        del_e.execute([id])?;
    }
    Ok(Some(sid.to_string()))
}

fn stale_ids(
    stmt: &mut rusqlite::CachedStatement<'_>,
    args: impl rusqlite::Params,
    keep: &HashSet<[u8; 32]>,
    matches: impl Fn(&str) -> bool,
) -> rusqlite::Result<Vec<i64>> {
    let with_content = stmt.column_count() > 2;
    let mut out = Vec::new();
    let mut rows = stmt.query(args)?;
    while let Some(r) = rows.next()? {
        let hash: Vec<u8> = r.get(1)?;
        if with_content && !matches(&r.get::<_, String>(2)?) {
            continue;
        }
        if <[u8; 32]>::try_from(hash.as_slice()).map_or(true, |h| !keep.contains(&h)) {
            out.push(r.get(0)?);
        }
    }
    Ok(out)
}

pub struct ReadOnlyDb {
    pub conn: Connection,
    deadline_ms: Arc<AtomicI64>,
    timeout_ms: u64,
}

impl ReadOnlyDb {
    pub fn open(path: &Path, timeout_ms: u64) -> rusqlite::Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let busy = timeout_ms.min(200);
        conn.execute_batch(&format!(
            "PRAGMA busy_timeout={busy}; PRAGMA query_only=ON; PRAGMA mmap_size=268435456;
             PRAGMA cache_size=-65536; PRAGMA temp_store=MEMORY;"
        ))?;
        let _ = conn.prepare("SELECT rowid FROM events_fts WHERE events_fts MATCH 'a' LIMIT 0");
        conn.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Select
            | AuthAction::Read { .. }
            | AuthAction::Function { .. }
            | AuthAction::Recursive => Authorization::Allow,
            AuthAction::Pragma {
                pragma_name: "data_version" | "table_info" | "table_xinfo",
                pragma_value: None,
            } => Authorization::Allow,
            _ => Authorization::Deny,
        }));
        let deadline_ms = Arc::new(AtomicI64::new(i64::MAX));
        let dl = Arc::clone(&deadline_ms);
        conn.progress_handler(1_000, Some(move || now_millis() >= dl.load(Ordering::Relaxed)));
        Ok(Self { conn, deadline_ms, timeout_ms })
    }

    fn arm(&self) -> TimeoutGuard<'_> {
        let deadline = now_millis().saturating_add(self.timeout_ms as i64);
        self.deadline_ms.store(deadline, Ordering::Relaxed);
        TimeoutGuard(self)
    }
}

struct TimeoutGuard<'a>(&'a ReadOnlyDb);
impl Drop for TimeoutGuard<'_> {
    fn drop(&mut self) {
        self.0.deadline_ms.store(i64::MAX, Ordering::Relaxed);
    }
}

#[derive(Debug, Serialize)]
pub struct SearchHit {
    pub id: i64,
    pub session_id: String,
    pub seq: i64,
    pub harness: String,
    pub repo: Option<String>,
    pub ts: i64,
    pub role: String,
    pub kind: String,
    pub snippet: String,
    pub score: f64,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub query: String,
    pub hits: Vec<SearchHit>,
    pub count: usize,
    pub truncated: bool,
    pub elapsed_ms: f64,
}

#[derive(Debug, Serialize)]
pub struct SqlResponse {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub row_count: usize,
    pub truncated: bool,
    pub elapsed_ms: f64,
}

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    format!("{}...", &s[..floor_char_boundary(s, max.saturating_sub(3))])
}

fn json_len<T: Serialize>(v: &T) -> usize {
    serde_json::to_vec(v).map(|b| b.len()).unwrap_or(usize::MAX)
}

pub fn search_memory(
    db: &ReadOnlyDb,
    query: &str,
    repo: Option<&str>,
    harness: Option<&str>,
    limit: Option<usize>,
) -> Result<SearchResponse, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err("query must not be empty".into());
    }
    let lim = limit.unwrap_or(20).clamp(1, MAX_ROWS);
    let t0 = Instant::now();
    let mut resp = match run_fts(db, &prepare_fts_query(trimmed, false), repo, harness, lim) {
        Ok(r) => r,
        Err(e) if e.contains("fts5: syntax error") || e.contains("no such column") => {
            run_fts(db, &prepare_fts_query(trimmed, true), repo, harness, lim)?
        }
        Err(e) => return Err(e),
    };
    resp.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    // Exact cap on the serialized response, whatever the query or snippets look like.
    while json_len(&resp) > MAX_OUTPUT_BYTES && resp.hits.pop().is_some() {
        resp.truncated = true;
    }
    resp.count = resp.hits.len();
    Ok(resp)
}

fn run_fts(
    db: &ReadOnlyDb,
    fts_query: &str,
    repo: Option<&str>,
    harness: Option<&str>,
    limit: usize,
) -> Result<SearchResponse, String> {
    let _g = db.arm();
    let repo_f = repo.filter(|s| !s.trim().is_empty()).map(str::trim);
    let harness_f = harness.filter(|s| !s.trim().is_empty()).map(str::trim);
    let mut pv: Vec<Box<dyn ToSql>> = vec![Box::new(fts_query.to_string())];

    let select = "SELECT e.id,e.session_id,e.seq,e.harness,e.repo,e.ts,e.role,e.kind,e.content,r.score";
    let sql = if repo_f.is_none() && harness_f.is_none() {
        pv.push(Box::new((limit + 1) as i64));
        format!(
            "{select}
             FROM (SELECT rowid AS id, bm25(events_fts) AS score FROM events_fts
                   WHERE events_fts MATCH ?1 ORDER BY score LIMIT ?2) r
             JOIN events e ON e.id=r.id ORDER BY r.score"
        )
    } else {
        let mut inner = String::from(
            "SELECT e.id AS id, bm25(events_fts) AS score FROM events_fts
             JOIN events e ON e.id=events_fts.rowid WHERE events_fts MATCH ?1",
        );
        let mut idx = 2;
        if let Some(r) = repo_f {
            inner.push_str(&format!(" AND e.repo=?{idx}"));
            pv.push(Box::new(r.to_string()));
            idx += 1;
        }
        if let Some(h) = harness_f {
            inner.push_str(&format!(" AND e.harness=?{idx}"));
            pv.push(Box::new(h.to_string()));
            idx += 1;
        }
        inner.push_str(&format!(" ORDER BY score LIMIT ?{idx}"));
        pv.push(Box::new((limit + 1) as i64));
        format!(
            "{select} FROM ({inner}) r JOIN events e ON e.id=r.id ORDER BY r.score"
        )
    };

    let refs: Vec<&dyn ToSql> = pv.iter().map(|b| b.as_ref()).collect();
    let mut stmt = db.conn.prepare(&sql).map_err(|e| format!("search prepare error: {e}"))?;
    let mut rows = stmt.query(refs.as_slice()).map_err(|e| format!("search execute error: {e}"))?;
    let terms: Vec<String> = fts_query
        .split_whitespace()
        .map(|t| t.trim_matches(['"', '*', '(', ')']).to_ascii_lowercase())
        .filter(|t| !t.is_empty() && !matches!(t.as_str(), "and" | "or" | "not" | "near"))
        .collect();

    let mut hits = Vec::with_capacity(limit.min(32));
    let mut truncated = false;
    while let Some(row) = rows.next().map_err(|e| format!("search row error: {e}"))? {
        if hits.len() >= limit {
            truncated = true;
            break;
        }
        let content: String = row.get(8).map_err(|e| e.to_string())?;
        hits.push(SearchHit {
            id: row.get(0).map_err(|e| e.to_string())?,
            session_id: row.get(1).map_err(|e| e.to_string())?,
            seq: row.get(2).map_err(|e| e.to_string())?,
            harness: row.get(3).map_err(|e| e.to_string())?,
            repo: row.get(4).map_err(|e| e.to_string())?,
            ts: row.get(5).map_err(|e| e.to_string())?,
            role: row.get(6).map_err(|e| e.to_string())?,
            kind: row.get(7).map_err(|e| e.to_string())?,
            snippet: make_snippet(&content, &terms, 200),
            score: row.get(9).map_err(|e| e.to_string())?,
        });
    }
    let count = hits.len();
    Ok(SearchResponse {
        query: clip(fts_query, MAX_ECHO_QUERY_BYTES),
        hits,
        count,
        truncated,
        elapsed_ms: 0.0,
    })
}

pub fn sql_memory(db: &ReadOnlyDb, sql: &str) -> Result<SqlResponse, String> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err("sql must not be empty".into());
    }
    let t0 = Instant::now();
    let _g = db.arm();
    let mut stmt = db.conn.prepare(trimmed).map_err(|e| format!("sql rejected/error: {e}"))?;

    // Column names count against the cap too: clip each and stop once the header is full.
    let mut truncated = false;
    let mut cols: Vec<String> = Vec::new();
    let mut cols_bytes = 2usize;
    for i in 0..stmt.column_count() {
        let name = stmt.column_name(i).unwrap_or("?");
        let c = clip(name, MAX_COLUMN_NAME_BYTES);
        truncated |= c.len() != name.len();
        let add = json_len(&c) + 1;
        if cols_bytes + add > MAX_COLUMNS_BYTES {
            truncated = true;
            break;
        }
        cols_bytes += add;
        cols.push(c);
    }

    let mut cur = stmt.query([]).map_err(|e| format!("sql execution error: {e}"))?;
    let mut out: Vec<Vec<Value>> = Vec::new();
    let mut bytes = 128 + cols_bytes;
    while let Some(row) = cur.next().map_err(|e| format!("sql execution error: {e}"))? {
        if out.len() >= MAX_ROWS {
            truncated = true;
            break;
        }
        let mut vals = Vec::with_capacity(cols.len());
        for i in 0..cols.len() {
            vals.push(match row.get_ref(i).map_err(|e| e.to_string())? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => Value::from(n),
                ValueRef::Real(f) => Value::from(f),
                ValueRef::Text(b) => {
                    let s = String::from_utf8_lossy(b);
                    if s.len() > 2048 {
                        truncated = true;
                    }
                    Value::String(clip(&s, 2048))
                }
                ValueRef::Blob(b) => Value::String(format!("<blob {} bytes>", b.len())),
            });
        }
        let rb = json_len(&vals) + 1;
        if bytes + rb > MAX_OUTPUT_BYTES {
            truncated = true;
            if out.is_empty() {
                // One very wide row: shrink every cell evenly instead of returning nothing.
                let per_col = (MAX_OUTPUT_BYTES.saturating_sub(bytes + 64) / cols.len().max(1))
                    .max(32);
                for v in &mut vals {
                    if let Value::String(s) = v {
                        *s = clip(s, per_col);
                    }
                }
                out.push(vals);
            }
            break;
        }
        bytes += rb;
        out.push(vals);
    }

    let mut resp = SqlResponse {
        columns: cols,
        rows: out,
        row_count: 0,
        truncated,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    };
    while json_len(&resp) > MAX_OUTPUT_BYTES && resp.rows.pop().is_some() {
        resp.truncated = true;
    }
    resp.row_count = resp.rows.len();
    Ok(resp)
}

const QUESTION_INTERROGATIVES: &[&str] =
    &["where", "when", "why", "how", "what", "who", "whom", "whose", "which"];
const QUESTION_AUX: &[&str] = &[
    "did", "do", "does", "is", "are", "was", "were", "am", "can", "could", "should", "would",
    "will", "shall", "may", "might", "must", "have", "has", "had",
];
const QUESTION_PRONOUNS: &[&str] = &[
    "i", "we", "you", "he", "she", "it", "they", "me", "us", "them", "my", "our", "your", "their",
    "this", "that", "these", "those",
];

fn word_and_rest(input: &str) -> (&str, &str) {
    let (word, rest) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
    (word, rest.trim_start())
}

/// Recognize a question opening before discarding any words. A bare auxiliary can also be a
/// technical term ("CAN bus", "do while"), and an ordinary keyword query must keep it.
fn question_topic(raw: &str) -> &str {
    let input = raw.trim().trim_end_matches('?').trim_end();
    let (first, after_first) = word_and_rest(input);
    let (second, after_second) = word_and_rest(after_first);
    let among = |word: &str, choices: &[&str]| choices.iter().any(|x| word.eq_ignore_ascii_case(x));
    let is_wh_question = among(first, QUESTION_INTERROGATIVES);
    let mut topic = if is_wh_question && among(second, QUESTION_AUX) {
        let (subject, rest) = word_and_rest(after_second);
        if among(subject, QUESTION_PRONOUNS) { rest } else { after_second }
    } else if (first.eq_ignore_ascii_case("how") && second.eq_ignore_ascii_case("to"))
        || (among(first, QUESTION_AUX) && among(second, QUESTION_PRONOUNS))
    {
        after_second
    } else {
        return raw;
    };
    let (article, rest) = word_and_rest(topic);
    if among(article, &["the", "a", "an"]) {
        topic = rest;
    }
    if topic.is_empty() { raw } else { topic }
}

pub fn prepare_fts_query(raw: &str, force_quote: bool) -> String {
    let has_syntax = raw.contains('"') || raw.contains("NEAR(") || raw.ends_with('*')
        || raw.split_whitespace().any(|term| matches!(term, "AND" | "OR" | "NOT"));
    if !force_quote && has_syntax {
        return raw.into();
    }
    let terms = if force_quote { raw } else { question_topic(raw) };
    let parts: Vec<String> = terms
        .split_whitespace()
        .filter_map(|t| {
            let c = t.replace('"', "");
            let plain = c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'*');
            if c.is_empty() {
                None
            } else if force_quote || !plain {
                Some(format!("\"{c}\""))
            } else {
                Some(c)
            }
        })
        .collect();
    if parts.is_empty() {
        format!("\"{}\"", raw.replace('"', ""))
    } else {
        parts.join(" ")
    }
}

fn make_snippet(content: &str, terms: &[String], window: usize) -> String {
    let lower = content.to_ascii_lowercase();
    let found = terms.iter().find_map(|t| lower.find(t.as_str()).map(|p| (p, t.len())));
    let (mut start, mut end, span) = if let Some((pos, len)) = found {
        let start = ceil_char_boundary(content, pos.saturating_sub(window / 2));
        let end = floor_char_boundary(content, (start + window).min(content.len()));
        (start, end, Some((pos, (pos + len).min(end))))
    } else {
        (0, floor_char_boundary(content, window.min(content.len())), None)
    };
    // Snap snippet edges to nearby whitespace so excerpts don't start or end mid-word.
    let (match_start, match_end) = span.unwrap_or((end, start));
    if start > 0 {
        let limit = match_start.min(floor_char_boundary(content, (start + 24).min(content.len())));
        if limit > start {
            if let Some(ws) = content[start..limit].find(char::is_whitespace) {
                let next = start + ws;
                let trimmed = content[next..limit].trim_start();
                let snapped = limit - trimmed.len();
                if snapped <= match_start && content.is_char_boundary(snapped) {
                    start = snapped;
                }
            }
        }
    }
    if end < content.len() {
        let floor = match_end.max(ceil_char_boundary(content, end.saturating_sub(24)));
        if end > floor {
            if let Some(ws) = content[floor..end].rfind(char::is_whitespace) {
                let snapped = floor + ws;
                if snapped >= match_end && content.is_char_boundary(snapped) {
                    end = snapped;
                }
            }
        }
    }
    let mut out = String::with_capacity(window + 16);
    if start > 0 {
        out.push_str("...");
    }
    match span {
        Some((ms, me))
            if ms >= start
                && me <= end
                && content.is_char_boundary(ms)
                && content.is_char_boundary(me) =>
        {
            out.push_str(&content[start..ms]);
            out.push('[');
            out.push_str(&content[ms..me]);
            out.push(']');
            out.push_str(&content[me..end]);
        }
        _ => out.push_str(&content[start..end]),
    }
    if end < content.len() {
        out.push_str("...");
    }
    out
}
