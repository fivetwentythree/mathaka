mod fmt;

use fmt::{fmt_num, render_search, render_show, render_sql_table, render_stats, Theme};
use mathaka::browser::{
    browser_host_targets, install_native_host, run_native_host, uninstall_native_host,
    DEFAULT_EXTENSION_ID, NATIVE_HOST_NAME,
};
use mathaka::ingest::{assert_output_safe, sync_all, SourceConfig};
use mathaka::mcp::{
    auto_wire_mcp, install_background_sync, remove_agents_md, run_mcp_stdio,
    uninstall_background_sync, unwire_mcp, upsert_agents_md, write_integration_files,
};
use mathaka::store::{
    default_db_path, open_writable, search_memory, sql_memory, ReadOnlyDb, DEFAULT_TIMEOUT_MS,
};
use mathaka::util::{
    default_browser_dir, default_config_path, default_data_dir, expand_tilde,
    home_dir, resolved_bin_path, UserConfig,
};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let (mut db_override, mut args, mut i) = (None, Vec::with_capacity(raw.len()), 0);
    // `--` ends option parsing for the subcommand too, so a literal query can contain `--db`.
    let mut literal = false;
    while i < raw.len() {
        if !literal && raw[i] == "--db" {
            let Some(p) = raw.get(i + 1) else {
                eprintln!("error: --db requires a path");
                return ExitCode::FAILURE;
            };
            db_override = Some(expand_tilde(Path::new(p)));
            i += 2;
            continue;
        }
        if !literal && raw[i] == "--" {
            literal = true;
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
           show <event-id>                     Read one hit plus nearby turns from the same session\n  \
           sql \"<SELECT ...>\"                  Strictly read-only SQL (250 ms timeout, 12 KiB cap)\n  \
           mcp                                 Run JSON-RPC 2.0 stdio MCP server\n  \
           browser install-host [--browser brave|chrome|all] [--extension-id ID] [--dry-run]\n  \
           browser uninstall-host [--browser brave|chrome|all] [--dry-run]\n  \
           browser status                      Check Brave/Chromium Native Messaging & captured chats\n  \
           native-host                         Run Chrome/Brave Native Messaging stdio host\n  \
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
        "search" | "query" => cmd_search(&db_path, &args[1..]),
        "show" => cmd_show(&db_path, &args[1..]),
        "sql" => {
            ensure_db_exists(&db_path)?;
            cmd_sql(&db_path, &args[1..])
        }
        "mcp" => run_mcp_stdio(&db_path),
        "native-host" => run_native_host(&db_path, &default_browser_dir()),
        "browser" => cmd_browser(&args[1..]),
        arg if arg.starts_with("chrome-extension://") => {
            // Chromium/Brave launches Native Messaging hosts with the caller origin as argv[1].
            run_native_host(&db_path, &default_browser_dir())
        }
        "stats" => {
            ensure_db_exists(&db_path)?;
            cmd_stats(&db_path, &args[1..])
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
    let theme = Theme::detect();
    if s.files_ingested == 0 && s.events_inserted == 0 {
        println!(
            "{} {}  {}",
            theme.bold_green("✓"),
            theme.bold("Up to date"),
            theme.dim(&format!("{} files checked · {:.2} ms", s.files_checked, s.elapsed_ms)),
        );
    } else {
        println!(
            "{} {}  {}",
            theme.bold_green("✓"),
            theme.bold(&format!("Synced +{} events", fmt_num(s.events_inserted as i64))),
            theme.dim(&format!(
                "{} of {} files · {:.2} MB · {:.2} ms",
                s.files_ingested,
                s.files_checked,
                s.bytes_scanned as f64 / 1_048_576.0,
                s.elapsed_ms,
            )),
        );
    }
    Ok(())
}

use mathaka::store::MAX_ROWS as MAX_SEARCH_LIMIT;
const SHOW_CONTEXT_TURNS: i64 = 2;

#[derive(Default)]
struct SearchArgs {
    query: String,
    repo: Option<String>,
    harness: Option<String>,
    limit: Option<usize>,
    json: bool,
    help: bool,
}

fn parse_search_args(args: &[String]) -> Result<SearchArgs, String> {
    let mut out = SearchArgs::default();
    let mut parts = Vec::new();
    let mut literal = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if literal {
            parts.push(arg.clone());
            i += 1;
            continue;
        }
        match arg.as_str() {
            "--" => literal = true,
            "-h" | "--help" => out.help = true,
            "--json" => out.json = true,
            "--repo" | "-r" => {
                out.repo = Some(non_empty_value(args, i, arg)?);
                i += 1;
            }
            "--harness" | "-H" => {
                out.harness = Some(non_empty_value(args, i, arg)?);
                i += 1;
            }
            "--limit" | "-l" => {
                out.limit = Some(parse_limit(&option_value(args, i, arg)?)?);
                i += 1;
            }
            tok if tok.starts_with('-') && tok != "-" => {
                return Err(format!(
                    "unknown option `{tok}` for `mathaka search`. Run `mathaka search --help` for usage."
                ));
            }
            tok => parts.push(tok.to_string()),
        }
        i += 1;
    }
    out.query = parts.join(" ").trim().to_string();
    Ok(out)
}

fn option_value(args: &[String], i: usize, opt: &str) -> Result<String, String> {
    match args.get(i + 1) {
        None => Err(format!("option `{opt}` requires a value")),
        Some(v) if v == "--" => Err(format!("option `{opt}` requires a value (found `--`)")),
        // For limit a leading dash is a bad value we want to report as such; for repo/harness it
        // is almost certainly the next option, so say the value is missing instead.
        Some(v)
            if v.starts_with('-')
                && v != "-"
                && !matches!(opt, "--limit" | "-l") =>
        {
            Err(format!("option `{opt}` requires a value (found `{v}`)"))
        }
        Some(v) => Ok(v.clone()),
    }
}

fn non_empty_value(args: &[String], i: usize, opt: &str) -> Result<String, String> {
    let v = option_value(args, i, opt)?;
    if v.trim().is_empty() {
        return Err(format!("option `{opt}` requires a non-empty value"));
    }
    Ok(v)
}

fn parse_limit(raw: &str) -> Result<usize, String> {
    let expected = format!("expected a whole number from 1 to {MAX_SEARCH_LIMIT}");
    let n: i64 = raw
        .parse()
        .map_err(|_| format!("invalid limit `{raw}`: {expected}"))?;
    if !(1..=MAX_SEARCH_LIMIT as i64).contains(&n) {
        return Err(format!("invalid limit `{raw}`: {expected}"));
    }
    Ok(n as usize)
}

fn print_search_help() {
    println!(
        "Search your local session memory (alias: `mathaka query`).\n\n\
         USAGE:\n  \
           mathaka search [OPTIONS] <query...>\n  \
           mathaka search -- <literal query...>\n\n\
         EXAMPLES:\n  \
           mathaka search \"where did we plan cleaning tasks?\"\n  \
           mathaka search error --harness codex --limit 5\n  \
           mathaka search config --repo memory --json\n  \
           mathaka search -- --flag-that-is-not-an-option\n\n\
         OPTIONS:\n  \
           -r, --repo <name>      Only hits from this repo\n  \
           -H, --harness <name>   Only hits from this harness (t3, codex, claude, antigravity, gemini_web)\n  \
           -l, --limit <n>        Maximum hits to return (1-50, default 20)\n  \
               --json             Print the full JSON response\n  \
               --                 Treat every following argument as literal query text\n  \
           -h, --help             Show this help\n\n\
         Quotes are optional: unquoted words are joined into one query. Use `--` before a\n\
         query that starts with `-`."
    );
}

fn print_search_examples() {
    println!(
        "Usage: mathaka search [OPTIONS] <query...>\n\n\
         Examples:\n  \
           mathaka search \"where did we plan cleaning tasks?\"\n  \
           mathaka search error --harness codex --limit 5\n  \
           mathaka search config --repo memory --json\n  \
           mathaka search -- --literal-query\n\n\
         Run `mathaka search --help` for all options."
    );
}

fn cmd_search(db_path: &Path, args: &[String]) -> Result<(), String> {
    let parsed = parse_search_args(args)?;
    if parsed.help {
        print_search_help();
        return Ok(());
    }
    if parsed.query.is_empty() {
        if parsed.json {
            return Err("search needs a query. Try `mathaka search cleaning tasks --json`.".into());
        }
        print_search_examples();
        return Ok(());
    }
    ensure_db_exists(db_path)?;
    let ro = ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS).map_err(|e| e.to_string())?;
    let resp = search_memory(
        &ro,
        &parsed.query,
        parsed.repo.as_deref(),
        parsed.harness.as_deref(),
        parsed.limit,
    )?;
    if parsed.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&resp).map_err(|e| e.to_string())?
        );
    } else {
        let prefix = show_command_prefix(db_path);
        print!(
            "{}",
            render_search(
                &resp,
                &parsed.query,
                parsed.repo.as_deref(),
                parsed.harness.as_deref(),
                &prefix,
                Theme::detect(),
            )
        );
    }
    Ok(())
}

