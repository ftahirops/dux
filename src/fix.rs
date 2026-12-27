//! Guided fixes shared by `dux doctor`, `docker`, `logs`, `pp`, `biggest`
//! and `fix`: every suggestion is rated SAFE, CAUTION or RISKY, explained,
//! sized, and picked from one numbered list.
//!
//! On a terminal the user types `1,3,5-7`, `safe`, `all`, `truncate`,
//! `remove`, `clean` or nothing. RISKY items can only be picked by number and
//! need `delete` typed to confirm. Scripts use `--select`, `--apply-safe` or
//! `--apply-all`. Nothing runs without a confirmation or one of those flags.

use crate::cleanup::{Action, Item};
use std::io::{BufRead, IsTerminal, Write};

/// Fixes smaller than this are listed only with --details.
const SMALL: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Safety {
    /// Rebuilds itself or is an old copy: no real data is lost.
    Safe,
    /// Recoverable, but costs a re-download, a rebuild or old log lines.
    Caution,
    /// Can lose data or break something: only by number, with `delete` typed.
    Risky,
}

impl Safety {
    pub fn label(self) -> &'static str {
        match self {
            Safety::Safe => "SAFE",
            Safety::Caution => "CAUTION",
            Safety::Risky => "RISKY",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Suggestion {
    pub safety: Safety,
    pub title: String,
    pub why: String,
    pub undo: String,
    pub frees: u64,
    /// What dux runs if picked; None means "do this by hand" (`manual`).
    pub item: Option<Item>,
    pub manual: Option<String>,
    /// The Cleanup category it is summed and folded under.
    pub category: Option<&'static str>,
}

impl Suggestion {
    pub fn with_category(mut self, c: &'static str) -> Suggestion {
        self.category = Some(c);
        self
    }
}

/// Command-line choices shared by every command that offers fixes.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct FixArgs {
    /// Show the cleanup suggestions and pick which to apply
    #[arg(long)]
    pub fix: bool,
    /// Apply these numbers from the fix list without asking, e.g. 1,3,5-7
    #[arg(long, value_name = "LIST")]
    pub select: Option<String>,
    /// Apply every SAFE fix without asking
    #[arg(long)]
    pub apply_safe: bool,
    /// Apply every SAFE and CAUTION fix without asking
    #[arg(long)]
    pub apply_all: bool,
    /// Check the picked fixes without changing anything: every safety check
    /// runs, commands with a dry-run of their own use it (go clean -n)
    #[arg(long)]
    pub dry_run: bool,
    /// List the fixes but never ask or apply
    #[arg(long, hide = true)]
    pub no_fix: bool,
    /// Show why and how to undo each fix, and the items under 1 MiB
    #[arg(long)]
    pub details: bool,
    /// Delete at once instead of moving CAUTION and RISKY items to the
    /// quarantine (frees space now; no dux undo)
    #[arg(long)]
    pub no_quarantine: bool,
    /// Read-only explanation of a cleaner plan by ID (never applies anything)
    #[arg(
        long,
        value_name = "ID",
        conflicts_with_all = ["fix", "select", "apply_safe", "apply_all", "dry_run"]
    )]
    pub explain: Option<String>,
    /// Details pagination offset (requires --explain)
    #[arg(long, requires = "explain")]
    pub offset: Option<u64>,
    /// Details page size 1-1000, default 100 (requires --explain)
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=1000), requires = "explain")]
    pub limit: Option<u64>,
}

pub fn suggestion(
    safety: Safety,
    title: String,
    why: &str,
    undo: &str,
    frees: u64,
    item: Option<Item>,
    manual: Option<String>,
) -> Suggestion {
    Suggestion {
        safety,
        title,
        why: why.into(),
        undo: undo.into(),
        frees,
        item,
        manual,
        category: None,
    }
}

/// A RISKY finding that must be handled by hand.
pub fn risky(title: String, why: &str, manual: String, frees: u64) -> Suggestion {
    suggestion(
        Safety::Risky,
        title,
        why,
        "May not be possible.",
        frees,
        None,
        Some(manual),
    )
}

/// A RISKY one-file deletion the user can pick by number.
pub fn delete_file(path: &str, why: &str, frees: u64) -> Suggestion {
    let item = Item {
        level: 4,
        what: format!("delete {path}"),
        action: Action::Remove { path: path.into() },
        frees,
        provenance: crate::cleanup::Provenance::Unprovenanced,
    };
    suggestion(
        Safety::Risky,
        format!("delete {path}"),
        why,
        "Only from your own backup.",
        frees,
        Some(item),
        None,
    )
}

/// A RISKY Docker volume removal the user can pick by number.
pub fn delete_volume(name: &str, frees: u64) -> Suggestion {
    let item = Item {
        level: 4,
        what: format!("delete unused Docker volume {name}"),
        action: Action::Run {
            program: "docker".into(),
            args: vec!["volume".into(), "rm".into(), name.into()],
        },
        frees,
        provenance: crate::cleanup::Provenance::Unprovenanced,
    };
    suggestion(
        Safety::Risky,
        format!("delete unused Docker volume {name}"),
        "No container uses it now, but it may hold a database or uploads.",
        "Only from your own backup.",
        frees,
        Some(item),
        None,
    )
}

