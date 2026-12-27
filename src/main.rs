mod agefilter;
mod api;
mod attrib;
mod auto;
mod cache;
mod catalog;
mod cleaners;
mod cleanup;
mod compress;
mod config;
mod deleted;
mod docker;
mod dupes;
mod fix;
mod gather;
mod gitbloat;
mod insight;
mod journal;
mod live;
mod logops;
mod logrotate;
mod notify;
mod probes;
mod protect;
#[cfg(test)]
mod qa;
mod qservice;
mod quarantine;
mod rescan;
mod sentinel;
mod setup;
mod snapshot;
mod storage;
mod ui;
mod util;
mod walker;
mod web;

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::path::{Path, PathBuf};
use util::human;

/// dux — disk-full alerts that say which folder grew, who is writing and
/// the safe fix. Start with `dux sentinel`, `dux doctor /` and `dux where /`.
#[derive(Parser)]
#[command(name = "dux", version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("DUX_BUILD_REVISION"), ") [", env!("DUX_BUILD_KIND"), "] source-sha256=", env!("DUX_BUILD_SOURCE_SHA256")), about, long_about = None)]
struct Cli {
    /// Path to open in the TUI (when no subcommand is given)
    path: Option<PathBuf>,

    /// Emit machine-readable JSON instead of a table (read commands).
    #[arg(long, global = true)]
    json: bool,

    /// Walk the disk now instead of using the sentinel's snapshot (when it
    /// is younger than 75 minutes).
    #[arg(long, global = true)]
    fresh: bool,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Deleted files still held open by a process: space you cannot see
    ///
    /// Deleted-but-open files still consuming disk
    #[command(name = "leaks", alias = "deleted-open")]
    DeletedOpen,
    /// Paths dux must never clean: add PATH, remove PATH, list
    ///
    /// Paths dux must never delete, truncate or offer as a fix
    /// (/etc/dux/never-touch). `add PATH`, `remove PATH`, or `list`.
    NeverTouch {
        #[arg(value_parser = ["add", "remove", "list"], default_value = "list")]
        op: String,
        path: Option<PathBuf>,
    },
    /// Background watcher that alerts when a disk fills (runs as a service)
    ///
    /// Watch free space and inodes on every mount (every minute; every 5 s
    /// once a disk is past its warning level) and alert through the system
    /// log, ntfy, Slack, a webhook, email and wall: on crossing a level, when
    /// clearly worse, and on recovery. Runs automatic cleanup when approved.
    Sentinel {
        /// Config file (dux.toml; an old notify.conf beside it is read too)
        #[arg(long, default_value = notify::DEFAULT_CONFIG)]
        config: PathBuf,
        /// Check once: print a df-style summary, alert on thresholds, exit
        #[arg(long)]
        once: bool,
        /// Print the alerts that would be sent instead of sending them
        #[arg(long)]
        dry_run: bool,
    },
    /// Disk health report: biggest folders, known culprits, their fixes
    ///
    /// One-shot disk health report: walks a filesystem once and shows the
    /// biggest folders, known culprits with their safe fix, folders with the
    /// most files, space held by deleted-but-open files and the top writers.
    Doctor {
        /// Filesystem to check
        #[arg(default_value = "/")]
        path: PathBuf,
        /// Worker threads for the walk
        #[arg(long, default_value_t = 4)]
        threads: usize,
        #[command(flatten)]
        fixes: fix::FixArgs,
    },
    /// One JSON document for platforms: disks, folders, files, owners, fixes
    ///
    /// The versioned `dux.analyze/1` document (docs/INTEGRATION.md): disks,
    /// the biggest folders at any depth, folders with most files, biggest
    /// files, owners, deleted-but-open files, known space users and the
    /// checked Cleanup list. From the sentinel's snapshot when it is young
    /// (no walk), else one walk. Always JSON. Exits 1 when the walk
    /// fails (the document, with `errors`, is still printed); Docker and
    /// other collector errors are advisory: listed in `errors`, exit 0.
    Analyze {
        /// Folder to analyse
        #[arg(default_value = "/")]
        path: PathBuf,
        /// Biggest folders at any depth
        #[arg(long, default_value_t = 8000)]
        folders: usize,
        /// Folders with most files
        #[arg(long, default_value_t = 200)]
        inode_folders: usize,
        /// Biggest files (50 MiB and up)
        #[arg(long, default_value_t = 50)]
        files: usize,
        /// Worker threads when a walk is needed
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
    /// Where the space is under a folder, and what grew (from the last snapshot)
    ///
    /// Where the space is, from the latest sentinel folder snapshot, and
    /// what grew since the snapshot before it. Instant; walks nothing.
    Where {
        /// Any folder (its filesystem's latest snapshot is used)
        #[arg(default_value = "/")]
        mount: String,
        /// Snapshot directory
        #[arg(long, default_value = snapshot::DEFAULT_DIR)]
        dir: PathBuf,
        /// How many folders to show
        #[arg(long, default_value_t = 15)]
        top: usize,
    },
    /// Rescan a folder, or a whole filesystem, into the sentinel's snapshot
    ///
    /// Refresh the data dux reports from. With PATH only that folder is
    /// walked and patched into its filesystem's snapshot; with --all the
    /// whole filesystem at PATH is walked and its snapshot rewritten.
    Rescan {
        /// Folder to rescan (with --all, the filesystem root to walk)
        #[arg(default_value = "/")]
        path: PathBuf,
        /// Walk the whole filesystem at PATH instead of only PATH
        #[arg(long)]
        all: bool,
        /// Snapshot directory
        #[arg(long, default_value = snapshot::DEFAULT_DIR)]
        dir: PathBuf,
        /// Worker threads for --all
        #[arg(long, default_value_t = 4)]
        threads: usize,
        /// JSON output
        #[arg(long)]
        json: bool,
    },
    /// Where Docker and Podman use disk: stacks, images, containers, volumes
    ///
    /// Where Docker's disk space goes: images (unique vs shared), container
    /// writable layers and logs, volumes, build cache, real folder sizes on
    /// disk and a per compose project roll-up, plus a previewed cleanup plan.
    Docker {
        #[command(flatten)]
        fixes: fix::FixArgs,
        /// Container logs at least this big are trimmed to their last 10 MiB
        #[arg(long, default_value = "100M")]
        big_log: String,
        /// Rows per section
        #[arg(long, default_value_t = 10)]
        top: usize,
    },
    /// Biggest files and folders
    ///
    /// Biggest files and folders on a filesystem, from one fast walk, plus
    /// what grew since the last sentinel snapshot.
    Biggest {
        #[arg(default_value = "/")]
        path: PathBuf,
        /// How many of each to show
        #[arg(short = 'n', long, default_value_t = 10)]
        top: usize,
        /// Only the biggest files
        #[arg(long, conflicts_with = "folders")]
        files: bool,
        /// Only the biggest folders
        #[arg(long)]
        folders: bool,
        /// Also show each file's owner and full path
        #[arg(short = 'l', long)]
        long: bool,
        /// Only list files at least this big
        #[arg(long, default_value = "50M")]
        min: String,
        /// Only files unchanged for at least this long (90d, 2w, 6m, 1y)
        #[arg(long, value_name = "AGE")]
        older_than: Option<String>,
        /// Only files changed within this long (d, w, m or y)
        #[arg(long, value_name = "AGE")]
        newer_than: Option<String>,
        #[arg(long, default_value_t = 4)]
        threads: usize,
        #[command(flatten)]
        fixes: fix::FixArgs,
    },
    /// Files with the same content, and Docker images under several tags
    ///
    /// Same-content files of 1 MiB or more (same size, then the same first
    /// and last 64 KiB, then the same SHA-256), biggest waste first; hard
    /// links are one file. For / also Docker volumes and container layers
    /// (by name, never removed) and images under several tags. Copies to
    /// remove are picked by number with --fix (RISKY; a copy always stays).
    Dupes {
        #[arg(default_value = "/")]
        path: PathBuf,
        /// Smallest file compared
        #[arg(long, default_value = "1M")]
        min_size: String,
        /// Also search Docker volumes and container layers (on for /)
        #[arg(long, conflicts_with = "no_docker")]
        docker: bool,
        /// Leave Docker out
        #[arg(long)]
        no_docker: bool,
        #[arg(long, default_value_t = 4)]
        threads: usize,
        /// Files read at the same time
        #[arg(long, default_value_t = 2)]
        readers: usize,
        #[command(flatten)]
        fixes: fix::FixArgs,
    },
    /// Logs by size, who writes them, and how fast they grow
    ///
    /// Every log on a filesystem: journal, system, Docker and application logs,
    /// active vs rotated, live growth per minute and the process writing each.
    Logs {
        #[arg(default_value = "/")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 25)]
        top: usize,
        /// Only list logs at least this big
        #[arg(long, default_value = "10M")]
        min: String,
        /// Seconds to sample log growth (0 = skip)
        #[arg(long, default_value_t = 3)]
        sample: u64,
        /// Full paths and who writes each log
        #[arg(short = 'l', long)]
        long: bool,
        #[arg(long, default_value_t = 4)]
        threads: usize,
        /// Remove a logrotate rule dux wrote (/etc/logrotate.d/dux-NAME)
        #[arg(long, value_name = "NAME", conflicts_with_all = ["fix", "select", "apply_safe", "apply_all", "dry_run"])]
        remove_rule: Option<String>,
        #[command(flatten)]
        fixes: fix::FixArgs,
    },
    /// Projects and apps: source, build output and git history
    ///
    /// Per project and per app breakdown: source, build output and git
    /// history for every project found, app data folders, Docker compose
    /// projects, and a previewed cleanup of build output in idle projects.
    #[command(name = "projects", alias = "pp")]
    Pp {
        #[arg(default_value = "/")]
        path: PathBuf,
        #[arg(short = 'n', long, default_value_t = 25)]
        top: usize,
        /// Projects idle this many days are offered for build-output cleanup
        #[arg(long, default_value_t = 10)]
        stale_days: u64,
        #[arg(long, default_value_t = 4)]
        threads: usize,
        #[command(flatten)]
        fixes: fix::FixArgs,
    },
    /// Every cleanup suggestion rated SAFE, CAUTION or RISKY, to pick and apply
    ///
    /// Guided cleanup: every suggestion rated SAFE, CAUTION or RISKY, with what
    /// it is, how much it frees and how to undo it. Asks before each step on a
    /// terminal; RISKY items are never done by dux, only explained.
    Fix {
        #[command(flatten)]
        fixes: fix::FixArgs,
        /// Only suggestions up to this level: 1 = journal; 2 = + logs;
        /// 3 = + package caches, temp files, dumps, Docker, build output
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=3))]
        level: Option<u8>,
        /// Projects idle this many days are offered for build-output cleanup
        #[arg(long, default_value_t = 10)]
        stale_days: u64,
        /// Skip the project and big-old-file walk (faster)
        #[arg(long)]
        quick: bool,
    },
    /// Terminal UI (the same as plain `dux`)
    ///
    /// Terminal UI on the new design: Disks, Folders, Docker, Logs, Projects
    /// and Fixes (pick with Space, s, a; apply with Enter).
    Ui {
        #[arg(default_value = "/")]
        path: PathBuf,
    },
    /// Read-only web dashboard, JSON API and Prometheus metrics (token protected)
    ///
    /// The five views of the terminal UI, read-only, plus /api/v1/... (the
    /// same JSON as the CLI --json output) and /metrics. Listens on
    /// 127.0.0.1 and needs the token for every request.
    Web {
        /// Filesystem to report on
        #[arg(default_value = "/")]
        path: PathBuf,
        #[arg(long, default_value = "127.0.0.1:8099")]
        listen: String,
        /// Access token (default: a new random one, printed at start)
        #[arg(long)]
        token: Option<String>,
        /// Seconds between background refreshes
        #[arg(long, default_value_t = 300)]
        refresh: u64,
    },
    /// Live disk I/O: who is writing and reading which files
    ///
    /// Live disk I/O: per-disk speed, the processes writing and reading most,
    /// each file being written (speed, growth, writer) or read, and full
    /// details of the top writers so a culprit can be tracked down.
    Io {
        /// Seconds between samples
        #[arg(long, default_value_t = 2)]
        interval: u64,
        /// Number of samples to print (0 = until Ctrl-C)
        #[arg(long, default_value_t = 1)]
        count: u32,
        #[arg(long, default_value_t = 15)]
        top: usize,
    },
    /// Turn every change on or off: the emergency brake
    ///
    /// `dux actions off` makes dux refuse every change (UI, CLI and automatic
    /// cleanup) until `dux actions on`. Reports stay available.
    Actions {
        #[arg(value_parser = ["on", "off", "status"], default_value = "status")]
        state: String,
    },
    /// Automatic cleanup: what is approved, announced and watched
    ///
    /// `dux auto` shows the approved folders and actions, build output
    /// announced for deletion, and logs watched after cleanup. `dux auto keep
    /// PATH` keeps announced build output from automatic deletion. `dux auto
    /// allow` lets the sandboxed service change the approved folders (done
    /// by dux setup; needed after editing dux.toml by hand).
    Auto {
        #[arg(value_parser = ["status", "keep", "unkeep", "allow"], default_value = "status")]
        op: String,
        path: Option<PathBuf>,
        #[arg(long, default_value = notify::DEFAULT_CONFIG)]
        config: PathBuf,
    },
    /// Guided setup: alerts (with a test), thresholds, never-touch, cleanup
    ///
    /// Writes /etc/dux/dux.toml (mode 600). Re-run any time: every answer
    /// defaults to the current value. Without a terminal, edit the file.
    Setup {
        #[arg(long, default_value = config::DEFAULT_FILE)]
        config: PathBuf,
        /// Print the documented example config (every setting) and exit
        #[arg(long)]
        print_example: bool,
    },
    /// What dux moved to quarantine: list, restore (ID) or purge
    ///
    /// CAUTION and RISKY deletes, and files and folders picked by hand in
    /// the TUI, are moved to <mountpoint>/.dux-quarantine and kept 7 days
    /// ([quarantine] days). `dux undo` lists them, `dux undo ID` puts one
    /// back (never over an existing path), and `dux undo --purge ID`,
    /// `--purge --all` or `--purge --older-than DAYS` deletes for good.
    Undo {
        /// The entry to restore (or, with --purge, to delete)
        id: Option<String>,
        /// Delete quarantined entries for good: an ID, --all or --older-than
        #[arg(long)]
        purge: bool,
        /// With --purge: every entry
        #[arg(long, requires = "purge", conflicts_with_all = ["id", "older_than"])]
        all: bool,
        /// With --purge: entries older than this many days
        #[arg(long, value_name = "DAYS", requires = "purge", conflicts_with = "id")]
        older_than: Option<u64>,
        /// Installer step: create each local disk's quarantine folder and let
        /// the sentinel service write them
        #[arg(long, hide = true, conflicts_with_all = ["id", "purge"])]
        prepare_service: bool,
    },
    /// List, validate or apply new cleaner registry plans (read-only by default)
    Cleaners {
        #[command(subcommand)]
        op: CleanersOp,
    },
    /// Send a test alert to every configured channel
    ///
    /// Send a test alert to every configured channel
    NotifyTest {
        /// Config file (dux.toml; an old notify.conf beside it is read too)
        #[arg(long, default_value = notify::DEFAULT_CONFIG)]
        config: PathBuf,
        /// info, warning or critical (critical also tests wall)
        #[arg(long, default_value = "warning")]
        severity: String,
    },
}