fn show_command_prefix(db_path: &Path) -> String {
    // A non-default database (from --db, MATHAKA_DB, or config.json) needs the flag repeated in
    // the copy command; the default path works with a bare `mathaka show <id>`.
    if db_path == default_data_dir().join("memory.db") {
        "mathaka".to_string()
    } else {
        format!("mathaka --db {}", shell_quote(&db_path.display().to_string()))
    }
}

fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~' | ':' | '@' | '+' | '=')
        });
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

fn parse_event_id(raw: &str) -> Result<i64, String> {
    let n: i64 = raw
        .parse()
        .map_err(|_| format!("invalid event id `{raw}`: expected a positive whole number"))?;
    if n <= 0 {
        return Err(format!(
            "invalid event id `{n}`: must be a positive whole number"
        ));
    }
    Ok(n)
}

fn set_show_id(slot: &mut Option<i64>, raw: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err("`mathaka show` takes exactly one event id".to_string());
    }
    *slot = Some(parse_event_id(raw)?);
    Ok(())
}

fn print_show_help() {
    println!(
        "Read one search hit plus nearby turns from the same session.\n\n\
         USAGE:\n  \
           mathaka show <event-id>\n\n\
         EXAMPLES:\n  \
           mathaka show 42\n  \
           mathaka --db ~/.mathaka/memory.db show 42\n\n\
         Get an id from `mathaka search <terms>`: every hit prints its own\n\
         `mathaka show <id>` command."
    );
}

