use crate::store::{
    commit_units, load_watermarks, EventRecord, Purge, SessionRecord, SourceUnit, Watermark,
};
use crate::util::{
    cross_harness_key, default_browser_dir, event_content_hash, expand_tilde, home_dir,
    is_codex_boilerplate, now_secs, parse_iso8601_secs, sanitize_message, sanitize_tool_output,
    unwrap_user_prompt, RepoResolver, UserConfig, MAX_ARTIFACT_BYTES, MAX_MESSAGE_BYTES,
};
use memchr::memmem;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// What earlier syncs learned about a session, so a resumed read keeps its identity and repo.
#[derive(Default)]
struct Known {
    by_path: HashMap<String, (String, Option<String>, Option<String>)>,
    by_session: HashMap<String, (Option<String>, Option<String>)>,
}

impl Known {
    fn resolve(&self, src: &str, derived_sid: impl FnOnce() -> String) -> (String, Option<String>, Option<String>) {
        if let Some(hit) = self.by_path.get(src) {
            return hit.clone();
        }
        let sid = derived_sid();
        let (repo, proj) = self.by_session.get(&sid).cloned().unwrap_or((None, None));
        (sid, repo, proj)
    }
}

#[derive(Debug, Default, Clone)]
pub struct SourceConfig {
    pub t3_db_path: Option<PathBuf>,
    pub codex_roots: Vec<PathBuf>,
    pub antigravity_brain_dirs: Vec<PathBuf>,
    pub claude_projects_dirs: Vec<PathBuf>,
    pub browser_dirs: Vec<PathBuf>,
}

impl SourceConfig {
    pub fn discover_default() -> Result<Self, String> {
        let cfg = UserConfig::load_default()?;
        let home = home_dir();

        let t3_db_path = (!cfg.is_disabled("t3"))
            .then(|| {
                let p = env_path("T3_STATE_DB")
                    .or_else(|| cfg.t3_db_path.as_deref().map(expand_tilde))
                    .unwrap_or_else(|| home.join(".t3/userdata/statev2.sqlite"));
                p.is_file().then_some(p)
            })
            .flatten();

        let mut codex_roots = Vec::new();
        if !cfg.is_disabled("codex") {
            let base = env_path("CODEX_HOME").unwrap_or_else(|| home.join(".codex"));
            push_dirs(&mut codex_roots, &[base.join("sessions"), base.join("archived_sessions")]);
            push_dirs(&mut codex_roots, &cfg.codex_dirs);
        }

        let mut antigravity_brain_dirs = Vec::new();
        if !cfg.is_disabled("antigravity") {
            if let Ok(rd) = std::fs::read_dir(home.join(".gemini")) {
                for e in rd.flatten() {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if n.starts_with("antigravity") && !n.contains("backup") {
                        push_dirs(&mut antigravity_brain_dirs, &[e.path().join("brain")]);
                    }
                }
            }
            if let Ok(rd) = std::fs::read_dir(home.join(".t3/userdata/providers/antigravity")) {
                for e in rd.flatten() {
                    push_dirs(&mut antigravity_brain_dirs, &[e.path().join("antigravity-acp/brain")]);
                }
            }
            if let Ok(env_d) = std::env::var("ANTIGRAVITY_BRAIN_DIRS") {
                let extra: Vec<PathBuf> = std::env::split_paths(&env_d).collect();
                push_dirs(&mut antigravity_brain_dirs, &extra);
            }
            push_dirs(&mut antigravity_brain_dirs, &cfg.antigravity_brain_dirs);
        }

        let mut claude_projects_dirs = Vec::new();
        if !cfg.is_disabled("claude") {
            let base =
                env_path("CLAUDE_PROJECTS_DIR").unwrap_or_else(|| home.join(".claude/projects"));
            push_dirs(&mut claude_projects_dirs, &[base]);
            push_dirs(&mut claude_projects_dirs, &cfg.claude_projects_dirs);
        }

        let mut browser_dirs = Vec::new();
        if !cfg.is_disabled("gemini_web") && !cfg.is_disabled("browser") {
            push_dirs(&mut browser_dirs, &[default_browser_dir()]);
            push_dirs(&mut browser_dirs, &cfg.browser_dirs);
        }

        Ok(Self {
            t3_db_path,
            codex_roots,
            antigravity_brain_dirs,
            claude_projects_dirs,
            browser_dirs,
        })
    }
}