/// Rate and explain a planned cleanup action from `cleanup`/`docker`/`pp`.
pub fn assess(item: Item) -> Suggestion {
    let (safety, why, undo) = match &item.action {
        Action::Run { program, args } => {
            let a = args.join(" ");
            // Podman takes the same subcommands and carries the same risks.
            let program = if program == "podman" { "docker".to_string() } else { program.clone() };
            match (program.as_str(), a.as_str()) {
                ("journalctl", _) => (Safety::Safe, "Deletes the oldest journal entries beyond the size budget; recent logs stay.", "Not needed: old journal entries are history only."),
                ("apt-get", _) | ("dnf", _) => (Safety::Safe, "Deletes downloaded package files that are already installed.", "Downloaded again automatically when needed."),
                ("systemd-tmpfiles", _) => (Safety::Safe, "Removes temporary files older than the system's age rules; files in use are skipped.", "Not needed: they are temporary."),
                ("docker", a) if a.starts_with("builder prune") => (Safety::Safe, "Removes Docker build cache unused for 7 days.", "Rebuilt on the next docker build (slower once)."),
                ("docker", "image prune -f") => (Safety::Safe, "Removes untagged images no container uses.", "Not needed: nothing runs from them."),
                ("docker", a) if a.starts_with("image prune -a") => (Safety::Caution, "Removes images no container uses that arrived on this host 30+ days ago.", "docker pull downloads them again (needs registry access)."),
                ("docker", a) if a.starts_with("rm ") => (Safety::Risky, "Removes a stopped container and the files written inside it (not its volumes); its writable layer may hold the only copy of data.", "Recreate it with docker run or compose up; files written inside it are gone."),
                ("docker", a) if a.starts_with("image rm") => (Safety::Caution, "Removes an image no container uses.", "docker pull downloads it again (needs registry access)."),
                ("docker", a) if a.starts_with("container prune") => (Safety::Risky, "Removes stopped containers older than 7 days and files written inside them.", "Recreate with docker run / compose up; their internal files are gone."),
                ("docker", a) if a.starts_with("volume rm") => (Safety::Risky, "Deletes a Docker volume no container uses. It may hold a database or uploads.", "Only from your own backup."),
                ("logrotate", _) => (Safety::Caution, "Forces the logrotate rotation of this log's config now: every log in that config is rotated and archives beyond its `rotate N` are deleted. Configs that also list security logs are never forced.", "Rotated copies stay as .1/.gz files until their normal expiry."),
                _ => (Safety::Caution, "Runs a cleanup command.", "Depends on the command."),
            }
        }
        Action::Remove { path } => {
            let p = path.to_string_lossy();
            if p.contains("/crash") || p.contains("coredump") {
                (Safety::Safe, "Deletes an old crash dump; the newest 5 are kept.", "Not needed unless debugging that crash.")
            } else {
                (Safety::Safe, "Deletes an old rotated copy of a log; the newest 3 are kept.", "Not needed unless investigating that period.")
            }
        }
        Action::TailAndTruncate { .. } => (Safety::Caution, "Empties a big active log in place; its last 10 MiB are saved as .dux-tail and the app keeps writing.", "Older lines are gone; the saved tail and rotated copies remain."),
        Action::RemoveTree { .. } => (Safety::Caution, "Deletes build output (node_modules, target, .venv...). Source code and git history are untouched.", "Rebuild with the project's tools: npm install, cargo build..."),
        Action::RemoveFiles { .. } => (Safety::Caution, "Deletes only the selected single-link cache files; other files in the folder stay.", "Downloaded again or rebuilt by the tool when needed."),
        Action::RemovePicked { .. } => (Safety::Risky, "Deletes a file or folder you picked by hand in Disk usage; dux knows nothing about what it holds.", "Only from your own backup."),
        Action::RemoveDuplicate { dup, .. } => match &**dup {
            crate::dupes::Removal::File { .. } => (Safety::Risky, "Deletes one copy of a file that has an identical copy elsewhere; just before, the copy that stays is read again and must still have the same content. Programs that use this path lose it.", "Copy the file that stays back to this path."),
            crate::dupes::Removal::Tag { .. } => (Safety::Risky, "Removes one tag of a Docker image that keeps other tags; the image itself stays. Anything that pulls or runs this name must use another tag.", "docker tag <image> <repo:tag> adds it back."),
        },
        Action::Log(op) => op.rating(),
    };
    Suggestion {
        safety,
        title: item.what.clone(),
        why: why.into(),
        undo: undo.into(),
        frees: item.frees,
        item: Some(item),
        manual: None,
        category: None,
    }
}

