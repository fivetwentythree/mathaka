use mathaka::ingest::{assert_output_safe, sync_all, SourceConfig};
use mathaka::mcp::{
    auto_wire_mcp, install_background_sync, remove_agents_md, run_mcp_stdio,
    uninstall_background_sync, unwire_mcp, upsert_agents_md, write_integration_files,
};
use mathaka::store::{
    default_db_path, open_writable, search_memory, sql_memory, ReadOnlyDb, DEFAULT_TIMEOUT_MS,
};
use mathaka::util::{
    default_config_path, default_data_dir, expand_tilde, floor_char_boundary, home_dir,
    resolved_bin_path, UserConfig,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let (mut db_override, mut args, mut i) = (None, Vec::with_capacity(raw.len()), 0);
    while i < raw.len() {
        if raw[i] == "--db" {
            let Some(p) = raw.get(i + 1) else {
                eprintln!("error: --db requires a path");
                return ExitCode::FAILURE;
            };
            db_override = Some(expand_tilde(Path::new(p)));
            i += 2;
            continue;
        }
        args.push(raw[i].clone());
        i += 1;
    }

    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_help();
        return ExitCode::SUCCESS;
    }
    if matches!(args[0].as_str(), "-V" | "--version" | "version") {
        println!("mathaka {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    match dispatch(db_override.as_deref(), &args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print_help() {
    println!(
        "Mathaka (මතක) v{} — fast local session memory (SQLite FTS5 + stdio MCP)\n\n\
         QUICKSTART:\n  \
           mathaka setup                       Sync sessions, wire MCP into Codex/Antigravity/Claude, enable 60s sync\n  \
           mathaka search \"sqlite wal\"         Search across all harnesses (auto-syncs on first run)\n\n\
         USAGE:\n  \
           mathaka [--db <path>] <COMMAND> [OPTIONS]\n\n\
         COMMANDS:\n  \
           setup, init [--dry-run] [--no-mcp] [--no-daemon] [--agents-md [PATH]] [--out-dir DIR]\n  \
           uninstall   [--dry-run] [--purge-db] [--agents-md PATH]\n  \
           doctor                              Check discovered harnesses, DB health, and config\n  \
           sync                                Incremental O(new bytes) sync across all harnesses\n  \
           search <query> [--repo R] [--harness H] [--limit N] [--json]\n  \
           sql \"<SELECT ...>\"                  Strictly read-only SQL (250 ms timeout, 12 KiB cap)\n  \
           mcp                                 Run JSON-RPC 2.0 stdio MCP server\n  \
           stats                               Show DB size, harness counts, and top repos\n  \
           bench                               Run real-data ingest, no-op sync, and FTS5 benchmarks\n  \
           init-configs [out_dir]              Write MCP, AGENTS.md, and daemon templates only\n  \
           --version, -V                       Print version",
        env!("CARGO_PKG_VERSION")
    );
}

fn dispatch(db_override: Option<&Path>, args: &[String]) -> Result<(), String> {
    let db_path = absolutize(match db_override {
        Some(p) => p.to_path_buf(),
        None => default_db_path()?,
    });
    // Generated MCP/daemon configs run from another working directory and environment, so any
    // non-default database (from --db, MATHAKA_DB, or config.json) is written out explicitly.
    let config_db = (db_path != default_data_dir().join("memory.db")).then_some(db_path.as_path());
    match args[0].as_str() {
        "sync" => cmd_sync(&db_path),
        "search" | "query" => {
            ensure_db_exists(&db_path)?;
            cmd_search(&db_path, &args[1..])
        }
        "sql" => {
            ensure_db_exists(&db_path)?;
            let ro = ReadOnlyDb::open(&db_path, DEFAULT_TIMEOUT_MS).map_err(|e| e.to_string())?;
            let resp = sql_memory(&ro, &args[1..].join(" "))?;
            println!("{}", serde_json::to_string_pretty(&resp).map_err(|e| e.to_string())?);
            Ok(())
        }
        "mcp" => run_mcp_stdio(&db_path),
        "stats" => {
            ensure_db_exists(&db_path)?;
            cmd_stats(&db_path)
        }
        "bench" => cmd_bench(),
        "doctor" => cmd_doctor(&db_path),
        "setup" | "init" => cmd_setup(&db_path, config_db, &args[1..]),
        "uninstall" => cmd_uninstall(&db_path, &args[1..]),
        "init-configs" => {
            let out = absolutize(
                args.get(1)
                    .map(|s| expand_tilde(Path::new(s)))
                    .unwrap_or_else(|| default_data_dir().join("integrations")),
            );
            assert_output_safe(&out, &SourceConfig::discover_default()?)?;
            for f in write_integration_files(&out, &resolved_bin_path(), config_db)? {
                println!("wrote {f}");
            }
            Ok(())
        }
        other => Err(format!("unknown subcommand `{other}`. Run `mathaka --help`.")),
    }
}

fn ensure_db_exists(db_path: &Path) -> Result<(), String> {
    if db_path.is_file() {
        return Ok(());
    }
    eprintln!("mathaka: first run — syncing local sessions into {}...", db_path.display());
    let cfg = SourceConfig::discover_default()?;
    assert_output_safe(db_path, &cfg)?;
    let mut conn = open_writable(db_path).map_err(|e| e.to_string())?;
    let s = sync_all(&mut conn, &cfg)?;
    eprintln!("mathaka: indexed {} events in {:.1} ms.", s.events_inserted, s.elapsed_ms);
    Ok(())
}

fn absolutize(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        return p;
    }
    std::env::current_dir().map(|cwd| cwd.join(&p)).unwrap_or(p)
}