/// Refuse to write (database or generated configs) at a path that aliases a read-only source.
pub fn assert_output_safe(out: &Path, cfg: &SourceConfig) -> Result<(), String> {
    let out_c = canon(out);
    if let Some(ref t3) = cfg.t3_db_path {
        if out_c == canon(t3) || same_file(out, t3) {
            return Err(format!(
                "refusing to write to {}: aliases read-only T3 source {}",
                out.display(),
                t3.display()
            ));
        }
    }
    let dirs = cfg
        .codex_roots
        .iter()
        .chain(&cfg.antigravity_brain_dirs)
        .chain(&cfg.claude_projects_dirs)
        .chain(&cfg.browser_dirs);
    for dir in dirs {
        if out_c.starts_with(canon(dir)) {
            return Err(format!(
                "refusing to write to {}: inside read-only source dir {}",
                out.display(),
                dir.display()
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct SyncStats {
    pub elapsed_ms: f64,
    pub bytes_scanned: u64,
    pub files_checked: usize,
    pub files_ingested: usize,
    pub events_parsed: usize,
    pub events_inserted: usize,
    pub sessions_upserted: usize,
}

#[derive(Clone, Copy)]
enum WorkKind {
    Codex,
    Claude,
    AgTranscript,
    AgArtifact,
    GeminiWeb,
}

struct FileJob {
    kind: WorkKind,
    path: PathBuf,
    conv_id: String,
    stat: (i64, i64, i64),
    fp_size: i64,
    fp_mtime: i64,
}

pub fn sync_all(conn: &mut Connection, cfg: &SourceConfig) -> Result<SyncStats, String> {
    let t0 = Instant::now();
    let wms = load_watermarks(conn).map_err(|e| e.to_string())?;
    let wm_ref = &wms;

    let ((c_tot, c_jobs), (a_tot, a_jobs), (cl_tot, cl_jobs), (b_tot, b_jobs)) = std::thread::scope(|s| {
        let h1 = s.spawn(|| discover_jsonl(&cfg.codex_roots, WorkKind::Codex, wm_ref));
        let h2 = s.spawn(|| discover_ag(&cfg.antigravity_brain_dirs, wm_ref));
        let h3 = s.spawn(|| discover_jsonl(&cfg.claude_projects_dirs, WorkKind::Claude, wm_ref));
        let h4 = s.spawn(|| discover_jsonl(&cfg.browser_dirs, WorkKind::GeminiWeb, wm_ref));
        (h1.join().unwrap(), h2.join().unwrap(), h3.join().unwrap(), h4.join().unwrap())
    });

    let mut files_checked = c_tot + a_tot + cl_tot + b_tot;
    let t3_dirty = cfg.t3_db_path.as_ref().is_some_and(|p| {
        files_checked += 1;
        let key = format!("{}#stat", p.display());
        t3_stat_fp(p).is_some_and(|(i, s, m)| !wm_ref.get(&key).is_some_and(|w| unchanged(w, i, s, m)))
    });

    let mut jobs = Vec::with_capacity(c_jobs.len() + a_jobs.len() + cl_jobs.len() + b_jobs.len());
    jobs.extend(c_jobs);
    jobs.extend(a_jobs);
    jobs.extend(cl_jobs);
    jobs.extend(b_jobs);

    if !t3_dirty && jobs.is_empty() {
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        return Ok(SyncStats { elapsed_ms, files_checked, ..Default::default() });
    }

    let known = load_known(conn).map_err(|e| e.to_string())?;
    let mut units = Vec::new();
    let mut files_ingested = 0usize;

    if t3_dirty {
        if let Some(ref p) = cfg.t3_db_path {
            let unit = ingest_t3(p, wm_ref).map_err(|e| format!("T3 ingest failed: {e}"))?;
            if let Some(u) = unit {
                files_ingested += 1;
                units.push(u);
            }
        }
    }

    if !jobs.is_empty() {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(8)
            .min(jobs.len());
        let mut buckets: Vec<Vec<&FileJob>> = (0..threads).map(|_| Vec::new()).collect();
        for (i, j) in jobs.iter().enumerate() {
            buckets[i % threads].push(j);
        }
        let ks = &known;
        let partial: Result<Vec<Vec<SourceUnit>>, String> = std::thread::scope(|s| {
            let handles: Vec<_> = buckets
                .into_iter()
                .filter(|b| !b.is_empty())
                .map(|b| {
                    s.spawn(move || -> Result<Vec<SourceUnit>, String> {
                        let mut out = Vec::with_capacity(b.len());
                        for j in b {
                            let res = match j.kind {
                                WorkKind::AgArtifact => ingest_ag_artifact(j, ks),
                                _ => ingest_jsonl(j, wm_ref.get(j.path.to_string_lossy().as_ref()), ks),
                            };
                            if let Some(u) = res.map_err(|e| e.to_string())? {
                                out.push(u);
                            }
                        }
                        Ok(out)
                    })
                })
                .collect();
            let mut all = Vec::with_capacity(handles.len());
            for h in handles {
                all.push(h.join().map_err(|_| "ingest worker panicked".to_string())??);
            }
            Ok(all)
        });
        for batch in partial? {
            files_ingested += batch.len();
            units.extend(batch);
        }
    }

    // Backfill repo across sibling units of the same session (e.g. Antigravity transcript -> artifact)
    let repos: HashMap<String, String> = units
        .iter()
        .flat_map(|u| u.sessions.iter())
        .filter_map(|s| s.repo.as_ref().map(|r| (s.session_id.clone(), r.clone())))
        .collect();
    for u in &mut units {
        for ev in &mut u.events {
            if ev.repo.is_none() {
                ev.repo = repos.get(&ev.session_id).cloned();
            }
        }
    }

    let bytes_scanned = units.iter().map(|u| u.bytes_read).sum();
    let events_parsed = units.iter().map(|u| u.events.len()).sum();
    let sessions_upserted = units.iter().map(|u| u.sessions.len()).sum();
    let events_inserted = commit_units(conn, &units).map_err(|e| e.to_string())?;

    Ok(SyncStats {
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        bytes_scanned,
        files_checked,
        files_ingested,
        events_parsed,
        events_inserted,
        sessions_upserted,
    })
}

/// `(inode, size, mtime in nanoseconds)`.
pub fn file_stat(path: &Path) -> std::io::Result<(i64, i64, i64)> {
    let m = std::fs::metadata(path)?;
    let mt = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    #[cfg(unix)]
    let ino = m.ino() as i64;
    #[cfg(not(unix))]
    let ino = 0i64;
    Ok((ino, m.len() as i64, mt))
}

#[inline]
fn unchanged(w: &Watermark, ino: i64, sz: i64, mt: i64) -> bool {
    (ino == 0 || w.inode == ino) && w.byte_offset == sz && w.mtime == mt
}

/// Fingerprint of the first `off` bytes: hashes the head and the 4 KiB window ending at `off`,
/// so an in-place rewrite (same size or grown) is told apart from an append.
fn fingerprint(f: &mut File, off: u64) -> std::io::Result<i64> {
    let mut h = blake3::Hasher::new();
    let mut buf = [0u8; 4096];
    let head = off.min(4096) as usize;
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut buf[..head])?;
    h.update(&buf[..head]);
    let ws = off.saturating_sub(4096);
    let wl = (off - ws) as usize;
    f.seek(SeekFrom::Start(ws))?;
    f.read_exact(&mut buf[..wl])?;
    h.update(&buf[..wl]);
    h.update(&off.to_le_bytes());
    let bytes: [u8; 8] = h.finalize().as_bytes()[..8].try_into().expect("8 bytes");
    Ok(i64::from_le_bytes(bytes) | 1)
}

fn discover_jsonl(roots: &[PathBuf], kind: WorkKind, wms: &HashMap<String, Watermark>) -> (usize, Vec<FileJob>) {
    let (mut total, mut jobs, mut stack) = (0, Vec::new(), roots.to_vec());
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(e.path());
                continue;
            }
            if !ft.is_file() || !e.file_name().to_string_lossy().ends_with(".jsonl") {
                continue;
            }
            total += 1;
            let path = e.path();
            let Ok(st) = file_stat(&path) else { continue };
            if !wms.get(path.to_string_lossy().as_ref()).is_some_and(|w| unchanged(w, st.0, st.1, st.2)) {
                jobs.push(FileJob { kind, path, conv_id: String::new(), stat: st, fp_size: st.1, fp_mtime: st.2 });
            }
        }
    }
    (total, jobs)
}

/// Antigravity conversations can be mirrored in several brain dirs (e.g. `antigravity` and
/// `antigravity-ide`). Each conversation is read from exactly one copy: the largest transcript
/// and the newest version of each artifact.
fn discover_ag(brains: &[PathBuf], wms: &HashMap<String, Watermark>) -> (usize, Vec<FileJob>) {
    let mut transcripts: HashMap<String, (PathBuf, (i64, i64, i64))> = HashMap::new();
    let mut artifacts: HashMap<(String, String), FileJob> = HashMap::new();
    for brain in brains {
        let Ok(rd) = std::fs::read_dir(brain) else { continue };
        for conv in rd.flatten() {
            if !conv.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let cid = conv.file_name().to_string_lossy().into_owned();
            if cid.starts_with('.') {
                continue;
            }
            let cp = conv.path();
            let (mut has_sys, mut top_tr) = (false, None);
            if let Ok(frd) = std::fs::read_dir(&cp) {
                for f in frd.flatten() {
                    let ns = f.file_name().to_string_lossy().into_owned();
                    let is_file = f.file_type().is_ok_and(|t| t.is_file());
                    if ns == ".system_generated" {
                        has_sys = true;
                    } else if ns == "transcript.jsonl" && is_file {
                        top_tr = Some(f.path());
                    } else if ns.ends_with(".md") && !ns.contains(".resolved") && is_file {
                        let p = f.path();
                        let Ok(st) = file_stat(&p) else { continue };
                        let meta = PathBuf::from(format!("{}.metadata.json", p.display()));
                        let (_, msz, mmt) = file_stat(&meta).unwrap_or((0, 0, 0));
                        let (fsz, fmt) = (st.1.saturating_add(msz), st.2.max(mmt));
                        let key = (cid.clone(), ns);
                        if artifacts.get(&key).is_some_and(|j| j.fp_mtime >= fmt) {
                            continue;
                        }
                        let job = FileJob { kind: WorkKind::AgArtifact, path: p, conv_id: cid.clone(), stat: st, fp_size: fsz, fp_mtime: fmt };
                        artifacts.insert(key, job);
                    }
                }
            }
            let logs = cp.join(".system_generated/logs");
            let tr = if has_sys && logs.join("transcript.jsonl").is_file() {
                Some(logs.join("transcript.jsonl"))
            } else if has_sys && logs.join("transcript_full.jsonl").is_file() {
                Some(logs.join("transcript_full.jsonl"))
            } else {
                top_tr
            };
            let Some(tp) = tr else { continue };
            let Ok(st) = file_stat(&tp) else { continue };
            if transcripts.get(&cid).is_some_and(|(_, best)| best.1 >= st.1) {
                continue;
            }
            transcripts.insert(cid, (tp, st));
        }
    }

    let total = transcripts.len() + artifacts.len();
    let mut jobs: Vec<FileJob> = Vec::new();
    for (cid, (tp, st)) in transcripts {
        if !wms.get(tp.to_string_lossy().as_ref()).is_some_and(|w| unchanged(w, st.0, st.1, st.2)) {
            jobs.push(FileJob { kind: WorkKind::AgTranscript, path: tp, conv_id: cid, stat: st, fp_size: st.1, fp_mtime: st.2 });
        }
    }
    for job in artifacts.into_values() {
        let w = wms.get(job.path.to_string_lossy().as_ref());
        if !w.is_some_and(|w| unchanged(w, job.stat.0, job.fp_size, job.fp_mtime)) {
            jobs.push(job);
        }
    }
    jobs.sort_by(|a, b| a.path.cmp(&b.path));
    (total, jobs)
}

struct JsonlState {
    harness: &'static str,
    session_id: String,
    repo: Option<String>,
    project_path: Option<String>,
    started_at: Option<i64>,
    updated_at: i64,
    /// Byte offset of the line being parsed: the stable identity of anything it emits.
    line_off: i64,
    resolver: RepoResolver,
    /// Recent Codex messages as `(key, from_event_msg, ts)`, to collapse mirrored copies.
    recent: VecDeque<([u8; 32], bool, i64)>,
    events: Vec<EventRecord>,
}

impl JsonlState {
    fn touch_ts(&mut self, val: Option<&Value>, fallback: i64) -> i64 {
        let ts = val.and_then(|v| v.as_str()).and_then(parse_iso8601_secs).unwrap_or(fallback);
        self.started_at.get_or_insert(ts);
        self.updated_at = self.updated_at.max(ts);
        ts
    }

    fn set_cwd(&mut self, cwd: Option<&str>) {
        let Some(c) = cwd.filter(|s| !s.is_empty()) else { return };
        if let Some((r, root)) = self.resolver.resolve_path(c) {
            self.repo = Some(r);
            self.project_path = Some(root);
        } else if self.project_path.is_none() {
            self.project_path = Some(c.to_string());
        }
    }

    fn emit(&mut self, role: &str, kind: &str, ts: i64, content: String) {
        let cross_key = cross_harness_key(role, &content);
        let content_hash = event_content_hash(self.harness, &self.session_id, self.line_off, ts, &cross_key);
        self.events.push(EventRecord {
            session_id: self.session_id.clone(),
            harness: self.harness.into(),
            repo: self.repo.clone(),
            ts,
            role: role.into(),
            kind: kind.into(),
            content,
            content_hash,
            cross_key,
        });
    }

    /// Codex logs the same turn as both a `response_item` message and an `event_msg`. Keep the
    /// first copy; a later copy of the other representation within 10s consumes the match.
    fn emit_mirrored(&mut self, role: &str, ts: i64, content: String, from_event_msg: bool) {
        let key = cross_harness_key(role, &content);
        let twin = self
            .recent
            .iter()
            .position(|(k, ev, t)| *k == key && *ev != from_event_msg && (t - ts).abs() <= 10);
        if let Some(i) = twin {
            self.recent.remove(i);
            return;
        }
        if self.recent.len() >= 16 {
            self.recent.pop_front();
        }
        self.recent.push_back((key, from_event_msg, ts));
        self.emit(role, "message", ts, content);
    }
}

fn ingest_jsonl(job: &FileJob, wm: Option<&Watermark>, known: &Known) -> std::io::Result<Option<SourceUnit>> {
    let (ino, sz, mt) = job.stat;
    let src = job.path.to_string_lossy().into_owned();
    let mut f = File::open(&job.path)?;

    // Resume only if the bytes already consumed are still the same bytes; otherwise the file
    // was rewritten or replaced and is re-read from the start.
    let resume_from = wm.and_then(|w| {
        let same_file = ino == 0 || w.inode == ino;
        let fits = w.byte_offset >= 0 && w.byte_offset <= sz;
        let intact = same_file
            && fits
            && (w.fp == 0 || fingerprint(&mut f, w.byte_offset as u64).ok() == Some(w.fp));
        intact.then_some(w.byte_offset as u64)
    });
    let rewritten = wm.is_some() && resume_from.is_none();
    let start_off = resume_from.unwrap_or(0);

    if resume_from.is_some_and(|o| o as i64 == sz) {
        // Touched but not changed: refresh the watermark, emit nothing.
        let fp = fingerprint(&mut f, sz as u64)?;
        let w = Watermark { source_path: src, inode: ino, byte_offset: sz, mtime: mt, last_rowid: 0, fp };
        return Ok(Some(SourceUnit { watermarks: vec![w], ..Default::default() }));
    }

    let harness = match job.kind {
        WorkKind::Codex => "codex",
        WorkKind::Claude => "claude",
        WorkKind::AgTranscript => "antigravity",
        WorkKind::GeminiWeb => "gemini_web",
        WorkKind::AgArtifact => unreachable!("artifacts use ingest_ag_artifact"),
    };
    let (sid, repo, proj) = known.resolve(&src, || match job.kind {
        WorkKind::AgTranscript => job.conv_id.clone(),
        WorkKind::Codex => infer_codex_session_id(&job.path),
        _ => job.path.file_stem().and_then(|s| s.to_str()).unwrap_or("unknown").into(),
    });

    f.seek(SeekFrom::Start(start_off))?;
    let mut reader = BufReader::with_capacity(256 * 1024, f);
    let mut st = JsonlState {
        harness,
        session_id: sid,
        repo,
        project_path: proj,
        started_at: None,
        updated_at: mt / 1_000_000_000,
        line_off: 0,
        resolver: RepoResolver::new(),
        recent: VecDeque::new(),
        events: Vec::new(),
    };
    let fallback_ts = mt / 1_000_000_000;
    let (mut buf, mut off, mut read) = (Vec::with_capacity(16 * 1024), start_off, 0u64);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 || *buf.last().unwrap_or(&0) != b'\n' {
            break; // EOF, or a line a live writer has not finished yet
        }
        st.line_off = off as i64;
        off += n as u64;
        read += n as u64;
        let line = trim_crlf(&buf);
        if line.is_empty() {
            continue;
        }
        match job.kind {
            WorkKind::Codex => parse_codex_line(line, fallback_ts, &mut st),
            WorkKind::AgTranscript => parse_ag_line(line, fallback_ts, &mut st),
            WorkKind::GeminiWeb => parse_browser_line(line, fallback_ts, &mut st),
            _ => parse_claude_line(line, fallback_ts, &mut st),
        }
    }
    let mut f = reader.into_inner();
    let fp = fingerprint(&mut f, off)?;

    if let Some(ref r) = st.repo {
        for ev in &mut st.events {
            if ev.repo.is_none() {
                ev.repo = Some(r.clone());
            }
        }
    }
    let purges = if rewritten {
        vec![Purge::StaleMessages { harness: harness.into(), session_id: st.session_id.clone() }]
    } else {
        Vec::new()
    };
    let sessions = if !st.events.is_empty() || start_off == 0 {
        vec![SessionRecord {
            session_id: st.session_id,
            harness: harness.into(),
            repo: st.repo,
            project_path: st.project_path,
            started_at: st.started_at.unwrap_or_else(now_secs),
            updated_at: st.updated_at,
            source_path: src.clone(),
        }]
    } else {
        Vec::new()
    };
    let w = Watermark { source_path: src, inode: ino, byte_offset: off as i64, mtime: mt, last_rowid: 0, fp };
    Ok(Some(SourceUnit { bytes_read: read, sessions, events: st.events, watermarks: vec![w], purges }))
}