/// Log to stderr (the journal under systemd) at info unless RUST_LOG says otherwise.
fn init_alert_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();
}

/// Write the web access token to a private (0600) file so a service can
/// start without the secret appearing in stdout/journald. Returns the path.
fn write_secret_file(token: &str) -> Option<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = if unsafe { libc::geteuid() } == 0 {
        PathBuf::from("/run/dux")
    } else {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/dux")))
            .unwrap_or_else(|| PathBuf::from("/tmp"))
    };
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join("web-token");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    f.write_all(token.as_bytes()).ok()?;
    f.write_all(b"\n").ok()?;
    Some(path)
}

fn main() {
    // Restore default SIGPIPE so `dux ... | head` exits quietly instead of
    // panicking with "Broken pipe" (Rust ignores SIGPIPE by default).
    // SAFETY: signal accepts this constant and SIG_DFL is its documented sentinel.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    // Exit codes (spec OUT-7): 0 ok, 1 error, 2 usage (clap), 3 refused for safety.
    if let Err(e) = real_main() {
        eprintln!("dux: {e:#}");
        std::process::exit(exit_code(&e));
    }
}

/// The exit code for an error (spec OUT-7): 3 when anything in its chain
/// is a safety refusal, else 1. (Usage errors exit 2 inside clap.)
fn exit_code(e: &anyhow::Error) -> i32 {
    if e.chain()
        .any(|c| c.downcast_ref::<util::Refused>().is_some())
    {
        3
    } else {
        1
    }
}

#[derive(Subcommand)]
enum CleanersOp {
    /// Show cleaner definitions and instance status with reasons
    List {
        /// Show unavailable rules too (default text view hides missing-tool/cache rules; JSON always includes all)
        #[arg(long)]
        all: bool,
    },
    /// Validate built-in and local cleaner rules; non-zero on any error
    Validate,
    /// Preview one cleaner instance; apply built-ins with --yes or local rules with typed confirmation
    Apply {
        /// Cleaner definition ID, e.g. builtin.cargo-downloads or local.app-cache
        id: String,
        /// Disambiguate instance by owner UID
        #[arg(long)]
        owner_uid: Option<u32>,
        /// Disambiguate instance by exact target directory path
        #[arg(long)]
        path: Option<PathBuf>,
        /// Non-interactive confirmation for built-in plans only (never local rules)
        #[arg(long, conflicts_with_all = ["confirm", "interactive"])]
        yes: bool,
        /// Typed confirmation: exact target path string (required non-interactively for local rules)
        #[arg(long, value_name = "TARGET", conflicts_with_all = ["yes", "interactive"])]
        confirm: Option<String>,
        /// Prompt on an interactive terminal to type the exact target path
        #[arg(long, conflicts_with_all = ["yes", "confirm"])]
        interactive: bool,
        /// Delete at once instead of moving CAUTION and RISKY files to the
        /// quarantine (frees space now; no undo)
        #[arg(long)]
        no_quarantine: bool,
    },
}

/// The folder a report walks, in canonical form (absolute, symlinks
/// resolved, no trailing slash): "/var/", "." and /var/run name the real
/// folder, so mount skipping, snapshots and reported paths agree.
fn scan_root(path: &Path) -> Result<String> {
    let c =
        std::fs::canonicalize(path).with_context(|| format!("cannot open {}", path.display()))?;
    anyhow::ensure!(c.is_dir(), "{} is not a folder", path.display());
    c.into_os_string()
        .into_string()
        .map_err(|c| anyhow::anyhow!("{} is not valid UTF-8", c.to_string_lossy()))
}

/// The `dux.analyze/1` document for one gather, and the command's result:
/// an error when the walk failed (the document is still printed, so a
/// platform sees `errors`). Docker and other collector errors are advisory:
/// they are listed in `errors` and the command still succeeds.
fn analyze_output(g: &gather::Gathered, p: &str, o: &api::AnalyzeOpts) -> (String, Result<()>) {
    let doc = api::analyze_json(g, p, o).to_string();
    let res = if g.tree.is_some() {
        Ok(())
    } else {
        let why = g
            .errors
            .iter()
            .find(|e| e.starts_with("walk "))
            .cloned()
            .unwrap_or_else(|| format!("walk {p}: failed"));
        Err(anyhow::anyhow!("{why}"))
    };
    (doc, res)
}

fn run_analyze(p: &str, threads: usize, o: &api::AnalyzeOpts) -> Result<()> {
    let g = gather::gather(p, threads, None);
    let (doc, res) = analyze_output(&g, p, o);
    println!("{doc}");
    res
}

fn clean_text(s: &str) -> String {
    s.chars().flat_map(|c| c.escape_debug()).collect()
}

fn opt_bytes_text(v: &serde_json::Value) -> String {
    v.as_u64()
        .map(|b| format!("{b} ({})", util::human(b as i64)))
        .unwrap_or_else(|| "unknown".into())
}

/// `dux logs --remove-rule NAME`: remove a logrotate rule dux wrote
/// (only a `dux-*` file in /etc/logrotate.d that carries dux's header),
/// through the audited cleanup path.
fn remove_logrotate_rule(name: &str, json: bool) -> Result<()> {
    let path = logrotate::rule_path_for(name);
    // Checked before anything is recorded: nothing to remove, nothing to audit.
    logrotate::check_remove(&path)?;
    // SAFETY: geteuid has no preconditions.
    anyhow::ensure!(
        unsafe { libc::geteuid() } == 0,
        "removing {} needs root",
        path.display()
    );
    cleanup::apply(&logrotate::remove_item(&path))?;
    if json {
        println!("{}", serde_json::json!({"removed": path}));
    } else {
        println!(
            "Removed {}. Audit log: {}",
            path.display(),
            cleanup::AUDIT_LOG
        );
    }
    Ok(())
}

fn run_fix_explain(fixes: &fix::FixArgs, json: bool) -> Result<()> {
    if fixes.fix || fixes.select.is_some() || fixes.apply_safe || fixes.apply_all || fixes.dry_run {
        anyhow::bail!(
            "--explain is read-only and cannot be combined with apply or selection flags"
        );
    }
    let id = fixes.explain.as_deref().unwrap_or("");
    let offset = fixes
        .offset
        .map(|o| usize::try_from(o).unwrap_or(usize::MAX))
        .unwrap_or(0);
    let limit = fixes
        .limit
        .map(|l| usize::try_from(l).unwrap_or(usize::MAX))
        .unwrap_or(100);
    anyhow::ensure!(
        (1..=1000).contains(&limit),
        "--limit must be between 1 and 1000"
    );

    let snap = cleaners::registry::collect_snapshot();
    let matching: Vec<&cleaners::preview::InstancePlan> =
        snap.plans.iter().filter(|p| p.id == id).collect();
    if matching.is_empty() {
        anyhow::bail!(
            "unknown cleaner id `{}` (run `dux cleaners list` to see available rules)",
            clean_text(id)
        );
    }
    if json {
        let items: Vec<serde_json::Value> = matching
            .iter()
            .map(|p| p.to_explain_json(fixes.details, offset, limit))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&cleaners::preview::envelope(items))?
        );
        return Ok(());
    }
    for p in &matching {
        let j = p.to_explain_json(fixes.details, offset, limit);
        println!(
            "{} (revision {}, {}, auto_eligible=false)",
            clean_text(&p.id),
            p.revision,
            p.safety.as_str()
        );
        println!(
            "  status: {} ({})",
            p.status.as_str(),
            p.reason.map(|r| r.as_str()).unwrap_or("-")
        );
        if p.status == cleaners::preview::Status::Unavailable
            || p.status == cleaners::preview::Status::Invalid
        {
            println!("  summary: {}", clean_text(&p.summary));
            continue;
        }
        println!("  owner_uid: {}", p.owner_uid);
        println!("  location: {:?}", p.target);
        println!("  retention: >= {} days (mtime)", p.min_age_days);
        println!("  recovery: {}", clean_text(&p.recovery));
        println!(
            "  eligible: {} files, {} bytes; blocked: {} files, {} bytes",
            j["eligible_files"],
            opt_bytes_text(&j["eligible_bytes"]),
            j["blocked_files"],
            j["blocked_bytes"]
        );
        if let Some(pk) = j.get("packages") {
            for row in pk.as_array().into_iter().flatten() {
                println!(
                    "  package: {:?} ({:?})",
                    row["name"].as_str().unwrap_or(""),
                    row["version"].as_str().unwrap_or("-")
                );
            }
        }
        if !p.manual_hint.is_empty() {
            println!("  note: {}", clean_text(&p.manual_hint));
        }
        if fixes.details {
            let ft = j["files_total"].as_u64().unwrap_or(0);
            let fo = j["files_omitted"].as_u64().unwrap_or(0);
            println!("  files: total={ft} omitted={fo} offset={offset} limit={limit}");
            for row in j["files"].as_array().into_iter().flatten() {
                println!(
                    "    {} {:>12} bytes age={}d reason={} path={:?}",
                    row["decision"].as_str().unwrap_or(""),
                    row["allocated"].as_u64().unwrap_or(0),
                    row["age_days"].as_u64().unwrap_or(0),
                    row["reason"].as_str().unwrap_or("-"),
                    row["path"].as_str().unwrap_or("")
                );
            }
        }
    }
    Ok(())
}