fn cmd_show(db_path: &Path, args: &[String]) -> Result<(), String> {
    let mut id = None;
    let mut literal = false;
    for arg in args {
        if literal {
            set_show_id(&mut id, arg)?;
            continue;
        }
        match arg.as_str() {
            "--" => literal = true,
            "-h" | "--help" => {
                print_show_help();
                return Ok(());
            }
            tok if tok.starts_with('-') && tok != "-" => {
                return Err(format!(
                    "unknown option `{tok}` for `mathaka show`. Run `mathaka show --help` for usage."
                ));
            }
            tok => set_show_id(&mut id, tok)?,
        }
    }
    let Some(id) = id else {
        return Err(
            "`mathaka show` requires an event id. Run `mathaka show --help` for usage.".to_string(),
        );
    };

    ensure_db_exists(db_path)?;
    let ro = ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS).map_err(|e| e.to_string())?;
    let sql = format!(
        "WITH hit AS (SELECT id, session_id, seq FROM events WHERE id = {id}),
         preceding AS (
             SELECT e.id FROM hit h CROSS JOIN events e
             WHERE e.session_id = h.session_id AND (e.seq, e.id) < (h.seq, h.id)
             ORDER BY e.seq DESC, e.id DESC LIMIT {SHOW_CONTEXT_TURNS}
         ), following AS (
             SELECT e.id FROM hit h CROSS JOIN events e
             WHERE e.session_id = h.session_id AND (e.seq, e.id) > (h.seq, h.id)
             ORDER BY e.seq, e.id LIMIT {SHOW_CONTEXT_TURNS}
         ), nearby AS (
             SELECT id FROM hit UNION ALL SELECT id FROM preceding UNION ALL SELECT id FROM following
         )
         SELECT e.id, e.session_id, e.seq, e.harness, e.repo, e.ts, e.role, e.kind, e.content
         FROM nearby JOIN events e ON e.id = nearby.id
         ORDER BY e.id != {id}, abs(e.seq - (SELECT seq FROM hit)), e.id"
    );
    let resp = sql_memory(&ro, &sql)?;
    if resp.rows.is_empty() {
        return Err(format!(
            "no event with id {id}. Run `mathaka search <terms>` to find a valid event id."
        ));
    }
    print!("{}", render_show(&resp, id, Theme::detect()));
    Ok(())
}