fn parse_codex_line(line: &[u8], fallback_ts: i64, st: &mut JsonlState) {
    let has = |needle: &[u8]| memmem::find(line, needle).is_some();
    let is_meta = has(b"\"session_meta\"");
    let is_turn = !is_meta && has(b"\"turn_context\"");
    let is_resp = !is_meta && !is_turn && has(b"\"response_item\"");
    let is_ev = !is_meta && !is_turn && !is_resp && has(b"\"event_msg\"");
    if !is_meta && !is_turn && !is_resp && !is_ev {
        return;
    }
    if is_resp && !has(b"\"message\"") {
        let tool_out = has(b"\"function_call_output\"") || has(b"\"custom_tool_call_output\"");
        if !tool_out || (line.len() > 32 * 1024 && !raw_error_hint(line)) {
            return;
        }
    } else if is_ev && !has(b"\"user_message\"") && !has(b"\"agent_message\"") {
        return;
    }

    let parsed: Value = if line.len() > 8 * 1024 && has(b"data:image/") {
        let Ok(v) = serde_json::from_slice(&strip_json_base64(line)) else { return };
        v
    } else {
        let Ok(v) = serde_json::from_slice(line) else { return };
        v
    };
    let ts = st.touch_ts(parsed.get("timestamp"), fallback_ts);
    let Some(p) = parsed.get("payload") else { return };

    match parsed.get("type").and_then(|v| v.as_str()).unwrap_or("") {
        "session_meta" => {
            let id = p.get("id").or_else(|| p.get("session_id")).and_then(|v| v.as_str());
            if let Some(id) = id.filter(|s| !s.is_empty()) {
                st.session_id = id.into();
            }
            st.set_cwd(p.get("cwd").and_then(|v| v.as_str()));
        }
        "turn_context" => {
            if st.repo.is_none() {
                st.set_cwd(p.get("cwd").and_then(|v| v.as_str()));
            }
        }
        "response_item" => match p.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "message" => {
                let role = p.get("role").and_then(|v| v.as_str()).unwrap_or("");
                if !matches!(role, "user" | "assistant") {
                    return;
                }
                let raw = extract_text_parts(p.get("content"));
                if raw.is_empty() || (role == "user" && is_codex_boilerplate(&raw)) {
                    return;
                }
                if let Some(c) = sanitize_message(&raw, MAX_MESSAGE_BYTES) {
                    st.emit_mirrored(role, ts, c, false);
                }
            }
            "function_call_output" | "custom_tool_call_output" => {
                let raw = extract_text_parts(p.get("output"));
                if let Some(c) = sanitize_tool_output(&raw).filter(|s| s.len() <= 2200) {
                    st.emit("tool", "tool_output", ts, c);
                }
            }
            _ => {}
        },
        "event_msg" => {
            let role = match p.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "user_message" => "user",
                "agent_message" => "assistant",
                _ => return,
            };
            let Some(raw) = p.get("message").or_else(|| p.get("text")).and_then(|v| v.as_str()) else {
                return;
            };
            if role == "user" && is_codex_boilerplate(raw) {
                return;
            }
            if let Some(c) = sanitize_message(raw, MAX_MESSAGE_BYTES) {
                st.emit_mirrored(role, ts, c, true);
            }
        }
        _ => {}
    }
}