fn run_cleaners(op: CleanersOp, json: bool) -> Result<()> {
    use std::io::{BufRead, IsTerminal};
    match op {
        CleanersOp::List { all } => {
            let snap = cleaners::registry::collect_snapshot();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&snap.summary_document())?
                );
            } else {
                print!(
                    "{}",
                    cleaners::registry::format_list_text(&snap, all, &util::Colors::detect())
                );
            }
            Ok(())
        }
        CleanersOp::Validate => {
            let builtins = cleaners::registry::builtin_defs();
            let roots_res = cleaners::local::load_approved_roots(Path::new(config::DEFAULT_FILE));
            let roots_for_local = roots_res.clone().unwrap_or_default();
            let local = cleaners::local::load_local_rules(
                Path::new(cleaners::local::DEFAULT_LOCAL_DIR),
                &roots_for_local,
                &cleaners::local::LocalLoadOpts::default(),
            );
            let (ok, errors) = cleaners::registry::validation_report(
                &builtins,
                &local,
                roots_res.as_ref().err().map(|s| s.as_str()),
            );
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": ok,
                        "builtins_count": builtins.as_ref().map(|b| b.len()).unwrap_or(0),
                        "local_count": local.defs.len(),
                        "errors": errors,
                    }))?
                );
            } else {
                for e in &errors {
                    println!("error: {}", clean_text(e));
                }
                println!("cleaner validation: {}", if ok { "ok" } else { "failed" });
            }
            if ok {
                Ok(())
            } else {
                Err(anyhow::anyhow!(
                    "cleaner validation failed ({} error(s))",
                    errors.len()
                ))
            }
        }
        CleanersOp::Apply {
            id,
            owner_uid,
            path,
            yes,
            confirm,
            interactive,
            no_quarantine,
        } => {
            let snap = cleaners::registry::collect_snapshot();
            let p = cleaners::registry::select_single_instance(
                &snap.plans,
                &id,
                owner_uid,
                path.as_deref(),
            )
            .map_err(anyhow::Error::msg)?;

            if !yes && confirm.is_none() && !interactive {
                // Preview is always read-only for built-in and local rules.
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&p.to_explain_json(true, 0, 100))?
                    );
                } else {
                    let eb = p
                        .eligible_bytes()
                        .map(|b| format!("{b} ({})", util::human(b as i64)))
                        .unwrap_or_else(|| "unknown".into());
                    println!(
                        "preview only (nothing applied): {} [{}] on {:?} — status={} reason={} files={} bytes={} auto_eligible=false",
                        clean_text(&p.id),
                        p.origin.as_str(),
                        p.target,
                        p.status.as_str(),
                        p.reason.map(|r| r.as_str()).unwrap_or("-"),
                        p.eligible_files(),
                        eb
                    );
                    if !p.manual_hint.is_empty() {
                        println!("{}", clean_text(&p.manual_hint));
                    }
                    if let Some(h) = cleaners::apply::apply_hint(p) {
                        println!("{h}");
                    }
                }
                return Ok(());
            }

            let method = if yes {
                cleaners::apply::ConfirmMethod::YesFlag
            } else if let Some(c) = confirm {
                cleaners::apply::ConfirmMethod::TypedPath(c)
            } else {
                if !std::io::stdin().is_terminal() {
                    anyhow::bail!(
                        "--interactive requires an interactive terminal (non-interactive local apply uses --confirm <exact target path>)"
                    );
                }
                eprint!("{}", cleaners::apply::confirmation_prompt_text(p));
                use std::io::Write;
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                std::io::stdin()
                    .lock()
                    .read_line(&mut line)
                    .map_err(|e| anyhow::anyhow!("reading confirmation failed: {e}"))?;
                let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                cleaners::apply::ConfirmMethod::TypedPath(trimmed)
            };

            let brake = PathBuf::from(cleanup::KILL_SWITCH);
            let mut collect_fresh = || cleaners::registry::collect_snapshot().plans;
            let mut collect_proc =
                || cleaners::activity::ProcessTable::collect(std::path::Path::new("/proc"));
            // CAUTION and RISKY plans go to the quarantine (dux undo).
            let rating = match p.safety {
                cleaners::schema::RuleSafety::Safe => fix::Safety::Safe,
                cleaners::schema::RuleSafety::Caution => fix::Safety::Caution,
                cleaners::schema::RuleSafety::Risky => fix::Safety::Risky,
            };
            if !no_quarantine && rating != fix::Safety::Safe {
                if let Some(w) = quarantine::critical_warning(&p.target, "--no-quarantine") {
                    eprintln!("warning: {w}");
                }
            }
            let mut warn = |m: &str| eprintln!("{m}");
            let mut apply_one = |it: &cleanup::Item| {
                quarantine::apply(
                    it,
                    &mut quarantine::Opts {
                        rating,
                        no_quarantine,
                        fallback: quarantine::Fallback::Warn(&mut warn),
                    },
                )
                .map(|d| {
                    if let quarantine::Done::Quarantined(id) = d {
                        eprintln!("moved to quarantine {id} (dux undo {id} restores)");
                    }
                })
            };
            // `plan` is the confirmed preview: the native command runs only
            // when a fresh check finds a non-empty subset of what it showed.
            let mut native_recheck =
                |plan: &cleaners::preview::InstancePlan| cleaners::extra::recheck(plan);
            let mut audit = |v: serde_json::Value| cleanup::audit(v);
            let rep = cleaners::apply::run_cleaner_apply(
                p,
                &method,
                &mut collect_fresh,
                &brake,
                &mut collect_proc,
                &mut apply_one,
                &mut native_recheck,
                util::now_secs(),
                &mut audit,
            )
            .map_err(anyhow::Error::msg)?;

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "schema": "dux.cleaners/1",
                        "status": format!("{:?}", rep.status),
                        "completed": rep.completed,
                        "failed": rep.failed,
                        "skipped": rep.skipped,
                        "errors": rep.errors.iter().map(|e| clean_text(e)).collect::<Vec<_>>(),
                    }))?
                );
            } else {
                println!(
                    "apply result: {:?} completed={} failed={} skipped={}",
                    rep.status, rep.completed, rep.failed, rep.skipped
                );
                for e in &rep.errors {
                    println!("  {}", clean_text(e));
                }
            }
            match rep.status {
                cleaners::preview::ExecStatus::Completed => Ok(()),
                _ => Err(anyhow::anyhow!(
                    "cleaner apply did not complete cleanly ({:?})",
                    rep.status
                )),
            }
        }
    }
}

fn cli_command() -> clap::Command {
    Cli::command()
}