fn cmd_sync(db_path: &Path) -> Result<(), String> {
    let cfg = SourceConfig::discover_default()?;
    assert_output_safe(db_path, &cfg)?;
    let mut conn = open_writable(db_path).map_err(|e| e.to_string())?;
    let s = sync_all(&mut conn, &cfg)?;
    println!(
        "synced in {:.2} ms | checked {} files ({} changed) | read {:.2} MB | parsed {} | inserted {} new events",
        s.elapsed_ms, s.files_checked, s.files_ingested, s.bytes_scanned as f64 / 1_048_576.0, s.events_parsed, s.events_inserted
    );
    Ok(())
}

fn cmd_search(db_path: &Path, args: &[String]) -> Result<(), String> {
    let (mut parts, mut repo, mut harness, mut limit, mut json_out, mut i) = (Vec::new(), None, None, None, false, 0);
    while i < args.len() {
        match args[i].as_str() {
            "--repo" | "-r" => { i += 1; repo = args.get(i).cloned(); }
            "--harness" | "-H" => { i += 1; harness = args.get(i).cloned(); }
            "--limit" | "-l" => { i += 1; limit = args.get(i).and_then(|s| s.parse().ok()); }
            "--json" => json_out = true,
            tok => parts.push(tok.to_string()),
        }
        i += 1;
    }
    let ro = ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS).map_err(|e| e.to_string())?;
    let resp = search_memory(&ro, &parts.join(" "), repo.as_deref(), harness.as_deref(), limit)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&resp).map_err(|e| e.to_string())?);
    } else {
        println!("Found {} hits in {:.2} ms (truncated={}):", resp.count, resp.elapsed_ms, resp.truncated);
        for h in &resp.hits {
            let sid = &h.session_id[..floor_char_boundary(&h.session_id, 12)];
            println!("  [{} | {} | {} | seq={} | ts={}] {}", h.harness, h.repo.as_deref().unwrap_or("-"), sid, h.seq, h.ts, h.snippet.replace('\n', " "));
        }
    }
    Ok(())
}