fn parse_ag_line(line: &[u8], fallback_ts: i64, st: &mut JsonlState) {
    let Ok(v) = serde_json::from_slice::<Value>(line) else { return };
    let ts = st.touch_ts(v.get("created_at"), fallback_ts);
    let raw = v.get("content").and_then(|x| x.as_str()).unwrap_or("");
    if st.repo.is_none() {
        let hit = (!raw.is_empty())
            .then(|| st.resolver.infer_from_text(raw))
            .flatten()
            .or_else(|| v.get("tool_calls").and_then(|t| st.resolver.infer_from_text(&t.to_string())));
        if let Some((r, root)) = hit {
            st.repo = Some(r);
            st.project_path = Some(root);
        }
    }
    match v.get("type").and_then(|x| x.as_str()).unwrap_or("") {
        "USER_INPUT" => {
            if let Some(c) = sanitize_message(unwrap_user_prompt(raw), MAX_MESSAGE_BYTES) {
                st.emit("user", "message", ts, c);
            }
        }
        "PLANNER_RESPONSE" => {
            if let Some(c) = sanitize_message(raw, MAX_MESSAGE_BYTES) {
                st.emit("assistant", "message", ts, c);
            }
        }
        "ERROR_MESSAGE" => {
            if let Some(c) = sanitize_tool_output(raw) {
                st.emit("system", "error", ts, c);
            }
        }
        "GENERIC" => {
            if raw.len() > 16 * 1024 && !raw_error_hint(raw.as_bytes()) {
                return;
            }
            let Some(c) = sanitize_tool_output(raw) else { return };
            let noise = c.lines().all(|l| {
                let t = l.trim();
                t.is_empty()
                    || t.starts_with("Created At:")
                    || t.starts_with("Completed At:")
                    || t.starts_with("Command exited with code 0")
            });
            if !noise {
                st.emit("tool", "tool_output", ts, c);
            }
        }
        _ => {}
    }
}