fn cmd_sql(db_path: &Path, args: &[String]) -> Result<(), String> {
    let mut json_out = false;
    let mut parts = Vec::new();
    for a in args {
        if a == "--json" {
            json_out = true;
        } else {
            parts.push(a.as_str());
        }
    }
    let ro = ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS).map_err(|e| e.to_string())?;
    let resp = sql_memory(&ro, &parts.join(" "))?;
    if json_out || !Theme::is_tty() {
        println!("{}", serde_json::to_string_pretty(&resp).map_err(|e| e.to_string())?);
    } else {
        print!("{}", render_sql_table(&resp, Theme::detect()));
    }
    Ok(())
}

fn cmd_stats(db_path: &Path, args: &[String]) -> Result<(), String> {
    let json_out = args.iter().any(|a| a == "--json");
    let ro = ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS).map_err(|e| e.to_string())?;
    let by_h = sql_memory(&ro, "SELECT harness, COUNT(*) AS events, COUNT(DISTINCT session_id) AS sessions FROM events GROUP BY harness ORDER BY events DESC")?;
    let by_r = sql_memory(&ro, "SELECT COALESCE(repo,'<unattributed>') AS repo, COUNT(*) AS events FROM events GROUP BY repo ORDER BY events DESC LIMIT 15")?;
    let mb = std::fs::metadata(db_path).map(|m| m.len() as f64 / 1_048_576.0).unwrap_or(0.0);
    if json_out {
        let out = serde_json::json!({
            "db_path": db_path.display().to_string(),
            "db_mb": mb,
            "by_harness": by_h.rows,
            "top_repos": by_r.rows,
        });
        println!("{}", serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?);
        return Ok(());
    }
    let harnesses: Vec<(String, i64, i64)> = by_h
        .rows
        .iter()
        .filter_map(|r| Some((r.first()?.as_str()?.to_string(), r.get(1)?.as_i64()?, r.get(2)?.as_i64()?)))
        .collect();
    let repos: Vec<(String, i64)> = by_r
        .rows
        .iter()
        .filter_map(|r| Some((r.first()?.as_str()?.to_string(), r.get(1)?.as_i64()?)))
        .collect();
    print!("{}", render_stats(db_path, mb, &harnesses, &repos, Theme::detect()));
    Ok(())
}