/// Parse "1,3,5-7" into 0-based indexes below `n`.
pub fn parse_numbers(s: &str, n: usize) -> Result<Vec<usize>, String> {
    let mut out = Vec::new();
    for part in s.split([',', ' ']).map(str::trim).filter(|p| !p.is_empty()) {
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a.trim(), b.trim()),
            None => (part, part),
        };
        let a: usize = a.parse().map_err(|_| format!("not a number: {part}"))?;
        let b: usize = b.parse().map_err(|_| format!("not a number: {part}"))?;
        if a == 0 || b < a || b > n {
            return Err(format!("{part} is outside 1-{n}"));
        }
        out.extend((a - 1)..b);
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// Which suggestions a typed choice picks.
pub fn choose(word: &str, s: &[Suggestion]) -> Result<Vec<usize>, String> {
    let applicable = |i: usize| s[i].item.is_some();
    // A selective file batch (a migrated cleaner plan) is picked by number
    // only, never swept up by a word or --apply-safe / --apply-all.
    let selective = |x: &Suggestion| {
        matches!(
            x.item.as_ref().map(|i| &i.action),
            Some(Action::RemoveFiles { .. })
        )
    };
    let by = |f: &dyn Fn(&Suggestion) -> bool| {
        (0..s.len())
            .filter(|&i| {
                applicable(i) && s[i].safety != Safety::Risky && !selective(&s[i]) && f(&s[i])
            })
            .collect()
    };
    Ok(match word.trim().to_ascii_lowercase().as_str() {
        "" | "q" | "quit" | "n" | "no" => Vec::new(),
        "safe" | "s" => by(&|x| x.safety == Safety::Safe),
        "all" | "a" => by(&|_| true),
        "truncate" | "t" => by(&|x| {
            matches!(
                x.item.as_ref().map(|i| &i.action),
                Some(Action::TailAndTruncate { .. })
            )
        }),
        "remove" | "r" => by(&|x| {
            matches!(
                x.item.as_ref().map(|i| &i.action),
                Some(Action::Remove { .. } | Action::RemoveTree { .. })
            )
        }),
        "clean" | "c" => {
            by(&|x| matches!(x.item.as_ref().map(|i| &i.action), Some(Action::Run { .. })))
        }
        other => {
            let picked = parse_numbers(other, s.len())?;
            if let Some(&i) = picked.iter().find(|&&i| !applicable(i)) {
                return Err(format!(
                    "{} must be done by hand: {}",
                    i + 1,
                    s[i].manual.clone().unwrap_or_default()
                ));
            }
            picked
        }
    })
}

fn read_line(prompt: &str) -> String {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    line.trim().to_string()
}

/// The path a suggestion would change, if any. For a selective file batch
/// this is the deepest folder holding every file (`cleanup::targets` lists
/// each file).
pub fn target_path(s: &Suggestion) -> Option<String> {
    match &s.item.as_ref()?.action {
        Action::Remove { path }
        | Action::TailAndTruncate { path, .. }
        | Action::RemoveTree { path }
        | Action::RemovePicked { path, .. }
        | Action::RemoveDuplicate { path, .. } => Some(path.to_string_lossy().into_owned()),
        Action::RemoveFiles { paths } => {
            let mut it = paths.iter().filter_map(|f| f.path.parent());
            let mut common = it.next()?.to_path_buf();
            for d in it {
                while !d.starts_with(&common) {
                    common = common.parent()?.to_path_buf();
                }
            }
            Some(common.to_string_lossy().into_owned())
        }
        Action::Run { .. } => None,
        Action::Log(op) => Some(op.path().to_string_lossy().into_owned()),
    }
}

/// Every path a suggestion touches: the target, or each file of a
/// selective batch (not just their common folder).
pub fn target_paths(s: &Suggestion) -> Vec<String> {
    match s.item.as_ref().map(|i| &i.action) {
        Some(Action::RemoveFiles { paths }) => paths
            .iter()
            .map(|f| f.path.to_string_lossy().into_owned())
            .collect(),
        _ => target_path(s).into_iter().collect(),
    }
}

/// Is any path the suggestion touches on the never-touch list?
pub fn never_touch(s: &Suggestion, list: &[String]) -> bool {
    target_paths(s)
        .iter()
        .any(|p| crate::protect::covered(list, p))
}

fn blocked(x: &Suggestion) -> bool {
    x.item
        .as_ref()
        .is_some_and(|i| crate::cleanup::allowed(i).is_err())
}

/// Drop suggestions the never-touch list forbids (same rules as apply time:
/// real locations, parents of listed paths, command scopes; an unreadable
/// list blocks everything). Returns how many were dropped.
/// Keep forbidden suggestions in the list but make them unselectable, so
/// the numbers a user saw in a preview still name the same fixes.
fn mark_protected(s: &mut [Suggestion]) -> usize {
    let mut n = 0;
    for x in s.iter_mut().filter(|x| blocked(x)) {
        x.item = None;
        x.title = format!("[never touch] {}", x.title);
        x.manual = Some(format!(
            "on (or containing a path on) the never-touch list {}; dux will not do this",
            crate::protect::FILE
        ));
        n += 1;
    }
    n
}