fn parse_claude_line(line: &[u8], fallback_ts: i64, st: &mut JsonlState) {
    if memmem::find(line, b"\"user\"").is_none() && memmem::find(line, b"\"assistant\"").is_none() {
        return;
    }
    let Ok(v) = serde_json::from_slice::<Value>(line) else { return };
    let top = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
    if !matches!(top, "user" | "assistant") {
        return;
    }
    if let Some(sid) = v.get("sessionId").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
        st.session_id = sid.into();
    }
    if st.repo.is_none() {
        st.set_cwd(v.get("cwd").and_then(|x| x.as_str()));
    }
    let ts = st.touch_ts(v.get("timestamp"), fallback_ts);
    let Some(content) = v.get("message").and_then(|m| m.get("content")) else { return };

    let (role, kind, raw) = match content {
        Value::String(s) => (top, "message", s.clone()),
        Value::Array(arr) => {
            let (mut txt, mut tool) = (String::new(), String::new());
            for item in arr {
                match item.get("type").and_then(|x| x.as_str()).unwrap_or("") {
                    "text" => {
                        if let Some(t) = item.get("text").and_then(|x| x.as_str()) {
                            push_nl(&mut txt, t);
                        }
                    }
                    "tool_result" => {
                        let part = extract_text_parts(item.get("content"));
                        let is_err = item.get("is_error").and_then(|x| x.as_bool()).unwrap_or(false);
                        if is_err || part.len() <= 2048 {
                            push_nl(&mut tool, &part);
                        }
                    }
                    _ => {}
                }
            }
            if !txt.trim().is_empty() {
                (top, "message", txt)
            } else {
                ("tool", "tool_output", tool)
            }
        }
        _ => return,
    };
    let clean = if kind == "tool_output" {
        sanitize_tool_output(&raw)
    } else {
        sanitize_message(&raw, MAX_MESSAGE_BYTES)
    };
    if let Some(c) = clean {
        st.emit(role, kind, ts, c);
    }
}