fn real_main() -> Result<()> {
    let matches = cli_command().get_matches();
    let cli = Cli::from_arg_matches(&matches)?;
    let json = cli.json;
    cache::set_fresh(cli.fresh);
    // Commands that walk the disk show live progress on a terminal.
    if matches!(
        cli.cmd,
        Some(
            Cmd::Doctor { .. }
                | Cmd::Biggest { .. }
                | Cmd::Dupes { .. }
                | Cmd::Logs { .. }
                | Cmd::Pp { .. }
                | Cmd::Fix { .. }
                | Cmd::Docker { .. }
                | Cmd::Auto { .. }
        )
    ) {
        walker::show_progress();
    }

    match cli.cmd {
        Some(Cmd::Sentinel {
            config,
            once,
            dry_run,
        }) => {
            init_alert_logging();
            let (mut cfg, settings) = notify::NotifyConfig::load_checked(&config)?;
            cfg.dry_run = dry_run;
            if once && json {
                println!("{}", api::disks_json(&gather::disks()));
                return Ok(());
            }
            if once {
                print!("{}", sentinel::snapshot_report(&settings)?);
            }
            sentinel::run(&cfg, settings, once)?;
        }
        Some(Cmd::Analyze {
            path,
            folders,
            inode_folders,
            files,
            threads,
        }) => {
            let p = scan_root(&path)?;
            let o = api::AnalyzeOpts {
                folders,
                inode_folders,
                files,
            };
            run_analyze(&p, threads, &o)?;
        }
        Some(Cmd::Doctor {
            path,
            threads,
            fixes,
        }) => {
            let p = scan_root(&path)?;
            if json {
                // The report as data is the analyze document (spec CACHE-4).
                let o = api::AnalyzeOpts {
                    folders: 8000,
                    inode_folders: 200,
                    files: 50,
                };
                // The analyze document plus `storage` (pools, RAID,
                // quotas, snapshots, thin pools, reserved blocks).
                let g = gather::gather(&p, threads, None);
                let (doc, res) = analyze_output(&g, &p, &o);
                let mut v: serde_json::Value = serde_json::from_str(&doc)?;
                v["storage"] = storage::to_json(&storage::collect(storage::Want::ALL));
                println!("{v}");
                return res;
            }
            let fs = sentinel::statvfs(&p)?;
            let mut writers = attrib::Writers::default();
            writers.sample(util::now_secs());
            // One walk gives the tree and the checked Cleanup list (the same
            // list as dux fix, the UI and the web).
            let g = gather::gather(&p, threads, None);
            let tree = g.tree.clone().context("the walk failed")?;
            // Bytes the checked Cleanup list frees under a folder.
            // `inner`: other listed folders inside `dir`, counted on their own line.
            let freeable_in =
                |dir: &str, inner: &[String]| gather::freeable_in(&g.fixes, dir, inner);
            std::thread::sleep(std::time::Duration::from_secs(1));
            writers.sample(util::now_secs());
            let deleted = deleted::deleted_open().unwrap_or_default();
            let held: i64 = deleted.iter().map(|d| d.size).sum();
            let c = util::Colors::detect();
            let st = &tree.stats;
            let pct = fs.used_pct();
            let level = if pct >= 95.0 {
                c.red
            } else if pct >= 85.0 {
                c.yellow
            } else {
                c.green
            };
            let bar = |frac: f64, w: usize| {
                let n = (frac.clamp(0.0, 1.0) * w as f64).round() as usize;
                format!("{}{}", "█".repeat(n), "░".repeat(w - n))
            };
            println!(
                "\n {}{p}{}  {level}{}{}  {level}{}{pct:.1}%{}   {} used of {} · {}{} free{}",
                c.bold,
                c.reset,
                bar(pct / 100.0, 24),
                c.reset,
                c.bold,
                c.reset,
                human(fs.used as i64),
                human(fs.total as i64),
                c.bold,
                human(fs.avail as i64),
                c.reset
            );
            println!(
                "{}  scanned {} entries in {:.0} s{}",
                c.dim, st.entries, st.seconds, c.reset
            );
            let head = |t: &str| println!("\n {}{}{t}{}", c.bold, c.cyan, c.reset);
            // What dux moved to quarantine, per disk: freed only when purged.
            let ql = quarantine::doctor_lines(util::now_secs());
            if !ql.is_empty() {
                head("QUARANTINE: freed only when purged (dux undo)");
                for l in &ql {
                    println!("   {l}");
                }
            }
            // Inodes only when they are a problem.
            if let Some(ip) = fs.inode_pct().filter(|x| *x >= 85.0) {
                head(&format!(
                    "INODES {ip:.0}% USED: new files fail when they run out"
                ));
                for (f, n) in walker::most_entries(&tree.root, 5) {
                    println!("   {n:>11}  {f}");
                }
            }
            head("BIGGEST FOLDERS");
            let top = walker::largest_at_depth(&tree.root, 2, 5);
            let maxb = top.first().map(|(_, b)| *b).unwrap_or(1).max(1);
            for (f, b) in &top {
                println!(
                    "   {:>11}  {}{}{}  {f}",
                    human(*b as i64),
                    c.blue,
                    bar(*b as f64 / maxb as f64, 12),
                    c.reset
                );
            }
            let mut cul: Vec<_> = attrib::catalog_sizes(&tree)
                .into_iter()
                .filter(|(_, _, b)| *b >= 100 << 20)
                .collect();
            cul.sort_by_key(|(_, _, b)| std::cmp::Reverse(*b));
            if !cul.is_empty() {
                head("KNOWN SPACE USERS");
                for (k, cpath, b) in cul.iter().take(10) {
                    println!(
                        "   {:>11}  {}{}{}  {}{cpath}{}",
                        human(*b as i64),
                        c.bold,
                        k.label,
                        c.reset,
                        c.dim,
                        c.reset
                    );
                    // systemd-tmpfiles removes only old files: say how much.
                    let fix = match cpath.as_str() {
                        "/tmp" | "/var/tmp" => {
                            let days = if cpath == "/tmp" { 10 } else { 30 };
                            let aged = catalog::tmp_aged(cpath, days, util::now_secs());
                            format!(
                                "systemd-tmpfiles --clean frees only files untouched {days}+ days: {} here; the rest is recent or in use (dux where {cpath})",
                                human(aged as i64)
                            )
                        }
                        _ => k.fix.to_string(),
                    };
                    let inner: Vec<String> = cul
                        .iter()
                        .map(|(_, q, _)| q.clone())
                        .filter(|q| {
                            q != cpath
                                && q.starts_with(&format!("{}/", cpath.trim_end_matches('/')))
                        })
                        .collect();
                    let (fb, fnum) = freeable_in(cpath, &inner);
                    if fnum > 0 {
                        println!(
                            "   {:>11}  {}→ dux fix can free {} here ({fnum} checked item{}){}",
                            "",
                            c.green,
                            human(fb as i64),
                            if fnum == 1 { "" } else { "s" },
                            c.reset
                        );
                    }
                    println!("   {:>11}  {}{fix}{}", "", c.dim, c.reset);
                }
                if cul.len() > 10 {
                    println!(
                        "   {}… {} more (dux where {p}){}",
                        c.dim,
                        cul.len() - 10,
                        c.reset
                    );
                }
            }
            // Deleted-but-open files only when there are some.
            if held >= 1 << 20 {
                head(&format!(
                    "DELETED BUT STILL OPEN: {} in {} files",
                    human(held),
                    deleted.len()
                ));
                for d in deleted.iter().take(3) {
                    println!(
                        "   {:>11}  pid {} {}  {}{}{}",
                        human(d.size),
                        d.pid,
                        d.process,
                        c.dim,
                        d.path,
                        c.reset
                    );
                }
                println!(
                    "   {}→ the space returns when those processes close them (dux leaks){}",
                    c.green, c.reset
                );
            }
            let gap = fs.used.saturating_sub(tree.root.total_bytes);
            if gap >= (1u64 << 30) {
                println!("\n {}note:{} {} more is used than all files add up to (deleted-but-open files, snapshots, or another mount hides files)", c.yellow, c.reset, human(gap as i64));
            }
            // Pools, RAID, quotas, this disk's snapshots and reserved blocks.
            let quota_pct = notify::NotifyConfig::load_checked(Path::new(notify::DEFAULT_CONFIG))
                .map(|(_, s)| s.storage.quota_pct)
                .unwrap_or(90.0);
            let sto = storage::doctor_lines(
                &storage::collect(storage::Want::ALL),
                &storage_mount(&p),
                quota_pct,
            );
            if !sto.is_empty() {
                head("STORAGE");
                for l in sto {
                    println!("   {l}");
                }
            }
            let w = writers.summary(5);
            if !w.is_empty() {
                head("WRITING NOW");
                println!("   {w}");
            }
            let s: Vec<fix::Suggestion> = g.fixes;
            fix::offer("this disk", s, &fixes)?;
        }
        Some(Cmd::Where { mount, dir, top }) => {
            // Any folder: find the filesystem it is on, open that snapshot,
            // then show this folder's own sub-folders and what grew under it.
            let abs = walker::canonical_root(&mount);
            let mounts = sentinel::parse_mountinfo(
                &std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(),
            );
            let fs = mounts
                .iter()
                .map(|m| m.path.as_str())
                .filter(|m| *m == "/" || abs == *m || abs.starts_with(&format!("{m}/")))
                .max_by_key(|m| m.len())
                .unwrap_or("/")
                .to_string();
            let used = sentinel::statvfs(&fs).ok().map(|u| u.used);
            print!("{}", where_report_used(&abs, &fs, &dir, top, json, used)?);
        }
        Some(Cmd::Rescan {
            path,
            all,
            dir,
            threads,
            json,
        }) => {
            let p = walker::canonical_root(&path.to_string_lossy());
            if all {
                let (entries, bytes) = rescan::rescan_all(&p, &dir, threads, None)?;
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"ok": true, "path": p, "all": true, "entries": entries, "bytes": bytes})
                    );
                } else {
                    println!(
                        "rescanned {p}: {entries} entries, {}",
                        util::human(bytes as i64)
                    );
                }
            } else {
                match rescan::rescan_folder(&p, &dir)? {
                    Some((before, after)) => {
                        if json {
                            println!(
                                "{}",
                                serde_json::json!({"ok": true, "path": p, "all": false, "before": before, "bytes": after})
                            );
                        } else {
                            println!(
                                "rescanned {p}: {} -> {}",
                                util::human(before as i64),
                                util::human(after as i64)
                            );
                        }
                    }
                    None => anyhow::bail!(
                        "{p} is not a subfolder of an existing snapshot in {}; run `dux rescan --all {p}` to walk its filesystem",
                        dir.display()
                    ),
                }
            }
        }
        Some(Cmd::Docker {
            fixes,
            big_log,
            top,
        }) => {
            let r = docker::collect()?;
            for w in &r.warnings {
                eprintln!("dux: warning: {w}");
            }
            if json {
                println!("{}", api::docker_json(&r));
                return Ok(());
            }
            let h = |b: u64| human(b as i64);
            let unused_img: u64 = r.unused_images().map(|i| i.unique).sum();
            let unused_vol: u64 = r.unused_volumes().map(|v| v.size).sum();
            println!("Docker at {}", r.root_dir);
            println!(
                "  images      {:>10}  {} images, {} unused ({} reclaimable)",
                h(r.images_total()),
                r.images.len(),
                r.unused_images().count(),
                h(unused_img)
            );
            println!(
                "  containers  {:>10}  writable layers of {} containers ({} running)",
                h(r.writable_total()),
                r.containers.len(),
                r.containers.iter().filter(|c| c.state == "running").count()
            );
            println!("  logs        {:>10}  container logs", h(r.logs_total()));
            println!(
                "  volumes     {:>10}  {} volumes, {} unused ({})",
                h(r.volumes_total()),
                r.volumes.len(),
                r.unused_volumes().count(),
                h(unused_vol)
            );
            println!(
                "  build cache {:>10}  ({} reclaimable)",
                h(r.build_cache),
                h(r.build_cache_reclaimable)
            );
            println!("\nOn disk");
            for (p, b) in r.on_disk.iter().take(top) {
                println!("  {:>10}  {p}", h(*b));
            }
            println!("\nImages (by unique size)");
            for i in r.images.iter().take(top) {
                println!(
                    "  {:>10}  {:<48} {}  {}",
                    h(i.unique),
                    i.name,
                    if i.containers == 0 {
                        "UNUSED".to_string()
                    } else {
                        format!("{} container(s)", i.containers)
                    },
                    i.created
                );
            }
            println!("\nContainers (writable layer + log)");
            for c in r.containers.iter().take(top) {
                println!(
                    "  {:>10} + {:>10} log  {:<32} {:<8} {}",
                    h(c.writable),
                    h(c.log_bytes),
                    c.name,
                    c.state,
                    c.project.as_deref().unwrap_or("")
                );
            }
            println!("\nVolumes");
            for v in r.volumes.iter().take(top) {
                println!(
                    "  {:>10}  {:<40} {}",
                    h(v.size),
                    v.name,
                    if v.links == 0 {
                        format!(
                            "UNUSED (remove by hand: {} volume rm NAME)",
                            docker::program(v.runtime)
                        )
                    } else {
                        format!(
                            "{} container(s) {}",
                            v.links,
                            v.project.as_deref().unwrap_or("")
                        )
                    }
                );
            }
            println!("\nBy compose project            images   writable       logs    volumes");
            for (k, v) in r.by_project() {
                println!(
                    "  {:<26} {:>9} {:>10} {:>10} {:>10}",
                    k,
                    h(v[0]),
                    h(v[1]),
                    h(v[2]),
                    h(v[3])
                );
            }
            let mut s: Vec<fix::Suggestion> =
                docker::plan(&r, true, true, sentinel::parse_bytes(&big_log)?)
                    .into_iter()
                    .map(fix::assess)
                    .collect();
            s.extend(
                r.unused_volumes()
                    .filter(|v| v.size >= 1 << 20)
                    .map(|v| fix::delete_volume(&v.name, v.size)),
            );
            fix::offer("Docker", s, &fixes)?;
        }
        Some(Cmd::Biggest {
            path,
            top,
            files,
            folders,
            long,
            min,
            older_than,
            newer_than,
            threads,
            fixes,
        }) => {
            let p = scan_root(&path)?;
            let age = agefilter::AgeFilter::parse(older_than.as_deref(), newer_than.as_deref())
                .map_err(anyhow::Error::msg)?;
            let b = insight::biggest_aged(&p, threads, top, sentinel::parse_bytes(&min)?, age)?;
            let users = insight::users();
            let now = util::now_secs();
            let folder_rows = || -> Vec<(String, u64)> {
                // Folders one and two levels down, biggest first, without a
                // parent repeating its own biggest child.
                walker::largest_at_depth(&b.tree.root, 2, top)
            };
            if json {
                println!("{}", api::biggest_json(&b.tree, &b.files, top));
                return Ok(());
            }
            let width = util::term_width().max(60);
            let st = &b.tree.stats;
            println!(
                "{p}: {} ({}){}",
                human(b.tree.root.total_bytes as i64),
                source_line(b.snapshot_at, st.entries, st.seconds, now),
                if st.errors > 0 {
                    format!(", {} entries unreadable", st.errors)
                } else {
                    String::new()
                }
            );
            if !folders {
                if age.active() {
                    println!("\nBiggest files {} (age = last change)", age.label());
                } else {
                    println!("\nBiggest files");
                }
                if b.files.is_empty() {
                    println!("  none over {min}");
                }
                for f in &b.files {
                    let owner = if long {
                        format!(
                            "{:<10} ",
                            users
                                .get(&f.uid)
                                .cloned()
                                .unwrap_or_else(|| f.uid.to_string())
                        )
                    } else {
                        String::new()
                    };
                    let head = format!(
                        "  {:>10}  {:>5}  {owner}",
                        human(f.bytes as i64),
                        insight::age_text(f.mtime, now)
                    );
                    let room = width.saturating_sub(head.chars().count()).max(20);
                    let what = match (insight::describe(&f.path), long) {
                        (Some(d), false) => d,
                        (Some(d), true) => format!("{d}  {}", f.path),
                        (None, false) => util::shorten_middle(&f.path, room),
                        (None, true) => f.path.clone(),
                    };
                    println!("{head}{what}");
                }
            }
            if !files {
                println!("\nBiggest folders");
                for (f, s) in folder_rows() {
                    println!(
                        "  {:>10}  {}",
                        human(s as i64),
                        util::shorten_middle(&f, width.saturating_sub(14))
                    );
                }
            }
            // From the snapshot already: `dux where` shows what grew between
            // snapshots, without holding a second tree in memory.
            if b.snapshot_at.is_some() {
                println!("\nWhat grew between snapshots: dux where {p}");
            } else if let Ok(Some(prev)) =
                snapshot::load(std::path::Path::new(snapshot::DEFAULT_DIR), &p)
            {
                let ch: Vec<_> = walker::diff(&prev.root, &b.tree.root, 64 << 20)
                    .into_iter()
                    .filter(|c| c.delta() > 0)
                    .take(5)
                    .collect();
                if !ch.is_empty() {
                    println!(
                        "\nGrew since the last snapshot ({} ago)",
                        util::ago(prev.started_at)
                    );
                    for c in ch {
                        println!(
                            "  +{:>9}  {}",
                            human(c.delta()),
                            util::shorten_middle(&c.path, width.saturating_sub(14))
                        );
                    }
                }
            }
            let s: Vec<fix::Suggestion> = b
                .files
                .iter()
                .map(|f| fix::delete_file(&f.path, "One of the biggest files on this disk; dux cannot know whether you still need it.", f.bytes))
                .collect();
            fix::offer("the biggest files", s, &fixes)?;
            if !fixes.fix && fixes.select.is_none() {
                println!("More: -n 30 · --files · --folders · -l (owners, full paths) · --older-than 90d · dux where <folder>");
            }
        }
        Some(Cmd::Dupes {
            path,
            min_size,
            docker,
            no_docker,
            threads,
            readers,
            fixes,
        }) => {
            let root = scan_root(&path)?;
            let o = dupes::Options {
                docker: !no_docker && (docker || root == "/"),
                min_size: sentinel::parse_bytes(&min_size)?,
                root,
                threads,
                readers,
            };
            let progress = std::sync::Arc::new(dupes::Progress::default());
            dupes::show_progress(progress.clone());
            let r = dupes::search(&o, &progress);
            if json {
                println!("{}", dupes::to_json(&r));
                return Ok(());
            }
            dupes::print(&r, fixes.details, util::term_width().max(60));
            fix::offer("duplicates", dupes::suggestions(&r), &fixes)?;
        }
        Some(Cmd::Logs {
            path,
            top,
            min,
            sample,
            long,
            threads,
            remove_rule,
            fixes,
        }) => {
            if let Some(name) = remove_rule {
                return remove_logrotate_rule(&name, json);
            }
            let p = scan_root(&path)?;
            let r = insight::logs(&p, threads, sentinel::parse_bytes(&min)?, sample)?;
            let now = util::now_secs();
            // Which rule rotates each big or growing log (A7 rotation check).
            let rotation = logrotate::check_host(&p, &r.logs);
            if json {
                let mut v = api::logs_json(&r.logs, r.journal_bytes, &[]);
                v["rotation"] = logrotate::json(&rotation);
                println!("{v}");
                return Ok(());
            }
            let h = |b: u64| human(b as i64);
            println!(
                "Logs on {p} ({}, logs of {min} and up)",
                match r.snapshot_at {
                    Some(t) => snapshot_words(t, now),
                    None => format!("walked in {:.1}s", r.walk_seconds),
                }
            );
            // Grouped by owner (spec CLI-5): OS, journal, web server, database,
            // container, pm2, .NET, app (by the systemd service writing it).
            let owners: Vec<(&str, String)> = r
                .logs
                .iter()
                .map(|l| ui::views::log_owner(l, &[]))
                .collect();
            let mut groups: Vec<(&str, u64, usize)> = Vec::new();
            if let Some(j) = r.journal_bytes {
                groups.push(("Journal", j, 0));
            }
            for (l, (cat, _)) in r.logs.iter().zip(&owners) {
                if *cat == "Journal" && r.journal_bytes.is_some() {
                    continue;
                }
                match groups.iter_mut().find(|g| g.0 == *cat) {
                    Some(g) => {
                        g.1 += l.bytes;
                        g.2 += 1;
                    }
                    None => groups.push((cat, l.bytes, 1)),
                }
            }
            groups.sort_by_key(|g| std::cmp::Reverse(g.1));
            for (cat, b, _) in &groups {
                println!("  {:<17} {:>10}", cat, h(*b));
            }
            if r.rotated_total() > 0 {
                println!(
                    "  {:<17} {:>10}  old rotated copies (dux logs --fix)",
                    "(rotated)",
                    h(r.rotated_total())
                );
            }
            println!("\n        size  growth/min   age  owner                 path");
            for (l, (_, owner)) in r.logs.iter().zip(&owners).take(top) {
                let g = l
                    .per_min
                    .map(|g| {
                        if g > 0.0 {
                            format!("+{}", h(g as u64))
                        } else {
                            "-".into()
                        }
                    })
                    .unwrap_or_default();
                let mut note = String::new();
                if l.rotated {
                    note.push_str(" [rotated]");
                }
                if l.protected {
                    note.push_str(" [protected]");
                }
                if long {
                    if let Some(w) = &l.writer {
                        note.push_str(&format!(" [written by {w}]"));
                    }
                }
                let path = if long {
                    l.path.clone()
                } else {
                    util::shorten_middle(&l.path, 60)
                };
                println!(
                    "  {:>10}  {:>10}  {:>4}  {:<20}  {path}{note}",
                    h(l.bytes),
                    g,
                    insight::age_text(l.mtime, now),
                    util::shorten_middle(owner, 20),
                );
            }
            if r.logs.len() > top {
                println!("  ... {} more (-n {})", r.logs.len() - top, r.logs.len());
            }
            println!();
            for line in logrotate::text(&rotation, fixes.details || long) {
                println!("{line}");
            }
            if !long {
                println!("More: -n 50 · -l (full paths, writers) · --min 1M · --details · --fix");
            }
            let mut s: Vec<fix::Suggestion> = Vec::new();
            if let Some(j) = r.journal_bytes.filter(|j| *j > 1 << 30) {
                s.push(fix::assess(cleanup::Item {
                    level: 1,
                    what: format!(
                        "shrink the systemd journal from {} to 1 GiB",
                        human(j as i64)
                    ),
                    action: cleanup::Action::Run {
                        program: "journalctl".into(),
                        args: vec!["--vacuum-size=1G".into()],
                    },
                    frees: j - (1 << 30),
                    provenance: crate::cleanup::Provenance::JournalVacuum,
                }));
            }
            for l in r
                .logs
                .iter()
                .filter(|l| !l.protected && !cleanup::is_binary_log(std::path::Path::new(&l.path)))
            {
                if l.rotated && l.writer.is_none() {
                    let item = cleanup::Item {
                        level: 2,
                        what: format!("remove rotated log {}", l.path),
                        action: cleanup::Action::Remove {
                            path: l.path.clone().into(),
                        },
                        frees: l.bytes,
                        provenance: crate::cleanup::Provenance::RotatedLog,
                    };
                    s.push(fix::suggestion(
                        fix::Safety::Safe,
                        item.what.clone(),
                        "An old rotated copy; the active log is untouched.",
                        "Not needed unless investigating that period.",
                        l.bytes,
                        Some(item),
                        None,
                    ));
                } else if !l.rotated && l.bytes >= 50 << 20 {
                    s.push(fix::assess(cleanup::Item {
                        level: 2,
                        what: format!("truncate {} (keep its last 10 MiB)", l.path),
                        action: cleanup::Action::TailAndTruncate {
                            path: l.path.clone().into(),
                            keep: 10 << 20,
                        },
                        frees: l.bytes.saturating_sub(10 << 20),
                        provenance: crate::cleanup::Provenance::LogTail,
                    }));
                }
            }
            // Protected logs (spec A7.3): only on a disk at 97 % or more, and
            // only by an interactive answer (RISKY is never applied by
            // --select / --apply-*), for protected logs over 250 MB.
            for l in r.logs.iter().filter(|l| {
                l.protected
                    && !l.rotated
                    && l.bytes > 250_000_000
                    && !cleanup::is_binary_log(std::path::Path::new(&l.path))
            }) {
                let Ok(u) = sentinel::statvfs(&l.path) else {
                    continue;
                };
                if u.used_pct() < 97.0 {
                    continue;
                }
                let item = cleanup::Item {
                    level: 2,
                    what: format!(
                        "truncate protected log {} ({}, disk {:.0}% full; keep its last 10 MiB)",
                        l.path,
                        h(l.bytes),
                        u.used_pct()
                    ),
                    action: cleanup::Action::TailAndTruncate {
                        path: l.path.clone().into(),
                        keep: 10 << 20,
                    },
                    frees: l.bytes.saturating_sub(10 << 20),
                    provenance: crate::cleanup::Provenance::Unprovenanced,
                };
                s.push(fix::suggestion(
                    fix::Safety::Risky,
                    item.what.clone(),
                    "A protected log (security, database, mail or kernel): it may be needed for audits or recovery. Offered only because the disk is critically full.",
                    "Older lines are gone; the saved .dux-tail and rotated copies remain.",
                    item.frees,
                    Some(item),
                    None,
                ));
            }
            s.extend(logrotate::suggestions(&rotation, now));
            fix::offer("logs", s, &fixes)?;
        }
        Some(Cmd::Pp {
            path,
            top,
            stale_days,
            threads,
            fixes,
        }) => {
            let p = scan_root(&path)?;
            let (tree, snapshot_at) = match cache::load(&p, util::now_secs()) {
                Some(c) => (c.tree, Some(c.at)),
                None => (
                    walker::walk_with(&p, threads, walker::WalkOptions::default())?.0,
                    None,
                ),
            };
            let projects = insight::projects(&tree);
            let apps = insight::apps(&tree);
            let now = util::now_secs();
            let h = |b: u64| human(b as i64);
            if json {
                println!("{}", api::projects_json(&projects, &apps));
                return Ok(());
            }
            let folders: std::collections::BTreeSet<String> =
                insight::project_groups(&projects).into_iter().collect();
            println!(
                "{p}: {} projects found in {} folders, {}",
                projects.len(),
                folders.len(),
                source_line(snapshot_at, tree.stats.entries, tree.stats.seconds, now)
            );
            println!(
                "\n  {:<22} {:<26} {:>10} {:>10} {:>10} {:>6}  {:<14} path",
                "project", "type", "total", "build-out", "git", "idle", "branch"
            );
            for x in projects.iter().take(top) {
                println!(
                    "  {:<22} {:<26} {:>10} {:>10} {:>10} {:>5}d  {:<14} {}",
                    insight::clean_text(&x.name, 22),
                    insight::clean_text(&x.type_label(), 26),
                    h(x.total),
                    h(x.artifacts),
                    h(x.git),
                    ((now - x.last_activity).max(0) / 86_400),
                    x.branch.as_deref().unwrap_or("-"),
                    x.path
                );
            }
            let reclaim: u64 = projects.iter().map(|x| x.artifacts).sum();
            println!(
                "  build output in all projects: {} (rebuildable)",
                h(reclaim)
            );
            println!("\nApps and data                  size  changed  path");
            for (n, ap, b, t) in apps.iter().take(top) {
                println!(
                    "  {:<24} {:>10} {:>7}  {ap}",
                    n,
                    h(*b),
                    insight::age_text(*t, now)
                );
            }
            if let Ok(r) = docker::collect() {
                println!("\nDocker compose projects       images   writable       logs    volumes");
                for (k, v) in r.by_project() {
                    println!(
                        "  {:<26} {:>9} {:>10} {:>10} {:>10}",
                        k,
                        h(v[0]),
                        h(v[1]),
                        h(v[2]),
                        h(v[3])
                    );
                }
            }
            let bloat = gitbloat::scan(&projects, 40);
            if !bloat.is_empty() {
                println!(
                    "\nGit repositories git gc would shrink    loose  garbage  frees about  path"
                );
                for b in bloat.iter().take(top) {
                    println!(
                        "  {:>7} objects {:>10} {:>8} {:>12}  {}{}",
                        b.stats.count,
                        h(b.stats.size_kib.saturating_mul(1024)),
                        h(b.stats.size_garbage_kib.saturating_mul(1024)),
                        h(b.estimate),
                        b.repo,
                        b.busy
                            .as_deref()
                            .map(|w| format!("  [{w}]"))
                            .unwrap_or_default()
                    );
                }
            }
            let mut s: Vec<fix::Suggestion> = insight::pp_plan(&projects, 0, now)
                .into_iter()
                .map(fix::assess)
                .collect();
            for x in &mut s {
                if !insight::idle_at_least(&x.title, stale_days) {
                    x.title.push_str(" [active project: rebuild needed]");
                }
            }
            s.extend(bloat.iter().map(gitbloat::suggestion));
            fix::offer("projects", s, &fixes)?;
        }
        Some(Cmd::Cleaners { op }) => {
            run_cleaners(op, json)?;
        }
        Some(Cmd::Undo {
            id,
            purge,
            all,
            older_than,
            prepare_service,
        }) => {
            if prepare_service {
                println!("{}", qservice::prepare()?);
            } else {
                quarantine::cli(id, purge, all, older_than, json)?;
            }
        }
        Some(Cmd::Fix {
            mut fixes,
            level,
            stale_days,
            quick,
        }) => {
            if fixes.explain.is_some() {
                return run_fix_explain(&fixes, json);
            }
            // The same list as the dashboard and /api/v1/fixes (as data).
            if json {
                let g = gather::gather("/", 4, None);
                println!("{}", api::fixes_json(&g.fixes));
                return Ok(());
            }
            // `dux fix` is the fix list: always show it.
            fixes.fix = true;
            let before = sentinel::statvfs("/")?;
            // The one Cleanup list (UI, web, --json): only rule-based items
            // (spec A6.18-A6.25). --quick skips the walk.
            let mut s: Vec<fix::Suggestion> = if quick {
                let opts = cleanup::Options {
                    level: 3,
                    used_pct: before.used_pct(),
                    ..cleanup::Options::default()
                };
                cleanup::plan(&opts).into_iter().map(fix::assess).collect()
            } else {
                gather::gather_with("/", 4, None, stale_days).fixes
            };
            if let Some(l) = level {
                // Items carry the cleanup level they belong to; hand-only
                // explanations stay visible at every level.
                s.retain(|x| x.item.as_ref().is_none_or(|i| i.level <= l));
            }
            let freed = fix::offer("everything", s, &fixes)?;
            if freed > 0 {
                let after = sentinel::statvfs("/")?;
                println!(
                    "/ was {:.1}% full, now {:.1}% ({} actually freed)",
                    before.used_pct(),
                    after.used_pct(),
                    human(before.used.saturating_sub(after.used) as i64)
                );
            }
        }
        Some(Cmd::Ui { path }) => {
            ui::run(&scan_root(&path)?)?;
        }
        Some(Cmd::Web {
            path,
            listen,
            token,
            refresh,
        }) => {
            let given = token.or_else(|| std::env::var("DUX_WEB_TOKEN").ok());
            let supplied = given.is_some();
            let token = match given {
                Some(t) => {
                    anyhow::ensure!(
                        t.len() >= 16 && !t.chars().any(char::is_whitespace),
                        "--token needs at least 16 characters (no spaces); leave it out for a random one"
                    );
                    t
                }
                None => web::random_token()?,
            };
            let loopback = listen.starts_with("127.")
                || listen.starts_with("localhost")
                || listen.starts_with("[::1]");
            if !loopback {
                eprintln!("dux web: WARNING listening on {listen}, reachable from other machines; keep the token secret");
            }
            // A random token printed to a service's stdout ends up in the
            // journal. When not on a terminal, write it to a 0600 file and
            // print only the path; the secret is never echoed.
            // A token the caller supplied (--token or DUX_WEB_TOKEN) is
            // already known to them: never echo it or copy it to a file.
            use std::io::IsTerminal;
            if supplied {
                println!("dux web: open http://{listen}/ (use the access token you supplied)");
            } else if std::io::stdout().is_terminal() {
                println!("dux web: open http://{listen}/?token={token}");
            } else if let Some(p) = write_secret_file(&token) {
                println!(
                    "dux web: open http://{listen}/ (access token in {})",
                    p.display()
                );
            } else {
                println!("dux web: open http://{listen}/?token={token}");
            }
            println!("dux web: read-only dashboard; API at /api/v1/..., Prometheus at /metrics (Authorization: Bearer <token>)");
            let srv = web::Server::new(scan_root(&path)?, token, refresh);
            web::serve(srv, &listen)?;
        }
        Some(Cmd::Io {
            interval,
            count,
            top,
        }) => {
            let mut s = live::Sampler::default();
            let _ = s.sample();
            let mut n = 0u32;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(interval.max(1)));
                let l = s.sample();
                n += 1;
                let r = live::rate_text;
                if json {
                    println!("{}", api::io_json(&l, top));
                } else {
                    let (tr, tw) = l
                        .disks
                        .iter()
                        .fold((0.0, 0.0), |a, x| (a.0 + x.read_bps, a.1 + x.write_bps));
                    println!(
                        "Disk I/O over {:.1}s: read {}  write {}",
                        l.seconds,
                        r(tr),
                        r(tw)
                    );
                    for x in &l.disks {
                        println!(
                            "  {:<10} read {:>12}  write {:>12}",
                            x.name,
                            r(x.read_bps),
                            r(x.write_bps)
                        );
                    }
                    println!("\nWho is writing and reading       writes        reads  service / container");
                    for p in l.procs.iter().take(top) {
                        println!(
                            "  {:>7} {:<22} {:>12} {:>12}  {}",
                            p.pid,
                            p.name,
                            r(p.write_bps),
                            r(p.read_bps),
                            p.unit
                        );
                    }
                    println!("\nWriting now      write       growth        size  pid process        file");
                    for x in l.writing.iter().take(top) {
                        let g = if x.growth_bps > 0.0 {
                            format!("+{}", r(x.growth_bps))
                        } else {
                            "-".into()
                        };
                        let who = if x.unit.starts_with("docker:") {
                            format!("  [{}]", x.unit)
                        } else {
                            String::new()
                        };
                        println!(
                            "  {:>13} {:>12} {:>11}  {:>6} {:<14} {}{who}",
                            r(x.write_bps),
                            g,
                            human(x.size as i64),
                            x.pid,
                            x.process,
                            x.path
                        );
                    }
                    println!("\nReading now       read  pid process        file");
                    for x in l.reading.iter().take(top) {
                        println!(
                            "  {:>13}  {:>6} {:<14} {}",
                            r(x.read_bps),
                            x.pid,
                            x.process,
                            x.path
                        );
                    }
                    let mut seen = std::collections::BTreeSet::new();
                    let writers: Vec<i32> = l
                        .writing
                        .iter()
                        .map(|x| x.pid)
                        .filter(|p| seen.insert(*p))
                        .take(3)
                        .collect();
                    for pid in writers {
                        if let Some(d) = live::details(pid) {
                            println!(
                                "\nWriter pid {} {}  (user {}, running {}, {} threads, {} memory)",
                                d.pid,
                                d.name,
                                d.user,
                                insight::age_text(
                                    util::now_secs() - d.running_secs as i64,
                                    util::now_secs()
                                ),
                                d.threads,
                                human(d.rss_bytes as i64)
                            );
                            println!("  command  {}", d.cmdline);
                            println!("  exe      {}   cwd {}", d.exe, d.cwd);
                            println!(
                                "  parent   pid {} {}   service/container {}",
                                d.ppid,
                                d.parent,
                                if d.unit.is_empty() { "-" } else { &d.unit }
                            );
                            println!("  next     {}", live::next_steps(&d));
                        }
                    }
                    println!();
                }
                if count != 0 && n >= count {
                    break;
                }
            }
        }
        Some(Cmd::NotifyTest { config, severity }) => {
            init_alert_logging();
            let cfg = notify::NotifyConfig::load(&config)?;
            let severity = notify::Severity::parse(&severity)
                .context("--severity must be info, warning or critical")?;
            let alert = notify::Alert {
                severity,
                title: "test alert from dux".into(),
                body: format!(
                    "If you can read this, this channel works. Configured: {}",
                    cfg.channels().join(", ")
                ),
                key: "test".into(),
                host: sentinel::hostname(),
            };
            let report = notify::send(&cfg, &alert, true, util::now_secs());
            println!("sent: {}", report.sent.join(", "));
            for (name, err) in &report.failed {
                println!("FAILED {name}: {err}");
            }
            if !report.failed.is_empty() {
                anyhow::bail!("{} channel(s) failed", report.failed.len());
            }
        }
        Some(Cmd::DeletedOpen) => {
            let rows = deleted::deleted_open()?;
            if json {
                println!(
                    "{}",
                    serde_json::Value::Array(
                        rows.iter()
                            .map(|r| serde_json::json!({"pid": r.pid, "process": r.process, "uid": r.uid, "size": r.size, "path": r.path}))
                            .collect()
                    )
                );
                return Ok(());
            }
            if rows.is_empty() {
                println!("no deleted-but-open files found (run as root to see all processes)");
                return Ok(());
            }
            println!(
                "{:<8} {:<16} {:<8} {:<12} PATH",
                "PID", "PROCESS", "UID", "SIZE"
            );
            for r in rows {
                println!(
                    "{:<8} {:<16} {:<8} {:<12} {} (deleted)",
                    r.pid,
                    r.process,
                    r.uid,
                    human(r.size),
                    util::display_path(&r.path)
                );
            }
        }
        Some(Cmd::Auto { op, path, config }) => {
            let (_, s) = notify::NotifyConfig::load_checked(&config)?;
            let dir = s.snapshot_dir.clone();
            let st = auto::State::load(&dir);
            match (op.as_str(), path) {
                ("keep" | "unkeep", Some(p)) => {
                    let p = protect::normalize(&std::path::absolute(&p)?.to_string_lossy());
                    let keep = op == "keep";
                    // Under the state lock, so a cleanup running now sees it
                    // and its own save cannot drop it.
                    auto::State::update(&dir, |st| {
                        if keep {
                            if !st.keep.contains(&p) {
                                st.keep.push(p.clone());
                            }
                            st.announced.remove(&p);
                        } else {
                            st.keep.retain(|k| *k != p);
                        }
                    })?;
                    if keep {
                        println!("automatic cleanup will not delete {p}");
                    } else {
                        println!("{p} may be cleaned automatically again");
                    }
                }
                ("keep" | "unkeep", None) => anyhow::bail!("dux auto {op} PATH"),
                ("allow", _) => println!("{}", auto::apply_dropin(&s.auto)?),
                _ if json => {
                    let a = &s.auto;
                    let now = util::now_secs();
                    let kinds = [
                        auto::Kind::Journal,
                        auto::Kind::CompressLogs,
                        auto::Kind::RotatedLogs,
                        auto::Kind::TruncateLogs,
                        auto::Kind::BuildCaches,
                        auto::Kind::DockerImages,
                        auto::Kind::DockerVolumes,
                    ];
                    println!(
                        "{}",
                        serde_json::json!({
                            "enabled": a.enabled,
                            "start_pct": a.start_pct,
                            "stop_pct": a.stop_pct,
                            "approved": kinds.iter().filter(|k| a.allows(**k)).map(|k| k.label()).collect::<Vec<_>>(),
                            "folders": a.folders,
                            "announced": st.announced.iter().map(|(p, t)| serde_json::json!({"path": p, "at": t, "deletes_in_seconds": (auto::NOTICE_SECS - (now - t)).max(0)})).collect::<Vec<_>>(),
                            "kept": st.keep,
                            "watched": st.watched.keys().collect::<Vec<_>>(),
                        })
                    );
                }
                _ => {
                    let a = &s.auto;
                    if !a.enabled {
                        println!("Automatic cleanup: off (turn it on with dux setup)");
                    } else {
                        let stop = if a.stop_pct > 0.0 {
                            format!(", stops below {:.0}%", a.stop_pct)
                        } else {
                            String::new()
                        };
                        println!("Automatic cleanup: on, starts at {:.0}%{stop}", a.start_pct);
                        let kinds = [
                            auto::Kind::Journal,
                            auto::Kind::CompressLogs,
                            auto::Kind::RotatedLogs,
                            auto::Kind::TruncateLogs,
                            auto::Kind::BuildCaches,
                            auto::Kind::DockerImages,
                            auto::Kind::DockerVolumes,
                        ];
                        let on: Vec<&str> = kinds
                            .iter()
                            .filter(|k| a.allows(**k))
                            .map(|k| k.label())
                            .collect();
                        println!("  approved: {}", on.join(", "));
                        println!("  folders:  {}", a.folders.join(", "));
                    }
                    let now = util::now_secs();
                    for (p, t) in &st.announced {
                        let left = (auto::NOTICE_SECS - (now - t)).max(0);
                        println!(
                            "  announced: {p} (deleted in {}h unless kept: dux auto keep {p})",
                            left / 3600
                        );
                    }
                    for k in &st.keep {
                        println!("  kept: {k}");
                    }
                    for p in st.watched.keys() {
                        println!("  watched after cleanup: {p}");
                    }
                }
            }
        }
        Some(Cmd::Setup {
            config,
            print_example,
        }) => {
            if print_example {
                print!("{}", config::example());
                return Ok(());
            }
            setup::run_terminal(&config)?;
        }
        Some(Cmd::Actions { state }) => {
            let brake = std::path::Path::new(cleanup::KILL_SWITCH);
            match state.as_str() {
                "off" => {
                    if let Some(d) = brake.parent() {
                        std::fs::create_dir_all(d)?;
                    }
                    std::fs::write(
                        brake,
                        "dux actions are turned off; remove with: dux actions on\n",
                    )
                    .with_context(|| format!("creating {} (run as root)", brake.display()))?;
                    println!("dux will refuse every change until `dux actions on`.");
                }
                "on" => match std::fs::remove_file(brake) {
                    Ok(()) => println!("dux changes are allowed again."),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        println!("dux changes were already allowed.")
                    }
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("removing {} (run as root)", brake.display()))
                    }
                },
                _ if json => println!(
                    "{}",
                    serde_json::json!({"actions_allowed": !brake.exists(), "kill_switch": cleanup::KILL_SWITCH})
                ),
                _ => println!(
                    "{}",
                    if brake.exists() {
                        "actions are OFF: dux refuses every change (dux actions on to allow)"
                    } else {
                        "actions are ON: changes are allowed after confirmation"
                    }
                ),
            }
        }
        Some(Cmd::NeverTouch { op, path }) => {
            // The list stores text: refuse a name that is not valid UTF-8
            // rather than protect a different, lossily converted path.
            let text = |p: &std::path::Path| -> Result<String> {
                let abs = std::path::absolute(p)?;
                abs.to_str().map(str::to_string).ok_or_else(|| {
                    anyhow::anyhow!(
                        "{} is not valid UTF-8; the never-touch list cannot store it",
                        abs.display()
                    )
                })
            };
            match (op.as_str(), path) {
                ("add", Some(p)) => {
                    let p = text(&p)?;
                    if protect::add(&p)? {
                        println!("dux will never touch {}", protect::normalize(&p));
                    } else {
                        println!(
                            "{} was already on the never-touch list",
                            protect::normalize(&p)
                        );
                    }
                }
                ("remove", Some(p)) => {
                    let p = text(&p)?;
                    if protect::remove(&p)? {
                        println!(
                            "removed {} from the never-touch list",
                            protect::normalize(&p)
                        );
                    } else {
                        anyhow::bail!(
                            "{} is not on the never-touch list; nothing changed",
                            protect::normalize(&p)
                        );
                    }
                }
                ("list", _) => {
                    let l = protect::policy_from(std::path::Path::new(protect::FILE))?;
                    if json {
                        println!("{}", serde_json::json!({"file": protect::FILE, "paths": l}));
                        return Ok(());
                    }
                    if l.is_empty() {
                        println!("never-touch list ({}) is empty", protect::FILE);
                    }
                    for p in l {
                        println!("{p}");
                    }
                }
                _ => {
                    anyhow::bail!("usage: dux never-touch add|remove PATH, or dux never-touch list")
                }
            }
        }
        None => {
            // Bare `dux` or `dux <path>` opens the 0.7+ terminal UI.
            let root = cli.path.clone().unwrap_or_else(|| PathBuf::from("/"));
            // A word that is neither a folder nor a command (a removed or
            // mistyped command) gets a clear answer, not an empty UI.
            anyhow::ensure!(
                root.is_dir(),
                "{} is not a folder or a dux command; see `dux help`",
                root.display()
            );
            ui::run(&scan_root(&root)?)?;
        }
    }
    Ok(())
}