fn cmd_stats(db_path: &Path) -> Result<(), String> {
    let ro = ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS).map_err(|e| e.to_string())?;
    let by_h = sql_memory(&ro, "SELECT harness, COUNT(*) AS events, COUNT(DISTINCT session_id) AS sessions FROM events GROUP BY harness ORDER BY events DESC")?;
    let by_r = sql_memory(&ro, "SELECT COALESCE(repo,'<unattributed>') AS repo, COUNT(*) AS events FROM events GROUP BY repo ORDER BY events DESC LIMIT 15")?;
    let mb = std::fs::metadata(db_path).map(|m| m.len() as f64 / 1_048_576.0).unwrap_or(0.0);
    println!("DB: {} ({mb:.2} MB)\nBy harness:\n{}\nTop repos:\n{}", db_path.display(), serde_json::to_string_pretty(&by_h.rows).unwrap_or_default(), serde_json::to_string_pretty(&by_r.rows).unwrap_or_default());
    Ok(())
}

fn cmd_doctor(db_path: &Path) -> Result<(), String> {
    let (bin, cfg_path, user_cfg, src) = (resolved_bin_path(), default_config_path(), UserConfig::load_default()?, SourceConfig::discover_default()?);
    println!("=== mathaka doctor (v{}) ===\nBinary: {bin}\nConfig: {} ({})", env!("CARGO_PKG_VERSION"), cfg_path.display(), if cfg_path.is_file() { "found" } else { "defaults" });
    if !user_cfg.disabled_harnesses.is_empty() { println!("Disabled: {:?}", user_cfg.disabled_harnesses); }
    println!("\nSources:");
    println!("  [{}] T3 Code:     {}", if src.t3_db_path.is_some() { "OK" } else { "--" }, src.t3_db_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "not found".into()));
    for (label, list) in [("Codex CLI:  ", &src.codex_roots), ("Antigravity:", &src.antigravity_brain_dirs), ("Claude Code:", &src.claude_projects_dirs)] {
        if list.is_empty() { println!("  [--] {label} not found"); } else { for p in list { println!("  [OK] {label} {}", p.display()); } }
    }
    if db_path.is_file() {
        let mb = std::fs::metadata(db_path).map(|m| m.len() as f64 / 1_048_576.0).unwrap_or(0.0);
        let ro = ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS).ok();
        let ev = ro.as_ref().and_then(|r| r.conn.query_row("SELECT COUNT(*) FROM events", [], |x| x.get::<_, i64>(0)).ok()).unwrap_or(0);
        let se = ro.as_ref().and_then(|r| r.conn.query_row("SELECT COUNT(*) FROM sessions", [], |x| x.get::<_, i64>(0)).ok()).unwrap_or(0);
        println!("\nDatabase: {} ({mb:.2} MB | {se} sessions | {ev} events)", db_path.display());
    } else {
        println!("\nDatabase: {} (not created yet — run `mathaka setup`)", db_path.display());
    }
    Ok(())
}