fn parse_browser_line(line: &[u8], fallback_ts: i64, st: &mut JsonlState) {
    let Ok(v) = serde_json::from_slice::<Value>(line) else { return };
    if let Some(sid) = v.get("session_id").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
        st.session_id = sid.into();
    }
    let role = match v.get("role").and_then(|x| x.as_str()).unwrap_or("") {
        "user" => "user",
        "assistant" | "model" => "assistant",
        _ => return,
    };
    let Some(raw) = v.get("content").and_then(|x| x.as_str()) else { return };
    if raw.trim().is_empty() {
        return;
    }
    let ts = st.touch_ts(v.get("ts").or_else(|| v.get("timestamp")), fallback_ts);
    if st.repo.is_none() {
        if let Some(r) = v.get("repo").and_then(|x| x.as_str()).filter(|s| !s.is_empty()) {
            st.repo = Some(r.into());
        } else if let Some((r, root)) = st.resolver.infer_from_text(raw) {
            st.repo = Some(r);
            st.project_path = Some(root);
        }
    }
    let text = if st.line_off == 0 {
        let title = v.get("title").and_then(|x| x.as_str()).map(str::trim).unwrap_or("");
        if !title.is_empty()
            && !title.eq_ignore_ascii_case("gemini")
            && !title.eq_ignore_ascii_case("google gemini")
            && !title.eq_ignore_ascii_case("new chat")
        {
            format!("[{title}]\n{raw}")
        } else {
            raw.to_string()
        }
    } else {
        raw.to_string()
    };
    if let Some(clean) = sanitize_message(&text, MAX_MESSAGE_BYTES) {
        st.emit(role, "message", ts, clean);
    }
}

fn ingest_ag_artifact(job: &FileJob, known: &Known) -> std::io::Result<Option<SourceUnit>> {
    let raw = std::fs::read_to_string(&job.path)?;
    let mut bytes_read = raw.len() as u64;
    let src = job.path.to_string_lossy().into_owned();
    let mut ts = job.stat.2 / 1_000_000_000;
    let name = job.path.file_name().and_then(|n| n.to_str()).unwrap_or("artifact.md").to_string();
    let mut header = name.clone();

    if let Ok(ms) = std::fs::read_to_string(format!("{}.metadata.json", job.path.display())) {
        bytes_read += ms.len() as u64;
        if let Ok(v) = serde_json::from_str::<Value>(&ms) {
            if let Some(u) = v.get("updatedAt").and_then(|x| x.as_str()).and_then(parse_iso8601_secs) {
                ts = u;
            }
            if let Some(sum) = v.get("summary").and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()) {
                header = format!("[{name}] {sum}");
            }
        }
    }
    let wm = Watermark {
        source_path: src.clone(),
        inode: job.stat.0,
        byte_offset: job.fp_size,
        mtime: job.fp_mtime,
        last_rowid: 0,
        fp: 0,
    };
    let purge = Purge::StaleArtifact { session_id: job.conv_id.clone(), name: name.clone() };
    let Some(clean) = sanitize_message(&format!("{header}\n\n{raw}"), MAX_ARTIFACT_BYTES) else {
        return Ok(Some(SourceUnit { bytes_read, watermarks: vec![wm], purges: vec![purge], ..Default::default() }));
    };
    let (_, mut repo, mut proj) = known.resolve("", || job.conv_id.clone());
    if repo.is_none() {
        if let Some((r, root)) = RepoResolver::new().infer_from_text(&clean) {
            repo = Some(r);
            proj = Some(root);
        }
    }
    let cross_key = cross_harness_key("plan", &clean);
    let name_pos = i64::from_le_bytes(blake3::hash(name.as_bytes()).as_bytes()[..8].try_into().expect("8 bytes"));
    let content_hash = event_content_hash("antigravity", &job.conv_id, name_pos, ts, &cross_key);
    Ok(Some(SourceUnit {
        bytes_read,
        sessions: vec![SessionRecord {
            session_id: job.conv_id.clone(),
            harness: "antigravity".into(),
            repo: repo.clone(),
            project_path: proj,
            started_at: ts,
            updated_at: ts,
            source_path: src,
        }],
        events: vec![EventRecord {
            session_id: job.conv_id.clone(),
            harness: "antigravity".into(),
            repo,
            ts,
            role: "plan".into(),
            kind: "artifact".into(),
            content: clean,
            content_hash,
            cross_key,
        }],
        watermarks: vec![wm],
        purges: vec![purge],
    }))
}

fn t3_stat_fp(db_path: &Path) -> Option<(i64, i64, i64)> {
    let (ino, sz, mt) = file_stat(db_path).ok()?;
    let wal = PathBuf::from(format!("{}-wal", db_path.display()));
    let (_, wsz, wmt) = file_stat(&wal).unwrap_or((0, 0, 0));
    Some((ino, sz.saturating_add(wsz), mt.max(wmt)))
}

const T3_ITEM_TYPES: &str = "('file_change','error','todo_list','command_execution')";