/// `dux where`: the folder `abs` on filesystem `fs`, from the snapshot of
/// `fs` in `dir` (and what grew since the snapshot before it), as text.
#[cfg(test)]
fn where_report(abs: &str, fs: &str, dir: &Path, top: usize, json: bool) -> Result<String> {
    where_report_used(abs, fs, dir, top, json, None)
}

/// The filesystem a folder is on (longest mount path holding it).
fn storage_mount(p: &str) -> String {
    sentinel::parse_mountinfo(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default())
        .into_iter()
        .map(|m| m.path)
        .filter(|m| m == "/" || p == m || p.starts_with(&format!("{m}/")))
        .max_by_key(|m| m.len())
        .unwrap_or_else(|| "/".into())
}

/// Space the filesystem uses beyond the files in its snapshot (`used`:
/// statvfs now), when it is big enough to explain: 1 GiB and 5 %.
fn where_gap(used: Option<u64>, files: u64) -> Option<u64> {
    let used = used?;
    let gap = used.saturating_sub(files);
    (gap >= (1u64 << 30).max(used / 20)).then_some(gap)
}

/// `where_report`, and when `abs` is the filesystem itself and `used` (its
/// usage now) is well above what its files add up to, why: its snapshots
/// and reserved blocks (or the usual suspects when none is known).
fn where_report_used(
    abs: &str,
    fs: &str,
    dir: &Path,
    top: usize,
    json: bool,
    used: Option<u64>,
) -> Result<String> {
    use std::fmt::Write as _;
    let mut out = String::new();
    macro_rules! outln {
        ($o:expr, $($t:tt)*) => {{
            let _ = writeln!($o, $($t)*);
        }};
    }
    let (abs, fs, dir) = (abs.to_string(), fs.to_string(), dir.to_path_buf());
    let cur_path = snapshot::file_for(&dir, &fs);
    // The previous snapshot first, trimmed to what the diff needs
    // (16 MiB changes), so two full trees are never in memory.
    let prev = snapshot::load_path(&cur_path.with_extension("prev.snap"))
        .ok()
        .flatten()
        .map(|t| (walker::prune(&t.root, 1 << 20), t.started_at));
    let cur = snapshot::load_path(&cur_path)?.with_context(|| {
        format!("no snapshot for {fs} in {} yet; is `dux sentinel` running? (or use `dux biggest {abs}`)", dir.display())
    })?;
    let rel = abs.strip_prefix(fs.trim_end_matches('/')).unwrap_or(&abs);
    let node = if rel.is_empty() || rel == "/" {
        Some(&cur.root)
    } else {
        cur.root.find(rel)
    };
    let node = node.with_context(|| format!("{abs} is not in the snapshot of {fs} (taken {} ago); it may be newer, or on another filesystem", util::ago(cur.started_at)))?;
    let base = abs.trim_end_matches('/');
    let gap = if std::ptr::eq(node, &cur.root) {
        where_gap(used, cur.root.total_bytes)
    } else {
        None
    };
    let inside = |p: &str| base.is_empty() || p == base || p.starts_with(&format!("{base}/"));
    let changes: Vec<walker::Change> = prev
        .as_ref()
        .map(|(root, _)| {
            walker::diff(root, &cur.root, 16 << 20)
                .into_iter()
                .filter(|c| inside(&c.path))
                .collect()
        })
        .unwrap_or_default();
    if json {
        let now = util::now_secs();
        let mut rows: Vec<(String, u64)> = Vec::new();
        for c in &node.children {
            rows.push((format!("{base}/{}", c.name), c.total_bytes));
            for g in &c.children {
                rows.push((format!("{base}/{}/{}", c.name, g.name), g.total_bytes));
            }
        }
        rows.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
        rows.truncate(top);
        outln!(
            out,
            "{}",
            serde_json::json!({
                "path": if base.is_empty() { "/" } else { base },
                "filesystem": fs,
                "bytes": node.total_bytes,
                "entries": node.total_entries,
                "snapshot_at": cur.started_at,
                "snapshot_age_seconds": (now - cur.started_at).max(0),
                "folders": rows.iter().map(|(p, b)| serde_json::json!({"path": p, "bytes": b})).collect::<Vec<_>>(),
                "previous_at": prev.as_ref().map(|(_, t)| *t),
                "changes": changes.iter().take(top).map(|c| serde_json::json!({"path": c.path, "before": c.before, "after": c.after, "delta": c.delta()})).collect::<Vec<_>>(),
                "unaccounted_bytes": gap,
                "unaccounted": gap.map(|_| storage::explain_gap(&fs)),
            })
        );
        return Ok(out);
    }
    outln!(
        out,
        "{abs}: {} in folders, as of {}",
        human(node.total_bytes as i64),
        match util::ago(cur.started_at).as_str() {
            "now" => "just now".to_string(),
            a => format!("{a} ago"),
        }
    );
    let mut rows: Vec<(String, u64)> = Vec::new();
    for c in &node.children {
        rows.push((format!("{base}/{}", c.name), c.total_bytes));
        for g in &c.children {
            rows.push((format!("{base}/{}/{}", c.name, g.name), g.total_bytes));
        }
    }
    rows.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
    let width = util::term_width().max(60);
    for (f, b) in rows.into_iter().take(top) {
        outln!(
            out,
            "{:>12}  {}",
            human(b as i64),
            util::shorten_middle(&f, width.saturating_sub(14))
        );
    }
    if let Some((_, prev_at)) = &prev {
        outln!(
            out,
            "\nChanged since {} ago (previous snapshot)",
            util::ago(*prev_at)
        );
        if changes.is_empty() {
            outln!(out, "  nothing over 16 MiB");
        }
        for c in changes.iter().take(top) {
            let sign = if c.delta() >= 0 { "+" } else { "-" };
            outln!(
                out,
                "{:>12}  {}",
                format!("{sign}{}", util::human_magnitude(c.delta())),
                util::shorten_middle(&c.path, width.saturating_sub(14))
            );
        }
    }
    if let Some(gap) = gap {
        outln!(
            out,
            "\n{} more is used than the files add up to:",
            human(gap as i64)
        );
        let why = storage::explain_gap(&fs);
        if why.is_empty() {
            outln!(
                out,
                "  deleted files still open (dux leaks), or files hidden under another mount"
            );
        }
        for l in why {
            outln!(out, "  {l}");
        }
    }
    Ok(out)
}