/// Print the numbered fix list, then apply what the user picks.
/// Returns bytes the applied actions were expected to free.
pub fn offer(title: &str, mut s: Vec<Suggestion>, args: &FixArgs) -> anyhow::Result<u64> {
    let h = |b: u64| crate::util::human(b as i64);
    if s.is_empty() {
        println!("\nFixes: nothing to suggest for {title}.");
        return Ok(0);
    }
    // Reports stay short: the fix list appears only when asked for.
    let asked =
        args.fix || args.select.is_some() || args.apply_safe || args.apply_all || args.dry_run;
    if !asked {
        if !args.no_fix {
            let total: u64 = s.iter().filter(|x| x.item.is_some()).map(|x| x.frees).sum();
            println!(
                "\nCleanup: {} suggestions could free up to {}. Review them with --fix.",
                s.len(),
                crate::util::human(total as i64)
            );
        }
        return Ok(0);
    }
    // Short by default: items under 1 MiB are left out (and cannot be
    // picked) unless --details is given.
    let mut small = (0usize, 0u64);
    if !args.details {
        s.retain(|x| {
            // Rotation findings free nothing now but are listed anyway.
            let keep = x.frees >= SMALL
                || x.title.starts_with("[never touch]")
                || x.category == Some(crate::logrotate::CATEGORY);
            if !keep {
                small.0 += 1;
                small.1 += x.frees;
            }
            keep
        });
        if s.is_empty() {
            println!(
                "\nFixes: only {} small items ({}) for {title}; --details shows them.",
                small.0,
                h(small.1)
            );
            return Ok(0);
        }
    }
    // By category (biggest category first), then biggest first (spec A6.25).
    let mut cat_total: std::collections::HashMap<&str, u64> = Default::default();
    for x in &s {
        *cat_total.entry(group(x)).or_default() += x.frees;
    }
    s.sort_by(|a, b| {
        let (ga, gb) = (group(a), group(b));
        cat_total
            .get(gb)
            .copied()
            .unwrap_or(0)
            .cmp(&cat_total.get(ga).copied().unwrap_or(0))
            .then(ga.cmp(gb))
            .then(b.frees.cmp(&a.frees))
    });
    // An unreadable never-touch list (a normal user, or a damaged file)
    // blocks every change; say that instead of calling everything protected.
    let unreadable = crate::protect::policy_from(std::path::Path::new(crate::protect::FILE)).err();
    if let Some(e) = &unreadable {
        println!("\nNote: {e:#}. Fixes are shown, but none can be applied until the list can be read (run as root).");
    }
    let skipped = if unreadable.is_some() {
        0
    } else {
        mark_protected(&mut s)
    };
    if skipped > 0 {
        println!(
            "\n({skipped} suggestions are on the never-touch list {} and cannot be picked)",
            crate::protect::FILE
        );
    }
    if skipped == s.len() {
        println!("\nFixes: every suggestion for {title} is on the never-touch list.");
        return Ok(0);
    }
    let mut t = [0u64; 3];
    for x in s.iter().filter(|x| !x.title.starts_with("[never touch]")) {
        t[x.safety as usize] += x.frees;
    }
    println!(
        "\nFixes for {title}: SAFE {}, CAUTION {}, RISKY {}",
        h(t[0]),
        h(t[1]),
        h(t[2])
    );
    let c = crate::util::Colors::detect();
    let mut last_group = "";
    for (i, x) in s.iter().enumerate() {
        if group(x) != last_group {
            last_group = group(x);
            println!(
                "\n  {}{last_group}{} ({})",
                c.bold,
                c.reset,
                h(cat_total.get(last_group).copied().unwrap_or(0))
            );
            // One explanation for the whole category when its items share it.
            let mut same = s.iter().filter(|y| group(y) == last_group);
            let first = same.next().unwrap_or(x);
            if !args.details && same.all(|y| y.why == first.why) {
                println!(
                    "       {}{}  Undo: {}{}",
                    c.dim, first.why, first.undo, c.reset
                );
            }
        }
        let col = match x.safety {
            Safety::Safe => c.green,
            Safety::Caution => c.yellow,
            Safety::Risky => c.red,
        };
        println!(
            "  {:>3}. {col}{:<7}{} {:>10}  {}",
            i + 1,
            x.safety.label(),
            c.reset,
            h(x.frees),
            x.title
        );
        if args.details {
            println!("                          {}  Undo: {}", x.why, x.undo);
        } else if x.safety == Safety::Risky {
            println!("                          {}!! {}{}", c.red, x.why, c.reset);
        }
        if x.item.is_none() {
            if let Some(m) = &x.manual {
                println!("                          by hand: {m}");
            }
        }
        // A rule dux would write is shown in full before anything is applied.
        if let Some(p) = x
            .item
            .as_ref()
            .and_then(|i| crate::logops::preview(&i.action))
        {
            for l in p.lines() {
                println!("                          | {l}");
            }
        }
    }
    if small.0 > 0 {
        println!(
            "\n  {}+{} small items ({}) not shown; --details lists them with why and undo.{}",
            c.dim,
            small.0,
            h(small.1),
            c.reset
        );
    } else if !args.details {
        println!(
            "\n  {}--details shows why and undo for each item.{}",
            c.dim, c.reset
        );
    }
    let picked: Vec<usize> = if let Some(list) = &args.select {
        choose(list, &s).map_err(|e| anyhow::anyhow!(e))?
    } else if args.apply_all {
        choose("all", &s).map_err(|e| anyhow::anyhow!(e))?
    } else if args.apply_safe {
        choose("safe", &s).map_err(|e| anyhow::anyhow!(e))?
    } else if args.dry_run && !std::io::stdin().is_terminal() {
        choose("all", &s).map_err(|e| anyhow::anyhow!(e))?
    } else if args.no_fix || !std::io::stdin().is_terminal() {
        println!("\nPick fixes with --select 1,3 | --apply-safe | --apply-all (or run on a terminal to choose).");
        return Ok(0);
    } else {
        loop {
            let w = read_line("\nChoose: numbers (1,3,5-7) | safe | all | truncate | remove | clean | Enter = nothing: ");
            match choose(&w, &s) {
                Ok(p) => break p,
                Err(e) => println!("  {e}"),
            }
        }
    };
    if picked.is_empty() {
        println!("Nothing applied.");
        return Ok(0);
    }
    if args.dry_run {
        println!("\nDry run: nothing is changed.");
        let (mut ok, mut no) = (0, 0);
        for &i in &picked {
            let Some(item) = &s[i].item else { continue };
            match crate::cleanup::check(item) {
                Ok(what) => {
                    ok += 1;
                    println!(
                        "  OK      {:>10}  {}\n                      {what}",
                        h(s[i].frees),
                        s[i].title
                    );
                }
                Err(e) => {
                    no += 1;
                    println!("  REFUSED {:>10}  {}: {e:#}", h(s[i].frees), s[i].title);
                }
            }
        }
        println!("\n{ok} would run, {no} would be refused.");
        return Ok(0);
    }
    let risky: Vec<usize> = picked
        .iter()
        .copied()
        .filter(|&i| s[i].safety == Safety::Risky)
        .collect();
    let interactive = args.select.is_none() && !args.apply_all && !args.apply_safe;
    let mut picked = picked;
    if !risky.is_empty() {
        anyhow::ensure!(
            interactive,
            "RISKY items need an interactive `delete` confirmation; leave them out of --select"
        );
        println!("\nRISKY items picked; these can lose data that cannot be recovered:");
        for &i in &risky {
            println!("  {}. {}", i + 1, s[i].title);
            println!("     !! {}", s[i].why);
            println!("     Undo: {}", s[i].undo);
        }
        if read_line("Type delete to include them: ") != "delete" {
            picked.retain(|&i| s[i].safety != Safety::Risky);
            println!("RISKY items left out.");
        }
    }
    let total: u64 = picked.iter().map(|&i| s[i].frees).sum();
    // Say what goes to the quarantine (dux undo) and what is deleted now.
    let rated: Vec<(Item, Safety)> = picked
        .iter()
        .filter_map(|&i| s[i].item.clone().map(|it| (it, s[i].safety)))
        .collect();
    let mut no_quarantine = args.no_quarantine;
    let qnote = crate::quarantine::note(&rated, no_quarantine);
    let qlines = qnote.lines(if interactive {
        "Answer p"
    } else {
        "--no-quarantine"
    });
    if !qlines.is_empty() {
        println!();
        for l in &qlines {
            println!("  {l}");
        }
    }
    if interactive {
        let ask = if qnote.quarantined > 0 {
            format!(
                "Apply {} fixes, freeing about {}? [y/N, p = delete permanently, no quarantine] ",
                picked.len(),
                h(total)
            )
        } else {
            format!(
                "Apply {} fixes, freeing about {}? [y/N] ",
                picked.len(),
                h(total)
            )
        };
        match read_line(&ask).to_ascii_lowercase().as_str() {
            "y" => {}
            "p" if qnote.quarantined > 0 => no_quarantine = true,
            _ => {
                println!("Nothing applied.");
                return Ok(0);
            }
        }
    }
    // SAFETY: geteuid has no preconditions.
    anyhow::ensure!(unsafe { libc::geteuid() } == 0, "applying fixes needs root");
    let mut freed = 0;
    let mut kept = 0u64;
    for &i in &picked {
        let x = &s[i];
        let Some(item) = &x.item else { continue };
        let mut warn = |m: &str| eprintln!("  {m}");
        let mut o = crate::quarantine::Opts {
            rating: x.safety,
            no_quarantine,
            fallback: crate::quarantine::Fallback::Warn(&mut warn),
        };
        match crate::quarantine::apply(item, &mut o) {
            Ok(crate::quarantine::Done::Quarantined(id)) => {
                kept += x.frees;
                println!(
                    "  moved   {:>10}  {} (quarantine {id})",
                    h(x.frees),
                    x.title
                );
            }
            Ok(_) => {
                freed += x.frees;
                println!("  done    {:>10}  {}", h(x.frees), x.title);
            }
            Err(e) => println!("  skipped {:>10}  {}: {e:#}", h(x.frees), x.title),
        }
    }
    println!(
        "Freed about {}. Audit log: {}",
        h(freed),
        crate::cleanup::AUDIT_LOG
    );
    if kept > 0 {
        println!(
            "Moved {} to quarantine: freed when purged (dux undo lists, restores and purges).",
            h(kept)
        );
    }
    Ok(freed)
}