fn ingest_t3(db_path: &Path, wms: &HashMap<String, Watermark>) -> rusqlite::Result<Option<SourceUnit>> {
    let Some((ino, csz, cmt)) = t3_stat_fp(db_path) else { return Ok(None) };
    let stat_key = format!("{}#stat", db_path.display());
    if wms.get(&stat_key).is_some_and(|w| unchanged(w, ino, csz, cmt)) {
        return Ok(None);
    }

    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=3000;")?;
    let has_v2 = table_exists(&conn, "orchestration_v2_projection_messages")?;
    let has_leg = table_exists(&conn, "projection_thread_messages")?;
    if !has_v2 && !has_leg {
        return Ok(None);
    }

    let mut resolver = RepoResolver::new();
    let mut projects = HashMap::new();
    if table_exists(&conn, "projection_projects")? {
        let mut s = conn.prepare("SELECT project_id, title, workspace_root FROM projection_projects")?;
        let rows = s.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        for (pid, title, ws) in rows.flatten() {
            let v = resolver.resolve_path(&ws).map(|(r, p)| (Some(r), Some(p))).unwrap_or_else(|| {
                let named = !title.eq_ignore_ascii_case("no project") && !title.trim().is_empty();
                (named.then_some(title), (!ws.trim().is_empty()).then_some(ws))
            });
            projects.insert(pid, v);
        }
    }

    let src = db_path.to_string_lossy().into_owned();
    let mut sessions = Vec::new();
    let mut thread_repos = HashMap::new();
    let mut deleted: HashSet<String> = HashSet::new();
    if has_v2 && table_exists(&conn, "orchestration_v2_projection_threads")? {
        let mut s = conn.prepare(
            "SELECT thread_id, project_id, created_at, updated_at, deleted_at IS NOT NULL
             FROM orchestration_v2_projection_threads",
        )?;
        let rows = s.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, bool>(4)?,
            ))
        })?;
        for (tid, pid, ca, ua, is_deleted) in rows.flatten() {
            if is_deleted {
                deleted.insert(tid);
                continue;
            }
            let (repo, proj) = projects.get(&pid).cloned().unwrap_or((None, None));
            let sa = parse_iso8601_secs(&ca).unwrap_or_else(now_secs);
            thread_repos.insert(tid.clone(), repo.clone());
            sessions.push(SessionRecord {
                session_id: tid,
                harness: "t3".into(),
                repo,
                project_path: proj,
                started_at: sa,
                updated_at: parse_iso8601_secs(&ua).unwrap_or(sa),
                source_path: src.clone(),
            });
        }
    }

    let (mut events, mut out_wms, mut bytes_read) = (Vec::new(), Vec::new(), 0u64);
    // Identity is the source rowid (tagged per table), never a slice-dependent counter.
    let mut push = |tid: String, pos: i64, role: &str, kind: &str, ts: i64, content: String| {
        if deleted.contains(&tid) {
            return;
        }
        let ck = cross_harness_key(role, &content);
        let hash = event_content_hash("t3", &tid, pos, ts, &ck);
        events.push(EventRecord {
            repo: thread_repos.get(&tid).cloned().flatten(),
            session_id: tid,
            harness: "t3".into(),
            ts,
            role: role.into(),
            kind: kind.into(),
            content,
            content_hash: hash,
            cross_key: ck,
        });
    };
    let role_of = |r: &str| if r == "user" { "user" } else { "assistant" };

    if has_v2 {
        let mk = format!("{}#v2_messages", db_path.display());
        let last = eff_rowid(&conn, "orchestration_v2_projection_messages", wms.get(&mk), ino)?;
        let mut max_r = last;
        let mut s = conn.prepare(
            "SELECT rowid, thread_id, role, created_at, payload_json, search_text
             FROM orchestration_v2_projection_messages
             WHERE rowid > ?1 AND streaming = 0 ORDER BY rowid ASC",
        )?;
        let rows = s.query_map([last], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        for (rid, tid, role, ca, pj, stxt) in rows.flatten() {
            max_r = max_r.max(rid);
            bytes_read += pj.len() as u64;
            let raw = serde_json::from_str::<Value>(&pj)
                .ok()
                .and_then(|v| v.get("text").and_then(|t| t.as_str()).map(str::to_string))
                .filter(|s| !s.trim().is_empty())
                .or(stxt)
                .unwrap_or_default();
            if let Some(c) = sanitize_message(&raw, MAX_MESSAGE_BYTES) {
                let ts = parse_iso8601_secs(&ca).unwrap_or_else(now_secs);
                push(tid, rid, role_of(&role), "message", ts, c);
            }
        }
        out_wms.push(t3_wm(&conn, "orchestration_v2_projection_messages", "streaming != 0", mk, ino, cmt, max_r));

        if table_exists(&conn, "orchestration_v2_projection_turn_items")? {
            let tk = format!("{}#v2_turn_items", db_path.display());
            let last_t = eff_rowid(&conn, "orchestration_v2_projection_turn_items", wms.get(&tk), ino)?;
            let mut max_t = last_t;
            let mut s = conn.prepare(&format!(
                "SELECT rowid, thread_id, type, updated_at, payload_json
                 FROM orchestration_v2_projection_turn_items
                 WHERE rowid > ?1 AND status = 'completed' AND type IN {T3_ITEM_TYPES}
                 ORDER BY rowid ASC"
            ))?;
            let rows = s.query_map([last_t], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            for (rid, tid, typ, ua, pj) in rows.flatten() {
                max_t = max_t.max(rid);
                bytes_read += pj.len() as u64;
                if let Some((role, kind, c)) = extract_t3_turn_item(&typ, &pj) {
                    let ts = parse_iso8601_secs(&ua).unwrap_or_else(now_secs);
                    push(tid, (1i64 << 48) | rid, role, kind, ts, c);
                }
            }
            let pending = format!("status != 'completed' AND type IN {T3_ITEM_TYPES}");
            out_wms.push(t3_wm(&conn, "orchestration_v2_projection_turn_items", &pending, tk, ino, cmt, max_t));
        }
    } else if has_leg {
        let mk = format!("{}#legacy_messages", db_path.display());
        let last = eff_rowid(&conn, "projection_thread_messages", wms.get(&mk), ino)?;
        let mut max_r = last;
        let mut s = conn.prepare(
            "SELECT rowid, thread_id, role, text, created_at FROM projection_thread_messages
             WHERE rowid > ?1 AND is_streaming = 0 ORDER BY rowid ASC",
        )?;
        let rows = s.query_map([last], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        for (rid, tid, role, txt, ca) in rows.flatten() {
            max_r = max_r.max(rid);
            bytes_read += txt.len() as u64;
            if let Some(c) = sanitize_message(&txt, MAX_MESSAGE_BYTES) {
                let ts = parse_iso8601_secs(&ca).unwrap_or_else(now_secs);
                push(tid, (2i64 << 48) | rid, role_of(&role), "message", ts, c);
            }
        }
        out_wms.push(t3_wm(&conn, "projection_thread_messages", "is_streaming != 0", mk, ino, cmt, max_r));
    }

    out_wms.push(Watermark { source_path: stat_key, inode: ino, byte_offset: csz, mtime: cmt, last_rowid: 0, fp: 0 });
    let purges = deleted
        .into_iter()
        .map(|session_id| Purge::Session { harness: "t3".into(), session_id })
        .collect();
    Ok(Some(SourceUnit { bytes_read, sessions, events, watermarks: out_wms, purges }))
}

/// Never advance past the earliest row that is still streaming or pending.
fn t3_wm(conn: &Connection, table: &str, pending_where: &str, key: String, ino: i64, mt: i64, max_r: i64) -> Watermark {
    let min_p: Option<i64> = conn
        .query_row(&format!("SELECT MIN(rowid) FROM {table} WHERE {pending_where}"), [], |r| r.get(0))
        .unwrap_or(None);
    let safe = min_p.map(|m| max_r.min(m.saturating_sub(1))).unwrap_or(max_r);
    Watermark { source_path: key, inode: ino, byte_offset: 0, mtime: mt, last_rowid: safe, fp: 0 }
}

/// A replaced or shrunk T3 database restarts from rowid 0.
fn eff_rowid(conn: &Connection, table: &str, wm: Option<&Watermark>, ino: i64) -> rusqlite::Result<i64> {
    let Some(w) = wm else { return Ok(0) };
    if ino != 0 && w.inode != ino {
        return Ok(0);
    }
    let cur: i64 = conn
        .query_row(&format!("SELECT COALESCE(MAX(rowid),0) FROM {table}"), [], |r| r.get(0))
        .unwrap_or(0);
    Ok(if cur < w.last_rowid { 0 } else { w.last_rowid })
}

fn extract_t3_turn_item(typ: &str, pj: &str) -> Option<(&'static str, &'static str, String)> {
    let v: Value = serde_json::from_str(pj).ok()?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    match typ {
        "file_change" => {
            let (f, d) = (s("fileName"), s("diffStr"));
            let raw = if f.is_empty() { d.to_string() } else { format!("file_change: {f}\n{d}") };
            Some(("tool", "diff", sanitize_tool_output(&raw)?))
        }
        "error" => {
            let fail = v
                .get("failure")
                .map(|f| {
                    f.get("message")
                        .and_then(|m| m.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| f.to_string())
                })
                .unwrap_or_default();
            Some(("system", "error", sanitize_tool_output(&format!("{}\n{fail}", s("title")))?))
        }
        "todo_list" => {
            let mut out = s("explanation").to_string();
            for st in v.get("steps").and_then(|x| x.as_array()).into_iter().flatten() {
                let txt = st.get("step").or_else(|| st.get("title")).and_then(|x| x.as_str());
                if let Some(txt) = txt.filter(|t| !t.is_empty()) {
                    let status = st.get("status").and_then(|x| x.as_str()).unwrap_or("");
                    out.push_str(&format!("\n- [{status}] {txt}"));
                }
            }
            Some(("plan", "todo_list", sanitize_tool_output(&out)?))
        }
        "command_execution" => {
            let exit = v.get("exitCode").and_then(|x| x.as_i64()).unwrap_or(0);
            let output = s("output");
            if exit == 0 && output.len() > 2048 {
                return None;
            }
            let cmd = v
                .get("input")
                .and_then(|i| i.as_str().or_else(|| i.get("command").and_then(|c| c.as_str())))
                .unwrap_or_else(|| s("title"));
            let raw = if exit != 0 {
                format!("$ {cmd} (exit {exit})\n{output}")
            } else {
                format!("$ {cmd}\n{output}")
            };
            Some(("tool", "command", sanitize_tool_output(&raw)?))
        }
        _ => None,
    }
}

pub fn infer_codex_session_id(path: &Path) -> String {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("unknown");
    let b = stem.as_bytes();
    if b.len() >= 36 {
        let t = &b[b.len() - 36..];
        let dashes = t[8] == b'-' && t[13] == b'-' && t[18] == b'-' && t[23] == b'-';
        if dashes && t.iter().all(|&c| c.is_ascii_hexdigit() || c == b'-') {
            return String::from_utf8_lossy(t).into_owned();
        }
    }
    stem.into()
}

fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var(k)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| expand_tilde(Path::new(s.trim())))
}