/// "from the snapshot of 12 min ago (--fresh walks now)".
fn snapshot_words(at: i64, now: i64) -> String {
    let _ = now;
    match util::ago(at).as_str() {
        "now" => "from the snapshot just taken; --fresh walks now".to_string(),
        a => format!("from the snapshot of {a} ago; --fresh walks now"),
    }
}

/// Where a report's folder sizes come from: the snapshot, or a walk just done.
fn source_line(snapshot_at: Option<i64>, entries: u64, seconds: f64, now: i64) -> String {
    match snapshot_at {
        Some(t) => format!("{} entries, {}", entries, snapshot_words(t, now)),
        None => format!("walked {entries} entries in {seconds:.1}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_commands_parse_with_shared_fix_options() {
        assert!(matches!(
            Cli::try_parse_from(["dux", "docker"]).unwrap().cmd,
            Some(Cmd::Docker { .. })
        ));
        match Cli::try_parse_from(["dux", "pp", "/srv", "--select", "1,3-4"])
            .unwrap()
            .cmd
        {
            Some(Cmd::Pp { fixes, .. }) => assert_eq!(fixes.select.as_deref(), Some("1,3-4")),
            _ => panic!("pp"),
        }
        match Cli::try_parse_from(["dux", "logs", "--apply-safe"])
            .unwrap()
            .cmd
        {
            Some(Cmd::Logs { fixes, .. }) => assert!(fixes.apply_safe && !fixes.apply_all),
            _ => panic!("logs"),
        }
        assert!(matches!(
            Cli::try_parse_from(["dux", "fix", "--apply-all", "--quick"])
                .unwrap()
                .cmd,
            Some(Cmd::Fix { quick: true, .. })
        ));
        assert!(Cli::try_parse_from(["dux", "biggest", "--no-fix"]).is_ok());
        assert!(Cli::try_parse_from(["dux", "biggest", "--fix", "-n", "30", "--files"]).is_ok());
    }

    #[test]
    fn removed_commands_are_gone_and_kept_ones_parse() {
        for gone in [
            "walk",
            "cleanup",
            "scan",
            "top",
            "find",
            "growth",
            "diff",
            "du",
            "metrics",
            "containers",
            "by-owner",
            "by-ext",
            "explain",
            "status",
            "daemon",
            "tunnel",
            "overview",
            "tui",
        ] {
            // Not a subcommand any more: the word is taken as a path, which
            // real_main refuses when no such folder exists.
            assert!(
                Cli::try_parse_from(["dux", gone])
                    .map(|c| c.cmd.is_none())
                    .unwrap_or(true),
                "{gone} must no longer be a command"
            );
        }
        for kept in [
            "leaks",
            "deleted-open",
            "doctor",
            "where",
            "biggest",
            "logs",
            "docker",
            "pp",
            "fix",
            "cleanup",
            "io",
            "walk",
            "sentinel",
            "never-touch",
            "notify-test",
            "ui",
            "web",
        ] {
            assert!(
                Cli::try_parse_from(["dux", kept]).is_ok(),
                "{kept} must parse"
            );
        }
    }

    #[test]
    fn parse_duration_units() {
        assert_eq!(util::parse_duration("90s").unwrap(), 90);
        assert_eq!(util::parse_duration("5m").unwrap(), 300);
        assert_eq!(util::parse_duration("1h").unwrap(), 3600);
        assert_eq!(util::parse_duration("7d").unwrap(), 604800);
        assert!(util::parse_duration("12x").is_err());
    }

    #[test]
    fn cleaners_and_explain_cli_parsing_and_conflicts() {
        assert!(Cli::try_parse_from(["dux", "cleaners", "list"]).is_ok());
        assert!(Cli::try_parse_from(["dux", "--json", "cleaners", "validate"]).is_ok());
        assert!(Cli::try_parse_from([
            "dux",
            "cleaners",
            "apply",
            "builtin.cargo-downloads",
            "--yes"
        ])
        .is_ok());
        let ok = Cli::try_parse_from([
            "dux",
            "fix",
            "--explain",
            "builtin.cargo-downloads",
            "--details",
            "--offset",
            "10",
            "--limit",
            "50",
        ]);
        assert!(ok.is_ok(), "{:?}", ok.err());

        for bad in [
            vec!["dux", "fix", "--explain", "x", "--apply-safe"],
            vec!["dux", "fix", "--explain", "x", "--apply-all"],
            vec!["dux", "fix", "--explain", "x", "--fix"],
            vec!["dux", "fix", "--explain", "x", "--select", "1"],
            vec!["dux", "fix", "--explain", "x", "--dry-run"],
            vec!["dux", "fix", "--offset", "10"],
            vec!["dux", "fix", "--limit", "10"],
            vec!["dux", "fix", "--explain", "x", "--limit", "0"],
            vec!["dux", "fix", "--explain", "x", "--limit", "1001"],
        ] {
            assert!(
                Cli::try_parse_from(bad.clone()).is_err(),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn cleaners_list_all_flag_parses_and_defaults_false() {
        match Cli::try_parse_from(["dux", "cleaners", "list"]) {
            Ok(Cli {
                cmd:
                    Some(Cmd::Cleaners {
                        op: CleanersOp::List { all },
                    }),
                ..
            }) => assert!(!all),
            _ => panic!("expected cleaners list"),
        }
        match Cli::try_parse_from(["dux", "cleaners", "list", "--all"]) {
            Ok(Cli {
                cmd:
                    Some(Cmd::Cleaners {
                        op: CleanersOp::List { all },
                    }),
                ..
            }) => assert!(all),
            _ => panic!("expected cleaners list --all"),
        }
    }

    #[test]
    fn cleaners_apply_confirmation_flags_conflict_cleanly() {
        assert!(Cli::try_parse_from(["dux", "cleaners", "apply", "local.a", "--yes"]).is_ok());
        assert!(Cli::try_parse_from([
            "dux",
            "cleaners",
            "apply",
            "local.a",
            "--confirm",
            "/var/cache/x"
        ])
        .is_ok());
        assert!(
            Cli::try_parse_from(["dux", "cleaners", "apply", "local.a", "--interactive"]).is_ok()
        );
        for args in [
            vec![
                "dux",
                "cleaners",
                "apply",
                "local.a",
                "--yes",
                "--confirm",
                "/x",
            ],
            vec![
                "dux",
                "cleaners",
                "apply",
                "local.a",
                "--yes",
                "--interactive",
            ],
            vec![
                "dux",
                "cleaners",
                "apply",
                "local.a",
                "--confirm",
                "/x",
                "--interactive",
            ],
        ] {
            let err = Cli::try_parse_from(args)
                .err()
                .expect("expected clap conflict error");
            assert_eq!(err.exit_code(), 2, "clap conflict exits 2");
        }
    }

    // Scan a temp tree and assert: sparse files count 0 blocks, disk usage uses
    // blocks, path scoping isolates subtrees, hardlinks don't double-count.

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dux-main-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn exit_codes_follow_out_7() {
        assert_eq!(exit_code(&anyhow::anyhow!("plain failure")), 1);
        let refused = anyhow::Error::new(util::Refused("never-touch".into()));
        assert_eq!(exit_code(&refused), 3);
        assert_eq!(exit_code(&refused.context("while cleaning")), 3);
        let usage = Cli::try_parse_from(["dux", "--no-such-flag"])
            .err()
            .unwrap();
        assert_eq!(usage.exit_code(), 2);
    }

    #[test]
    fn scan_roots_are_canonical_folders() {
        let d = tmpdir("scanroot");
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        std::fs::write(d.join("f"), b"x").unwrap();
        std::os::unix::fs::symlink(d.join("a"), d.join("l")).unwrap();
        let canon = std::fs::canonicalize(d.join("a")).unwrap();
        let canon = canon.to_str().unwrap();
        assert_eq!(scan_root(&d.join("a/")).unwrap(), canon);
        assert_eq!(scan_root(&d.join("a/b/..")).unwrap(), canon);
        assert_eq!(scan_root(&d.join("l")).unwrap(), canon);
        let e = scan_root(&d.join("missing")).unwrap_err().to_string();
        assert!(e.contains("cannot open"), "{e}");
        let e = scan_root(&d.join("f")).unwrap_err().to_string();
        assert!(e.contains("not a folder"), "{e}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn analyze_fails_only_when_the_walk_failed() {
        let o = api::AnalyzeOpts {
            folders: 10,
            inode_folders: 10,
            files: 10,
        };
        // No tree: the document is still produced, the command fails.
        let g = gather::Gathered {
            errors: vec![
                "walk /x: no such folder".into(),
                "docker: not installed".into(),
            ],
            ..gather::Gathered::default()
        };
        let (doc, res) = analyze_output(&g, "/x", &o);
        let v: serde_json::Value = serde_json::from_str(&doc).unwrap();
        assert_eq!(v["schema"], "dux.analyze/1");
        assert!(res.unwrap_err().to_string().contains("walk /x"));
        let g = gather::Gathered::default();
        assert!(analyze_output(&g, "/y", &o)
            .1
            .unwrap_err()
            .to_string()
            .contains("walk /y: failed"));
        // A tree with only advisory Docker errors succeeds.
        let d = tmpdir("analyze");
        std::fs::write(d.join("f"), vec![1u8; 5000]).unwrap();
        let g = gather::Gathered {
            tree: Some(walker::walk(d.to_str().unwrap(), 1).unwrap()),
            errors: vec!["docker: not installed".into()],
            ..gather::Gathered::default()
        };
        let (doc, res) = analyze_output(&g, d.to_str().unwrap(), &o);
        assert!(res.is_ok());
        assert!(doc.contains("docker: not installed"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn where_reports_a_folder_from_its_filesystem_snapshot() {
        let d = tmpdir("where");
        let fsroot = d.join("fs");
        std::fs::create_dir_all(fsroot.join("srv/app/data")).unwrap();
        std::fs::create_dir_all(fsroot.join("var")).unwrap();
        std::fs::write(fsroot.join("srv/app/data/blob"), vec![1u8; 300_000]).unwrap();
        std::fs::write(fsroot.join("var/x"), vec![1u8; 100_000]).unwrap();
        let fs = std::fs::canonicalize(&fsroot).unwrap();
        let fs = fs.to_str().unwrap();
        let snaps = d.join("snaps");
        let e = where_report(fs, fs, &snaps, 10, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("no snapshot for"), "{e}");
        // An older, smaller snapshot first: what grew is listed.
        let mut t = walker::walk(fs, 2).unwrap();
        t.started_at -= 3600;
        snapshot::save_full(&snaps, &t, &[]).unwrap();
        let cur = snapshot::file_for(&snaps, fs);
        std::fs::rename(&cur, cur.with_extension("prev.snap")).unwrap();
        std::fs::write(fsroot.join("srv/app/data/big"), vec![1u8; 20 << 20]).unwrap();
        snapshot::save_full(&snaps, &walker::walk(fs, 2).unwrap(), &[]).unwrap();
        let text = where_report(fs, fs, &snaps, 10, false).unwrap();
        assert!(text.contains("in folders, as of just now"), "{text}");
        assert!(text.contains("/srv/app"), "{text}");
        assert!(text.contains("Changed since"), "{text}");
        assert!(text.contains("+20"), "{text}");
        let sub = format!("{fs}/srv");
        let j: serde_json::Value =
            serde_json::from_str(&where_report(&sub, fs, &snaps, 1, true).unwrap()).unwrap();
        assert_eq!(j["path"], sub.as_str());
        assert_eq!(j["filesystem"], fs);
        assert_eq!(j["folders"].as_array().unwrap().len(), 1);
        assert_eq!(j["folders"][0]["path"], format!("{fs}/srv/app"));
        assert!(j["changes"][0]["delta"].as_i64().unwrap() >= 20 << 20);
        let e = where_report(&format!("{fs}/nope"), fs, &snaps, 5, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("is not in the snapshot"), "{e}");
        // Without a previous snapshot: no change section.
        std::fs::remove_file(cur.with_extension("prev.snap")).unwrap();
        let text = where_report(fs, fs, &snaps, 10, false).unwrap();
        assert!(!text.contains("Changed since"), "{text}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn report_source_lines() {
        let now = util::now_secs();
        assert!(source_line(None, 12, 1.5, now).contains("walked 12 entries in 1.5s"));
        assert!(source_line(Some(now), 12, 0.0, now).contains("snapshot just taken"));
        assert!(snapshot_words(now - 7200, now).contains("ago; --fresh walks now"));
        assert_eq!(clean_text("a\nb"), "a\\nb");
        assert_eq!(
            opt_bytes_text(&serde_json::json!(2048)),
            format!("2048 ({})", util::human(2048))
        );
        assert_eq!(opt_bytes_text(&serde_json::Value::Null), "unknown");
    }
}