/// The group a cleanup suggestion is summed under (spec UI-1 view 4).
pub fn group(x: &Suggestion) -> &'static str {
    if let Some(c) = x.category {
        return c;
    }
    let Some(item) = &x.item else {
        return "Explained only";
    };
    match &item.action {
        Action::Run { program, .. } => match std::path::Path::new(program)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
        {
            "journalctl" => "Journal",
            "logrotate" => "Logs",
            "docker" | "podman" => "Docker",
            "apt-get" | "apt" | "dnf" | "yum" => "Packages",
            _ => "System",
        },
        Action::TailAndTruncate { path, .. } if path.to_string_lossy().contains("/containers/") => {
            "Docker"
        }
        Action::TailAndTruncate { .. } => "Logs",
        Action::Remove { .. } if item.level >= 4 => "Big files",
        Action::Remove { path } => {
            let p = path.to_string_lossy();
            if p.contains("/crash") || p.contains("coredump") {
                "System"
            } else {
                "Logs"
            }
        }
        Action::RemoveTree { .. } => "Projects",
        Action::RemoveFiles { .. } => "Tool caches",
        Action::RemovePicked { .. } => "Disk usage",
        Action::RemoveDuplicate { .. } => "Duplicates",
        Action::Log(_) => "Logs",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(action: Action, frees: u64) -> Item {
        Item {
            level: 3,
            what: "x".into(),
            action,
            frees,
            provenance: crate::cleanup::Provenance::Unprovenanced,
        }
    }

    fn sample() -> Vec<Suggestion> {
        vec![
            assess(it(
                Action::Remove {
                    path: "/var/log/a.1".into(),
                },
                10,
            )),
            assess(it(
                Action::TailAndTruncate {
                    path: "/var/log/big".into(),
                    keep: 1,
                },
                20,
            )),
            assess(it(
                Action::Run {
                    program: "apt-get".into(),
                    args: vec!["clean".into()],
                },
                30,
            )),
            suggestion(
                Safety::Risky,
                "big file".into(),
                "data",
                "backup",
                40,
                Some(it(
                    Action::Remove {
                        path: "/home/a/big.iso".into(),
                    },
                    40,
                )),
                None,
            ),
            suggestion(
                Safety::Risky,
                "held open".into(),
                "restart",
                "-",
                50,
                None,
                Some("systemctl restart x".into()),
            ),
        ]
    }

    #[test]
    fn numbers() {
        assert_eq!(parse_numbers("1,3,5-7", 9).unwrap(), vec![0, 2, 4, 5, 6]);
        assert_eq!(parse_numbers(" 2 2 1 ", 3).unwrap(), vec![0, 1]);
        assert!(parse_numbers("0", 3).is_err());
        assert!(parse_numbers("4", 3).is_err());
        assert!(parse_numbers("3-1", 3).is_err());
    }

    #[test]
    fn words_pick_the_right_actions_and_never_risky() {
        let s = sample();
        assert_eq!(choose("safe", &s).unwrap(), vec![0, 2]);
        assert_eq!(choose("all", &s).unwrap(), vec![0, 1, 2]);
        assert_eq!(choose("truncate", &s).unwrap(), vec![1]);
        assert_eq!(
            choose("remove", &s).unwrap(),
            vec![0],
            "risky removals are not swept up by words"
        );
        assert_eq!(choose("clean", &s).unwrap(), vec![2]);
        assert_eq!(choose("", &s).unwrap(), Vec::<usize>::new());
        assert_eq!(choose("4", &s).unwrap(), vec![3], "risky only by number");
        assert!(
            choose("5", &s).is_err(),
            "manual-only items cannot be applied"
        );
    }

    #[test]
    fn ratings() {
        let run = |p: &str, a: &[&str]| Action::Run {
            program: p.into(),
            args: a.iter().map(|s| s.to_string()).collect(),
        };
        assert_eq!(
            assess(it(run("journalctl", &["--vacuum-size=1G"]), 1)).safety,
            Safety::Safe
        );
        assert_eq!(
            assess(it(run("docker", &["image", "prune", "-a", "-f"]), 1)).safety,
            Safety::Caution
        );
        assert_eq!(
            assess(it(run("docker", &["volume", "rm", "v"]), 1)).safety,
            Safety::Risky
        );
        assert_eq!(
            assess(it(
                Action::RemoveTree {
                    path: "/p/target".into()
                },
                1
            ))
            .safety,
            Safety::Caution
        );
    }

    #[test]
    fn without_a_terminal_or_flags_nothing_is_applied() {
        assert_eq!(offer("test", sample(), &FixArgs::default()).unwrap(), 0);
        let no = FixArgs {
            no_fix: true,
            ..FixArgs::default()
        };
        assert_eq!(offer("test", sample(), &no).unwrap(), 0);
        let risky = FixArgs {
            select: Some("4".into()),
            details: true,
            ..FixArgs::default()
        };
        assert!(
            offer("test", sample(), &risky).is_err(),
            "RISKY via --select is refused"
        );
    }

    fn selective(safety: Safety) -> Suggestion {
        let f = |p: &str| crate::cleanup::PlannedFile {
            path: p.into(),
            dev: 1,
            ino: 2,
            mtime: 3,
            size: 4,
            single_link: true,
        };
        suggestion(
            safety,
            "cargo cache files".into(),
            "w",
            "u",
            5 << 20,
            Some(it(
                Action::RemoveFiles {
                    paths: vec![
                        f("/home/a/.cargo/registry/cache/x/a.crate"),
                        f("/home/a/.cargo/registry/cache/y/b.crate"),
                    ],
                },
                5 << 20,
            )),
            None,
        )
    }

    #[test]
    fn never_touch_sees_each_file_of_a_batch() {
        let b = selective(Safety::Caution);
        assert_eq!(
            target_paths(&b),
            [
                "/home/a/.cargo/registry/cache/x/a.crate",
                "/home/a/.cargo/registry/cache/y/b.crate"
            ]
        );
        // One protected file is enough; the common folder alone missed it.
        let list = vec!["/home/a/.cargo/registry/cache/y".to_string()];
        assert!(!crate::protect::covered(&list, &target_path(&b).unwrap()));
        assert!(never_touch(&b, &list));
        assert!(!never_touch(
            &b,
            &["/home/a/.cargo/registry/cache/z".into()]
        ));
        // Single targets as before; a command touches no path.
        assert_eq!(target_paths(&sample()[1]), ["/var/log/big"]);
        assert!(never_touch(&sample()[1], &["/var/log".into()]));
        assert!(target_paths(&sample()[2]).is_empty());
        assert!(!never_touch(&sample()[2], &["/".into()]));
    }

    #[test]
    fn a_selective_batch_is_picked_by_number_only() {
        // Even a batch rated SAFE (as a migrated plan once was) is never
        // swept up by `safe`, `all` or --apply-safe / --apply-all.
        let mut s = sample();
        s.push(selective(Safety::Safe));
        s.push(selective(Safety::Caution));
        for w in ["safe", "all", "remove", "clean", "truncate"] {
            let picked = choose(w, &s).unwrap();
            assert!(
                !picked.contains(&5) && !picked.contains(&6),
                "{w}: {picked:?}"
            );
        }
        assert_eq!(choose("6,7", &s).unwrap(), vec![5, 6]);
    }

    #[test]
    fn a_selective_batch_names_its_folder_for_never_touch_checks() {
        assert_eq!(
            target_path(&selective(Safety::Caution)).as_deref(),
            Some("/home/a/.cargo/registry/cache")
        );
        assert_eq!(group(&selective(Safety::Caution)), "Tool caches");
        assert_eq!(target_path(&sample()[2]), None, "a command has no path");
        assert_eq!(target_path(&sample()[4]), None, "manual only");
        assert_eq!(target_path(&sample()[1]).as_deref(), Some("/var/log/big"));
    }

    #[test]
    fn helpers_rate_and_group_every_kind() {
        assert_eq!(Safety::Caution.label(), "CAUTION");
        let r = risky("held".into(), "why", "restart it".into(), 9);
        assert!(r.item.is_none() && r.safety == Safety::Risky);
        assert_eq!(group(&r), "Explained only");
        let d = delete_file("/srv/big.iso", "big", 7);
        assert_eq!(d.safety, Safety::Risky);
        let v = delete_volume("data", 7);
        assert_eq!(group(&v), "Docker");
        assert_eq!(v.with_category("X").category, Some("X"));
        let run = |p: &str, a: &[&str]| {
            assess(it(
                Action::Run {
                    program: p.into(),
                    args: a.iter().map(|s| s.to_string()).collect(),
                },
                1,
            ))
        };
        for (p, a, want, grp) in [
            (
                "journalctl",
                vec!["--vacuum-size=1G"],
                Safety::Safe,
                "Journal",
            ),
            ("apt-get", vec!["clean"], Safety::Safe, "Packages"),
            ("dnf", vec!["clean", "packages"], Safety::Safe, "Packages"),
            ("systemd-tmpfiles", vec!["--clean"], Safety::Safe, "System"),
            (
                "docker",
                vec!["builder", "prune", "-f"],
                Safety::Safe,
                "Docker",
            ),
            (
                "docker",
                vec!["image", "prune", "-f"],
                Safety::Safe,
                "Docker",
            ),
            ("podman", vec!["rm", "c1"], Safety::Risky, "Docker"),
            (
                "docker",
                vec!["image", "rm", "i"],
                Safety::Caution,
                "Docker",
            ),
            (
                "docker",
                vec!["container", "prune"],
                Safety::Risky,
                "Docker",
            ),
            (
                "logrotate",
                vec!["-f", "/etc/logrotate.d/x"],
                Safety::Caution,
                "Logs",
            ),
            ("go", vec!["clean", "-cache"], Safety::Caution, "System"),
        ] {
            let x = run(p, &a);
            assert_eq!(x.safety, want, "{p} {a:?}");
            assert_eq!(group(&x), grp, "{p}");
        }
        let rm = |p: &str, level: u8| {
            let mut i = it(Action::Remove { path: p.into() }, 1);
            i.level = level;
            assess(i)
        };
        assert_eq!(group(&rm("/var/crash/core.1", 3)), "System");
        assert_eq!(group(&rm("/var/log/a.1", 2)), "Logs");
        assert_eq!(group(&rm("/srv/x", 4)), "Big files");
        let tail = |p: &str| {
            assess(it(
                Action::TailAndTruncate {
                    path: p.into(),
                    keep: 1,
                },
                1,
            ))
        };
        assert_eq!(
            group(&tail("/var/lib/docker/containers/a/a-json.log")),
            "Docker"
        );
        assert_eq!(group(&tail("/var/log/app.log")), "Logs");
        assert_eq!(
            group(&assess(it(
                Action::RemoveTree {
                    path: "/p/target".into()
                },
                1
            ))),
            "Projects"
        );
    }

    #[test]
    fn offer_lists_and_dry_runs_without_changing_anything() {
        // Listing only (no flags) and an empty list.
        assert_eq!(offer("t", Vec::new(), &FixArgs::default()).unwrap(), 0);
        // no_fix: never prompt, even when the tests run on a terminal.
        let fix = FixArgs {
            fix: true,
            no_fix: true,
            ..FixArgs::default()
        };
        // Not a terminal under cargo test: listed, nothing applied.
        assert_eq!(offer("t", sample(), &fix).unwrap(), 0);
        // Everything small: only the summary line without --details.
        assert_eq!(offer("t", sample(), &fix).unwrap(), 0);
        let details = FixArgs {
            fix: true,
            no_fix: true,
            details: true,
            ..FixArgs::default()
        };
        assert_eq!(offer("t", sample(), &details).unwrap(), 0);
        // A dry run checks every pick and changes nothing.
        let dry = FixArgs {
            dry_run: true,
            no_fix: true,
            details: true,
            ..FixArgs::default()
        };
        assert_eq!(offer("t", sample(), &dry).unwrap(), 0);
        let dry_sel = FixArgs {
            dry_run: true,
            details: true,
            select: Some("1".into()),
            ..FixArgs::default()
        };
        assert_eq!(offer("t", sample(), &dry_sel).unwrap(), 0);
        let bad = FixArgs {
            select: Some("99".into()),
            details: true,
            ..FixArgs::default()
        };
        assert!(offer("t", sample(), &bad).is_err());
    }

    #[test]
    fn offer_applies_only_the_picked_fixes_on_temp_files() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let d = std::env::temp_dir().join(format!("dux-fix-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        crate::cleanup::set_test_audit_log(Some(d.join("audit.log")));
        let (a, b, c) = (d.join("a.log.1"), d.join("b.log.1"), d.join("c.log.1"));
        for f in [&a, &b, &c] {
            std::fs::write(f, b"x").unwrap();
        }
        let rm =
            |p: &std::path::Path, frees: u64| assess(it(Action::Remove { path: p.into() }, frees));
        // Listed biggest first: b (20), a (10), missing (5).
        let s = vec![rm(&a, 10), rm(&b, 20), rm(&d.join("missing.log.1"), 5)];
        let args = FixArgs {
            select: Some("2,3".into()),
            details: true,
            ..FixArgs::default()
        };
        assert_eq!(
            offer("t", s, &args).unwrap(),
            10,
            "the missing one is skipped"
        );
        assert!(!a.exists() && b.exists());
        let safe = FixArgs {
            apply_safe: true,
            details: true,
            ..FixArgs::default()
        };
        assert_eq!(offer("t", vec![rm(&c, 7)], &safe).unwrap(), 7);
        assert!(!c.exists());
        crate::cleanup::set_test_audit_log(None);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