fn push_dirs(dst: &mut Vec<PathBuf>, src: &[PathBuf]) {
    for p in src {
        let pb = expand_tilde(p);
        if pb.is_dir() && !dst.contains(&pb) {
            dst.push(pb);
        }
    }
    dst.sort();
}

fn canon(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    // Not created yet: canonicalize the nearest existing ancestor and re-append the rest.
    let mut tail = Vec::new();
    let mut cur = p;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(c) = std::fs::canonicalize(parent) {
            return tail.iter().rev().fold(c, |acc, n| acc.join(n));
        }
        cur = parent;
    }
    p.to_path_buf()
}

fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
        return ma.dev() == mb.dev() && ma.ino() == mb.ino();
    }
    let _ = (a, b);
    false
}

fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .map(|c| c > 0)
}

fn load_known(conn: &Connection) -> rusqlite::Result<Known> {
    let mut s = conn.prepare("SELECT session_id, source_path, repo, project_path FROM sessions")?;
    let rows = s.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
        ))
    })?;
    let mut known = Known::default();
    for (sid, src, repo, proj) in rows.flatten() {
        if let Some(src) = src {
            known.by_path.insert(src, (sid.clone(), repo.clone(), proj.clone()));
        }
        known.by_session.insert(sid, (repo, proj));
    }
    Ok(known)
}

fn extract_text_parts(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut out = String::new();
            for item in arr {
                let is_image = matches!(item.get("type").and_then(|t| t.as_str()), Some("input_image" | "image"));
                if let Some(t) = item.get("text").and_then(|t| t.as_str()).filter(|_| !is_image) {
                    push_nl(&mut out, t);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn push_nl(dst: &mut String, s: &str) {
    if !dst.is_empty() {
        dst.push('\n');
    }
    dst.push_str(s);
}

fn raw_error_hint(line: &[u8]) -> bool {
    let needles: [&[u8]; 6] = [b"error:", b"Error:", b"FAILED", b"Traceback", b"panicked", b"diff --git"];
    let probe = |s: &[u8]| needles.iter().any(|n| memmem::find(s, n).is_some());
    probe(&line[..line.len().min(4096)]) || probe(&line[line.len().saturating_sub(4096)..])
}

fn strip_json_base64(line: &[u8]) -> Vec<u8> {
    let needle = b"data:image/";
    let mut out = Vec::with_capacity(line.len().min(32 * 1024));
    let mut pos = 0;
    while let Some(rel) = memmem::find(&line[pos..], needle) {
        let start = pos + rel;
        out.extend_from_slice(&line[pos..start]);
        out.extend_from_slice(b"[image omitted]");
        let mut i = start + needle.len();
        while i < line.len() && !(line[i] == b'"' && line[i - 1] != b'\\') {
            i += 1;
        }
        pos = i;
    }
    out.extend_from_slice(&line[pos..]);
    out
}

#[inline]
fn trim_crlf(b: &[u8]) -> &[u8] {
    let mut e = b.len();
    while e > 0 && matches!(b[e - 1], b'\n' | b'\r') {
        e -= 1;
    }
    &b[..e]
}