fn cmd_setup(db_path: &Path, config_db: Option<&Path>, args: &[String]) -> Result<(), String> {
    let mut daemon = true;
    let mut wire_mcp = true;
    let mut dry_run = false;
    let mut agents_md: Option<PathBuf> = None;
    let mut out = default_data_dir().join("integrations");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--install-daemon" => daemon = true,
            "--no-daemon" => daemon = false,
            "--no-mcp" => wire_mcp = false,
            "--dry-run" => dry_run = true,
            "--agents-md" => {
                if let Some(next) = args.get(i + 1).filter(|s| !s.starts_with("--")) {
                    agents_md = Some(expand_tilde(Path::new(next)));
                    i += 1;
                } else {
                    agents_md = Some(home_dir().join("AGENTS.md"));
                }
            }
            "--out-dir" => {
                i += 1;
                if let Some(d) = args.get(i) {
                    out = expand_tilde(Path::new(d));
                }
            }
            _ => {}
        }
        i += 1;
    }

    let out = absolutize(out);
    let cfg = SourceConfig::discover_default()?;
    assert_output_safe(&out, &cfg)?;
    assert_output_safe(db_path, &cfg)?;

    let prefix = if dry_run { "[dry-run] " } else { "" };
    println!("Setting up Mathaka (v{})...", env!("CARGO_PKG_VERSION"));

    // 1. Sync
    if dry_run {
        println!("  [ ] {prefix}sync sessions into {}", db_path.display());
    } else {
        print!("  [✓] ");
        cmd_sync(db_path)?;
    }

    // 2. Reference templates
    let bin = resolved_bin_path();
    if dry_run {
        println!("  [ ] {prefix}write reference templates in {}", out.display());
    } else {
        let written = write_integration_files(&out, &bin, config_db)?;
        println!("  [✓] wrote {} integration templates to {}", written.len(), out.display());
    }

    // 3. Auto-wire MCP into detected harnesses
    if wire_mcp {
        let actions = auto_wire_mcp(&bin, config_db, dry_run)?;
        if actions.is_empty() {
            println!("  [-] no local harness config dirs detected (see {}/mcp-configs.md)", out.display());
        } else {
            for a in actions {
                println!("  [✓] MCP {:<12} {} ({})", a.harness, a.detail, a.path);
            }
        }
    }

    // 4. Optional AGENTS.md block
    if let Some(ref ap) = agents_md {
        let a = upsert_agents_md(&absolutize(ap.clone()), config_db, dry_run)?;
        println!("  [✓] {:<16} {} ({})", a.harness, a.detail, a.path);
    }

    // 5. 60-second background sync daemon
    if daemon {
        let msg = install_background_sync(&out, dry_run)?;
        println!("  [✓] Background sync: {msg}");
    }

    if !dry_run {
        println!("\nMathaka is ready! Try:\n  mathaka search \"sqlite\" --limit 5\n  mathaka stats\n  mathaka uninstall --dry-run   (to preview clean removal)");
    }
    Ok(())
}

fn cmd_uninstall(db_path: &Path, args: &[String]) -> Result<(), String> {
    let (mut dry_run, mut purge_db, mut agents_md, mut i) = (false, false, home_dir().join("AGENTS.md"), 0);
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => dry_run = true,
            "--purge-db" => purge_db = true,
            "--agents-md" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    agents_md = expand_tilde(Path::new(p));
                }
            }
            _ => {}
        }
        i += 1;
    }

    println!("Uninstalling Mathaka integrations{}...", if dry_run { " (dry-run)" } else { "" });
    if let Some(msg) = uninstall_background_sync(dry_run)? {
        println!("  [✓] Background sync: {msg}");
    }
    for a in unwire_mcp(dry_run)? {
        println!("  [✓] MCP {:<12} {} ({})", a.harness, a.detail, a.path);
    }
    if let Some(a) = remove_agents_md(&agents_md, dry_run)? {
        println!("  [✓] {:<16} {} ({})", a.harness, a.detail, a.path);
    }
    if purge_db {
        let data_dir = default_data_dir();
        if dry_run {
            println!("  [ ] would remove {} and {}", db_path.display(), data_dir.display());
        } else {
            let _ = std::fs::remove_file(db_path);
            let _ = std::fs::remove_file(format!("{}-wal", db_path.display()));
            let _ = std::fs::remove_file(format!("{}-shm", db_path.display()));
            if data_dir.is_dir() {
                let _ = std::fs::remove_dir_all(&data_dir);
            }
            println!("  [✓] purged database and {}", data_dir.display());
        }
    } else {
        println!("  [-] kept local DB at {} (pass --purge-db to remove it)", db_path.display());
    }
    Ok(())
}