fn cmd_doctor(db_path: &Path) -> Result<(), String> {
    let theme = Theme::detect();
    let (bin, cfg_path, user_cfg, src) = (resolved_bin_path(), default_config_path(), UserConfig::load_default()?, SourceConfig::discover_default()?);
    println!("{} {}", theme.bold("Mathaka Doctor"), theme.dim(&format!("v{}", env!("CARGO_PKG_VERSION"))));
    println!("  {}  {bin}", theme.dim("Binary:"));
    println!("  {}  {} {}", theme.dim("Config:"), cfg_path.display(), theme.dim(if cfg_path.is_file() { "(found)" } else { "(defaults)" }));
    if !user_cfg.disabled_harnesses.is_empty() {
        println!("  {}  {:?}", theme.dim("Disabled:"), user_cfg.disabled_harnesses);
    }
    println!("\n{}", theme.bold("Sources"));
    let ok = theme.bold_green("✓");
    let miss = theme.dim("·");
    let t3_pad = " ".repeat(10);
    match &src.t3_db_path {
        Some(p) => println!("  {ok} {}{t3_pad} {}", theme.harness("t3"), p.display()),
        None => println!("  {miss} {}{t3_pad} {}", theme.dim("t3"), theme.dim("not found")),
    }
    for (name, list) in [
        ("codex", &src.codex_roots),
        ("antigravity", &src.antigravity_brain_dirs),
        ("claude", &src.claude_projects_dirs),
        ("gemini_web", &src.browser_dirs),
    ] {
        let pad = " ".repeat(12usize.saturating_sub(name.len()));
        if list.is_empty() {
            println!("  {miss} {}{pad} {}", theme.dim(name), theme.dim("not found"));
        } else {
            for p in list {
                println!("  {ok} {}{pad} {}", theme.harness(name), p.display());
            }
        }
    }
    println!("\n{}", theme.bold("Database"));
    if db_path.is_file() {
        let mb = std::fs::metadata(db_path).map(|m| m.len() as f64 / 1_048_576.0).unwrap_or(0.0);
        let ro = ReadOnlyDb::open(db_path, DEFAULT_TIMEOUT_MS).ok();
        let ev = ro.as_ref().and_then(|r| r.conn.query_row("SELECT COUNT(*) FROM events", [], |x| x.get::<_, i64>(0)).ok()).unwrap_or(0);
        let se = ro.as_ref().and_then(|r| r.conn.query_row("SELECT COUNT(*) FROM sessions", [], |x| x.get::<_, i64>(0)).ok()).unwrap_or(0);
        println!("  {ok} {}  {}", db_path.display(), theme.dim(&format!("{mb:.2} MB · {} sessions · {} events", fmt_num(se), fmt_num(ev))));
    } else {
        println!("  {miss} {}  {}", db_path.display(), theme.dim("(not created yet — run `mathaka setup`)"));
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
        print!("  ");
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
    for a in uninstall_native_host(None, dry_run)? {
        println!("  [✓] Browser {:<8} {} ({})", a.browser, a.detail, a.path);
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

fn cmd_browser(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("status");
    match sub {
        "install-host" => {
            let (mut browser, mut ext_ids, mut dry_run, mut i) = (None, Vec::new(), false, 1);
            while i < args.len() {
                match args[i].as_str() {
                    "--browser" | "-b" => {
                        i += 1;
                        browser = args.get(i).map(|s| s.as_str());
                    }
                    "--extension-id" | "--ext-id" => {
                        i += 1;
                        if let Some(raw) = args.get(i) {
                            for part in raw.split(',').filter(|s| !s.trim().is_empty()) {
                                ext_ids.push(part.trim().to_string());
                            }
                        }
                    }
                    "--dry-run" => dry_run = true,
                    other => {
                        if !other.starts_with('-') {
                            ext_ids.push(other.to_string());
                        }
                    }
                }
                i += 1;
            }
            let bin = resolved_bin_path();
            let actions = install_native_host(&bin, browser, &ext_ids, dry_run)?;
            if actions.is_empty() {
                println!("No supported Chromium browsers detected. Pass `--browser brave` to force install.");
            } else {
                for a in actions {
                    println!("  [✓] {:<14} {} ({})", a.browser, a.detail, a.path);
                }
                if !dry_run {
                    println!(
                        "\nNative host `{NATIVE_HOST_NAME}` ready for extension ID `{}`.\nNext: open brave://extensions, enable Developer mode, and click \"Load unpacked\" -> extensions/brave-gemini",
                        ext_ids.first().map(|s| s.as_str()).unwrap_or(DEFAULT_EXTENSION_ID)
                    );
                }
            }
            Ok(())
        }
        "uninstall-host" => {
            let (mut browser, mut dry_run, mut i) = (None, false, 1);
            while i < args.len() {
                match args[i].as_str() {
                    "--browser" | "-b" => {
                        i += 1;
                        browser = args.get(i).map(|s| s.as_str());
                    }
                    "--dry-run" => dry_run = true,
                    _ => {}
                }
                i += 1;
            }
            let actions = uninstall_native_host(browser, dry_run)?;
            if actions.is_empty() {
                println!("No `{NATIVE_HOST_NAME}` native host manifests found.");
            } else {
                for a in actions {
                    println!("  [✓] {:<14} {} ({})", a.browser, a.detail, a.path);
                }
            }
            Ok(())
        }
        "status" => {
            let spool = default_browser_dir();
            let mut chats = 0usize;
            if let Ok(rd) = std::fs::read_dir(spool.join("gemini")) {
                chats = rd
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().ends_with(".jsonl"))
                    .count();
            }
            println!("=== Mathaka Browser Bridge ===");
            println!("Native host name: {NATIVE_HOST_NAME}");
            println!("Default ext ID:   {DEFAULT_EXTENSION_ID}");
            println!("Spool dir:        {} ({chats} Gemini chats)", spool.display());
            println!("\nBrowsers:");
            for t in browser_host_targets() {
                let state = if t.manifest_path.is_file() {
                    "installed"
                } else if t.profile_dir.is_dir() {
                    "detected (not installed)"
                } else {
                    "not found"
                };
                println!("  [{}] {:<14} {state} ({})", if t.manifest_path.is_file() { "OK" } else { "--" }, t.label, t.manifest_path.display());
            }
            Ok(())
        }
        other => Err(format!(
            "unknown `browser` subcommand `{other}` (expected install-host, uninstall-host, or status)"
        )),
    }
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