fn cmd_bench() -> Result<(), String> {
    let cfg = SourceConfig::discover_default()?;
    let tmp = std::env::temp_dir().join(format!("mathaka-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let bench_db = tmp.join("bench.db");

    let mut conn = open_writable(&bench_db).map_err(|e| e.to_string())?;
    let cold = sync_all(&mut conn, &cfg)?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    let db_bytes = std::fs::metadata(&bench_db).map(|m| m.len()).unwrap_or(0);
    let (secs, mb, db_mb) = ((cold.elapsed_ms / 1000.0).max(1e-6), cold.bytes_scanned as f64 / 1_048_576.0, db_bytes as f64 / 1_048_576.0);

    let mut noops: Vec<f64> = (0..5).map(|_| sync_all(&mut conn, &cfg).map(|s| s.elapsed_ms)).collect::<Result<_, _>>()?;
    noops.sort_by(|a, b| a.total_cmp(b));
    let sessions: i64 = conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0)).unwrap_or(0);
    let events: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap_or(0);
    let by_h = query_pairs(&conn, "SELECT harness, COUNT(*) FROM events GROUP BY harness ORDER BY COUNT(*) DESC");
    let top_r = query_pairs(&conn, "SELECT COALESCE(repo,'<unattributed>'), COUNT(*) FROM events GROUP BY repo ORDER BY COUNT(*) DESC LIMIT 6");
    drop(conn);

    let ro = ReadOnlyDb::open(&bench_db, DEFAULT_TIMEOUT_MS).map_err(|e| e.to_string())?;
    let plan = sql_memory(&ro, "EXPLAIN QUERY PLAN SELECT e.id, e.session_id, e.seq, bm25(events_fts) FROM events_fts JOIN events e ON e.id=events_fts.rowid WHERE events_fts MATCH 'rust' ORDER BY bm25(events_fts) LIMIT 20")?;
    let repo = top_r.iter().find(|(r, _)| r != "<unattributed>").map(|(r, _)| r.clone());
    let qs = [
        ("rust", None), ("sqlite", None), ("python", None), ("error", None), ("test", None),
        ("async", None), ("schema", None), ("benchmark", None), ("git", None), ("api", None),
        ("config", None), ("plan", None), ("build", None), ("memory", None), ("server", None),
        ("index", None), ("token", None), ("thread", repo.as_deref()), ("function", repo.as_deref()), ("file", repo.as_deref()),
    ];
    let _ = search_memory(&ro, "rust", None, None, Some(20));
    let (mut lats, mut hits) = (Vec::with_capacity(qs.len()), 0usize);
    for (q, r) in &qs {
        let t0 = Instant::now();
        hits += search_memory(&ro, q, *r, None, Some(20))?.count;
        lats.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    lats.sort_by(|a, b| a.total_cmp(b));
    drop(ro);
    let _ = std::fs::remove_dir_all(&tmp);

    println!("=== Mathaka Benchmark Report ===");
    println!("Cold Ingest: {} files ({} ingested) | {mb:.2} MB in {:.2} ms | {:.1} MB/s ({:.0} events/s)", cold.files_checked, cold.files_ingested, cold.elapsed_ms, mb / secs, cold.events_inserted as f64 / secs);
    println!("Corpus: {sessions} sessions, {events} events (parsed {}) | DB {db_mb:.2} MB ({:.1}x vs read) | {by_h:?}", cold.events_parsed, if db_bytes > 0 { cold.bytes_scanned as f64 / db_bytes as f64 } else { 0.0 });
    println!("No-Op Sync (5 runs): min={:.3} ms, median={:.3} ms", noops[0], noops[noops.len() / 2]);
    println!("FTS5 Search (20 queries, {hits} hits): P50={:.3} ms, P95={:.3} ms, max={:.3} ms", nearest_rank(&lats, 50.0), nearest_rank(&lats, 95.0), lats.last().copied().unwrap_or(0.0));
    println!("Query Plan: {:?}", plan.rows);
    Ok(())
}

fn nearest_rank(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() { return 0.0; }
    let rank = ((pct / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted[(rank - 1).min(sorted.len() - 1)]
}

fn query_pairs(conn: &rusqlite::Connection, sql: &str) -> Vec<(String, i64)> {
    conn.prepare(sql).ok().and_then(|mut s| s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).ok().map(|rows| rows.flatten().collect())).unwrap_or_default()
}
