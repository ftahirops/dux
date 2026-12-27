//! Log rotation check (`dux logs`, `dux fix`, Cleanup, the Logs view and
//! `--json`): which logrotate rule rotates each big or growing log, rules
//! that fail `logrotate -d`, rules without `compress` or a size limit, and a
//! rule dux can write for a log that no rule covers.
//!
//! The configuration is read from a root folder ("/" in production, a temp
//! folder in tests): `etc/logrotate.conf` and everything it includes. Only
//! `logrotate -d` (debug: nothing is rotated, the state file is not written)
//! is ever run here; never `-f`.

use crate::insight::{LogFile, LogKind};
use crate::util::CommandExt;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Active logs this big are checked for compress and a size limit.
pub const BIG: u64 = 100 << 20;
/// Where dux writes its rules (under the root).
pub const RULE_DIR: &str = "/etc/logrotate.d";
/// First words of every rule dux writes: its provenance.
pub const HEADER: &str = "# written by dux";
/// The Cleanup category of rotation findings.
pub const CATEGORY: &str = "Log rotation";

/// Options in effect for one rule (global ones are inherited).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Opts {
    pub compress: bool,
    pub delaycompress: bool,
    pub copytruncate: bool,
    /// The first size limit given: "size 100M", "maxsize 1G", "minsize 10M".
    pub size: Option<String>,
    pub dateext: bool,
    /// The rule runs a postrotate script (a reload, usually).
    pub postrotate: bool,
}

/// One `paths { ... }` block.
#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    /// The config file, as a path on the host (/etc/logrotate.d/nginx).
    pub file: PathBuf,
    /// Lines of the block, 1-based: the first path line and the `}`.
    pub start: usize,
    pub end: usize,
    pub patterns: Vec<String>,
    pub opts: Opts,
}

impl Rule {
    pub fn place(&self) -> String {
        format!("{}:{}", self.file.display(), self.start)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Filesystem root the config was read under.
    pub root: PathBuf,
    /// Every config file read, as host paths.
    pub files: Vec<PathBuf>,
    pub rules: Vec<Rule>,
}

/// File name endings logrotate skips in an included folder (its default
/// tabooext list), plus hidden files.
const TABOO: &[&str] = &[
    ",v",
    ".cfsaved",
    ".disabled",
    ".dpkg-bak",
    ".dpkg-del",
    ".dpkg-dist",
    ".dpkg-new",
    ".dpkg-old",
    ".rhn-cfg-tmp-*",
    ".rpmnew",
    ".rpmorig",
    ".rpmsave",
    ".swp",
    ".ucf-dist",
    ".ucf-new",
    ".ucf-old",
    "~",
];

fn taboo(name: &str) -> bool {
    name.starts_with('.')
        || TABOO.iter().any(|t| match t.strip_suffix('*') {
            Some(p) => name.contains(p),
            None => name.ends_with(t),
        })
}

/// Words of a config line: quotes group, `{` and `}` stand alone.
fn tokens(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => {
                quote = None;
            }
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None if c == '{' || c == '}' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                out.push(c.to_string());
            }
            None => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn directive(o: &mut Opts, t: &[String]) {
    let Some(first) = t.first() else { return };
    // "size=100M" is the same as "size 100M".
    let (word, inline) = match first.split_once('=') {
        Some((w, v)) => (w, Some(v.to_string())),
        None => (first.as_str(), None),
    };
    match word {
        "compress" => o.compress = true,
        "nocompress" => o.compress = false,
        "delaycompress" => o.delaycompress = true,
        "nodelaycompress" => o.delaycompress = false,
        "copytruncate" => o.copytruncate = true,
        "nocopytruncate" => o.copytruncate = false,
        "dateext" => o.dateext = true,
        "nodateext" => o.dateext = false,
        "size" | "maxsize" | "minsize" => {
            let v = inline.or_else(|| t.get(1).cloned()).unwrap_or_default();
            if o.size.is_none() || word != "minsize" {
                o.size = Some(format!("{word} {v}").trim().to_string());
            }
        }
        _ => {}
    }
}

const SCRIPTS: &[&str] = &[
    "postrotate",
    "prerotate",
    "firstaction",
    "lastaction",
    "preremove",
];

impl Config {
    /// Read `etc/logrotate.conf` under `root` and everything it includes.
    /// Unreadable files are skipped; nothing here fails.
    pub fn load(root: &Path) -> Config {
        let mut c = Config {
            root: root.to_path_buf(),
            ..Config::default()
        };
        let mut global = Opts::default();
        let mut seen = HashSet::new();
        c.read(Path::new("/etc/logrotate.conf"), &mut global, 0, &mut seen);
        c
    }

    /// The real location of a host path under the root.
    pub fn real(&self, host: &Path) -> PathBuf {
        self.root.join(host.strip_prefix("/").unwrap_or(host))
    }

    /// The host path of a real path under the root.
    pub fn host(&self, real: &Path) -> PathBuf {
        match real.strip_prefix(&self.root) {
            Ok(r) => Path::new("/").join(r),
            Err(_) => real.to_path_buf(),
        }
    }

    fn read(&mut self, host: &Path, global: &mut Opts, depth: usize, seen: &mut HashSet<PathBuf>) {
        if depth > 8 || !seen.insert(host.to_path_buf()) {
            return;
        }
        let real = self.real(host);
        let Ok(m) = std::fs::metadata(&real) else {
            return;
        };
        if m.is_dir() {
            let Ok(rd) = std::fs::read_dir(&real) else {
                return;
            };
            let mut names: Vec<String> = rd
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !taboo(n))
                .collect();
            names.sort();
            for n in names {
                let p = host.join(&n);
                if std::fs::metadata(self.real(&p)).is_ok_and(|m| m.is_file()) {
                    self.read(&p, global, depth + 1, seen);
                }
            }
            return;
        }
        if !m.is_file() || m.len() > 4 << 20 {
            return;
        }
        let Ok(text) = std::fs::read_to_string(&real) else {
            return;
        };
        self.files.push(host.to_path_buf());
        self.parse(host, &text, global, depth, seen);
    }

    fn parse(
        &mut self,
        host: &Path,
        text: &str,
        global: &mut Opts,
        depth: usize,
        seen: &mut HashSet<PathBuf>,
    ) {
        let mut pending: Vec<String> = Vec::new();
        let mut pending_line = 0;
        let mut block: Option<Rule> = None;
        let mut script = false;
        for (i, raw) in text.lines().enumerate() {
            let n = i + 1;
            let line = raw.trim();
            if script {
                if line.split_whitespace().next() == Some("endscript") {
                    script = false;
                }
                continue;
            }
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut t = tokens(line);
            if let Some(rule) = block.as_mut() {
                let closes = t.last().is_some_and(|x| x == "}");
                if closes {
                    t.pop();
                }
                if let Some(w) = t.first() {
                    if SCRIPTS.contains(&w.as_str()) {
                        script = !closes;
                        if w == "postrotate" {
                            rule.opts.postrotate = true;
                        }
                    } else {
                        directive(&mut rule.opts, &t);
                    }
                }
                if closes {
                    let mut r = block.take().unwrap_or_else(|| unreachable!());
                    r.end = n;
                    self.rules.push(r);
                }
                continue;
            }
            let first = t.first().map(String::as_str).unwrap_or("");
            if first == "include" {
                if let Some(p) = t.get(1) {
                    let p = Path::new(p);
                    if p.is_absolute() {
                        self.read(p, global, depth + 1, seen);
                    }
                }
                continue;
            }
            let is_path = first.starts_with('/') || first == "{" || !pending.is_empty();
            if !is_path {
                directive(global, &t);
                continue;
            }
            if pending.is_empty() {
                pending_line = n;
            }
            let mut rest = t.into_iter();
            for w in rest.by_ref() {
                if w == "{" {
                    let mut r = Rule {
                        file: host.to_path_buf(),
                        start: pending_line,
                        end: n,
                        patterns: std::mem::take(&mut pending),
                        opts: global.clone(),
                    };
                    // Directives on the same line as `{` (rare).
                    let tail: Vec<String> = rest.by_ref().collect();
                    let closes = tail.last().is_some_and(|x| x == "}");
                    let body = if closes {
                        &tail[..tail.len() - 1]
                    } else {
                        &tail[..]
                    };
                    directive(&mut r.opts, body);
                    if closes {
                        self.rules.push(r);
                    } else {
                        block = Some(r);
                    }
                    break;
                }
                pending.push(w);
            }
        }
        // A block left open at the end of a file is what `logrotate -d`
        // reports; it still tells which logs the author meant to rotate.
        if let Some(mut r) = block {
            r.end = text.lines().count();
            self.rules.push(r);
        }
    }

    /// The rule that rotates `host_path` (the first that matches, as
    /// logrotate refuses a log listed twice).
    pub fn rule_for(&self, host_path: &str) -> Option<&Rule> {
        self.rules
            .iter()
            .find(|r| r.patterns.iter().any(|p| glob(p, host_path)))
    }

    /// Rules dux wrote: files `dux-*` in /etc/logrotate.d with its header.
    pub fn dux_rules(&self) -> Vec<PathBuf> {
        let Ok(rd) = std::fs::read_dir(self.real(Path::new(RULE_DIR))) else {
            return Vec::new();
        };
        let mut v: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("dux-"))
            .filter(|e| written_by_dux(&e.path()))
            .map(|e| Path::new(RULE_DIR).join(e.file_name()))
            .collect();
        v.sort();
        v
    }
}

/// Does the file start with dux's header (a regular file, not a link)?
pub fn written_by_dux(p: &Path) -> bool {
    use std::io::Read;
    if !std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file()) {
        return false;
    }
    let mut head = [0u8; 64];
    let n = std::fs::File::open(p)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    head[..n].starts_with(HEADER.as_bytes())
}

/// Shell-style glob as logrotate uses it: `*`, `?` and `[...]` never match
/// `/`, nor a leading `.` of a name.
pub fn glob(pat: &str, s: &str) -> bool {
    fn class(p: &[u8], c: u8) -> Option<(bool, usize)> {
        // Returns (matched, length of the class in the pattern).
        let mut i = 1;
        let neg = matches!(p.get(1), Some(b'!' | b'^'));
        if neg {
            i += 1;
        }
        let mut hit = false;
        let mut first = true;
        while i < p.len() {
            if p[i] == b']' && !first {
                return Some((hit != neg, i + 1));
            }
            first = false;
            if i + 2 < p.len() && p[i + 1] == b'-' && p[i + 2] != b']' {
                if p[i] <= c && c <= p[i + 2] {
                    hit = true;
                }
                i += 3;
            } else {
                if p[i] == c {
                    hit = true;
                }
                i += 1;
            }
        }
        None
    }
    fn rec(p: &[u8], s: &[u8], start: bool) -> bool {
        let hidden = start && s.first() == Some(&b'.');
        match p.first() {
            None => s.is_empty(),
            Some(b'*') => {
                if hidden {
                    return false;
                }
                (0..=s.len())
                    .take_while(|&i| i == 0 || s[i - 1] != b'/')
                    .any(|i| rec(&p[1..], &s[i..], i == 0 && start))
            }
            Some(b'?') => {
                !hidden && s.first().is_some_and(|&c| c != b'/') && rec(&p[1..], &s[1..], false)
            }
            Some(b'[') => match (s.first(), class(p, *s.first().unwrap_or(&0))) {
                (Some(&c), Some((ok, len))) => {
                    ok && c != b'/' && !hidden && rec(&p[len..], &s[1..], false)
                }
                // An unclosed `[` is a literal.
                (Some(&c), None) => c == b'[' && rec(&p[1..], &s[1..], false),
                (None, _) => false,
            },
            Some(&c) => s.first() == Some(&c) && rec(&p[1..], &s[1..], c == b'/'),
        }
    }
    rec(pat.as_bytes(), s.as_bytes(), false)
}

// ------------------------------------------------------------ logrotate -d

/// One `error:` line of `logrotate -d`.
#[derive(Clone, Debug, PartialEq)]
pub struct DebugError {
    /// A config file it names, with its line (0 when none is given).
    pub file: Option<PathBuf>,
    pub line: usize,
    /// A log it names instead (skipping "/var/log/x" because ...).
    pub log: Option<String>,
    pub text: String,
}

impl DebugError {
    /// The error without a leading "file:line" (shown apart).
    pub fn message(&self) -> String {
        match self.text.split_once(' ') {
            Some((first, rest)) if self.line > 0 && first.ends_with(&format!(":{}", self.line)) => {
                rest.trim().to_string()
            }
            _ => self.text.clone(),
        }
    }
}

/// The `error:` lines of `logrotate -d` output. `files` are the config
/// files read, to tell a config path from a log path.
pub fn parse_debug(out: &str, files: &[PathBuf]) -> Vec<DebugError> {
    let mut v = Vec::new();
    for l in out.lines().map(str::trim) {
        let Some(rest) = l.strip_prefix("error:") else {
            continue;
        };
        let text = rest.trim().to_string();
        let mut e = DebugError {
            file: None,
            line: 0,
            log: None,
            text: text.clone(),
        };
        let word = text
            .split_whitespace()
            .map(|w| w.trim_matches(|c| matches!(c, '"' | '\'' | ',' | '(' | ')')))
            .find(|w| w.starts_with('/'));
        if let Some(w) = word {
            let w = w.trim_end_matches(['.', ':']);
            let (path, line) = match w.rsplit_once(':') {
                Some((p, n)) if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) => {
                    (p, n.parse().unwrap_or(0))
                }
                _ => (w, 0),
            };
            if line > 0 || files.iter().any(|f| f == Path::new(path)) {
                e.file = Some(PathBuf::from(path));
                e.line = line;
            } else {
                e.log = Some(path.to_string());
            }
        }
        v.push(e);
    }
    v
}

/// Run `logrotate -d CONFIG` (never -f): its output, or None when it cannot
/// be judged here (not root, logrotate missing).
pub fn run_debug(config: &Path) -> Option<String> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 || crate::util::which("logrotate").is_none() {
        return None;
    }
    let out = crate::util::command("logrotate")
        .arg("-d")
        .arg(config)
        .capped_output(std::time::Duration::from_secs(30), 4 << 20)
        .ok()?;
    if out.timed_out {
        return None;
    }
    let mut s = String::from_utf8_lossy(&out.stderr).into_owned();
    s.push('\n');
    s.push_str(&String::from_utf8_lossy(&out.stdout));
    Some(s)
}

// ----------------------------------------------------------------- report

#[derive(Clone, Debug, PartialEq)]
pub enum Issue {
    NoRule,
    Broken(String),
    NoCompress,
    NoSizeLimit,
}

impl Issue {
    pub fn label(&self) -> &'static str {
        match self {
            Issue::NoRule => "no rule",
            Issue::Broken(_) => "rule broken",
            Issue::NoCompress => "no compress",
            Issue::NoSizeLimit => "no size limit",
        }
    }
}

/// One big or growing active log and its rule.
#[derive(Clone, Debug)]
pub struct LogRotation {
    pub path: String,
    pub bytes: u64,
    pub growing: bool,
    pub protected: bool,
    pub writer: Option<String>,
    /// file:line of the rule that rotates it.
    pub rule: Option<String>,
    pub copytruncate: bool,
    pub issues: Vec<Issue>,
}

/// A config place that fails `logrotate -d`.
#[derive(Clone, Debug, PartialEq)]
pub struct Broken {
    pub file: PathBuf,
    pub line: usize,
    pub error: String,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    /// logrotate.conf was found under the root.
    pub configured: bool,
    /// `logrotate -d` ran (as root, logrotate installed).
    pub checked: bool,
    pub rules: usize,
    pub logs: Vec<LogRotation>,
    pub broken: Vec<Broken>,
    /// Other `logrotate -d` errors (state file, permissions...).
    pub other_errors: Vec<String>,
    pub dux_rules: Vec<PathBuf>,
    pub uncompressed: Vec<crate::compress::Candidate>,
    /// Made for the whole host (scan root /): config errors no log found
    /// points at are listed too.
    pub host_wide: bool,
}

impl Report {
    /// The worst issue of a log, for a one-word marker.
    pub fn marker(&self, path: &str) -> Option<&'static str> {
        self.logs
            .iter()
            .find(|l| l.path == path)
            .and_then(|l| l.issues.first())
            .map(Issue::label)
    }

    pub fn with_issues(&self) -> impl Iterator<Item = &LogRotation> {
        self.logs.iter().filter(|l| !l.issues.is_empty())
    }
}

/// Is this log one rotation is checked for: an active text log, not a
/// container log (Docker rotates those) or the journal.
fn considered(l: &LogFile) -> bool {
    !l.rotated
        && l.kind != LogKind::Docker
        && !crate::cleanup::is_binary_log(Path::new(&l.path))
        && (l.bytes >= BIG || l.per_min.is_some_and(|g| g > 0.0))
}

/// The check on `cfg` for `logs`, with `debug` the output of `logrotate -d`
/// on the whole config (None: not run).
pub fn check(cfg: &Config, logs: &[LogFile], debug: Option<&str>) -> Report {
    let errors = debug
        .map(|d| parse_debug(d, &cfg.files))
        .unwrap_or_default();
    let mut r = Report {
        configured: !cfg.files.is_empty(),
        checked: debug.is_some(),
        rules: cfg.rules.len(),
        dux_rules: cfg.dux_rules(),
        ..Report::default()
    };
    let in_block = |f: &Path, line: usize| {
        cfg.rules
            .iter()
            .any(|x| x.file == f && (x.start..=x.end).contains(&line))
    };
    // Errors per rule: in its lines, in its file outside any block, or
    // about a log it rotates.
    let rule_errors = |rule: &Rule| -> Vec<&DebugError> {
        errors
            .iter()
            .filter(|e| match (&e.file, &e.log) {
                (Some(f), _) if f == &rule.file => {
                    (rule.start..=rule.end).contains(&e.line) || !in_block(f, e.line)
                }
                (None, Some(l)) => rule.patterns.iter().any(|p| glob(p, l)),
                _ => false,
            })
            .collect()
    };
    for e in &errors {
        match (&e.file, &e.log) {
            (Some(f), _) => r.broken.push(Broken {
                file: f.clone(),
                line: e.line,
                error: e.message(),
            }),
            (None, Some(l)) => match cfg.rule_for(l) {
                Some(rule) => r.broken.push(Broken {
                    file: rule.file.clone(),
                    line: rule.start,
                    error: e.text.clone(),
                }),
                None => r.other_errors.push(e.text.clone()),
            },
            (None, None) => r.other_errors.push(e.text.clone()),
        }
    }
    r.broken.dedup();
    for l in logs.iter().filter(|l| considered(l)) {
        let rule = cfg.rule_for(&l.path);
        let mut issues = Vec::new();
        match rule {
            None => issues.push(Issue::NoRule),
            Some(rule) => {
                if let Some(e) = rule_errors(rule).first() {
                    issues.push(Issue::Broken(e.message()));
                }
                if l.bytes >= BIG && !rule.opts.compress {
                    issues.push(Issue::NoCompress);
                }
                if l.bytes >= BIG && rule.opts.size.is_none() {
                    issues.push(Issue::NoSizeLimit);
                }
            }
        }
        r.logs.push(LogRotation {
            path: l.path.clone(),
            bytes: l.bytes,
            growing: l.per_min.is_some_and(|g| g > 0.0),
            protected: l.protected,
            writer: l.writer.clone(),
            rule: rule.map(Rule::place),
            copytruncate: rule.is_some_and(|x| x.opts.copytruncate),
            issues,
        });
    }
    r.logs.sort_by_key(|l| std::cmp::Reverse(l.bytes));
    r
}

/// The whole check on this host for logs found under `scan_root`: the
/// config under /, `logrotate -d` when root, rotated logs to compress.
pub fn check_host(scan_root: &str, logs: &[LogFile]) -> Report {
    let cfg = Config::load(Path::new("/"));
    let debug = if cfg.files.is_empty() {
        None
    } else {
        run_debug(Path::new("/etc/logrotate.conf"))
    };
    let mut r = check(&cfg, logs, debug.as_deref());
    r.host_wide = scan_root == "/";
    let open = crate::cleanup::open_now();
    r.uncompressed = crate::compress::candidates(
        &cfg,
        Path::new(scan_root),
        logs,
        &open,
        crate::util::now_secs(),
    );
    r
}

// ----------------------------------------------------------- writing rules

/// A rule dux offers to write for a log no rule covers.
#[derive(Clone, Debug, PartialEq)]
pub struct Proposal {
    pub name: String,
    /// Host path: /etc/logrotate.d/dux-<name>.
    pub path: PathBuf,
    pub content: String,
    pub copytruncate: bool,
    /// Why the rule looks the way it does, for the preview.
    pub notes: Vec<String>,
}

/// Characters a path in a rule written by dux may hold: no glob, quote,
/// brace, comment or control character, so it names exactly one file.
fn plain_path(p: &str) -> bool {
    p.starts_with('/')
        && !p.contains("/../")
        && !p.ends_with("/..")
        && !p.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '*' | '?' | '[' | ']' | '{' | '}' | '"' | '\'' | '#' | '\\'
                )
        })
}

/// "dux-myapp-app" for /var/log/myapp/app.log: the folder (unless it is a
/// plain log folder) and the file name without .log, [a-z0-9_-] only.
pub fn rule_name(log: &str) -> String {
    let p = Path::new(log);
    let stem = p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = stem.strip_suffix(".log").unwrap_or(&stem).to_string();
    let dir = p
        .parent()
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let raw = if matches!(dir.as_str(), "" | "log" | "logs" | "var") || dir == stem {
        stem
    } else {
        format!("{dir}-{stem}")
    };
    let mut s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s = s.trim_matches('-');
    let s: String = s.chars().take(60).collect();
    format!("dux-{}", if s.is_empty() { "log" } else { &s })
}

/// "2026-12-27" for a Unix time (UTC).
pub fn ymd(ts: i64) -> String {
    let z = ts.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn name_of(file: &str, id: u32) -> Option<String> {
    std::fs::read_to_string(file).ok()?.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.get(2)?.parse::<u32>().ok()? == id).then(|| f[0].to_string())
    })
}

/// The rule dux would write for `log`, or why it will not. `writer_open`:
/// a process keeps the log open now. `root` is where /etc and the log's
/// folder are looked up.
pub fn propose(cfg: &Config, l: &LogRotation, now: i64) -> Result<Proposal, String> {
    if !plain_path(&l.path) {
        return Err(format!(
            "{} has characters a rule would read as a pattern; write its rule by hand",
            l.path
        ));
    }
    if l.protected {
        return Err(format!(
            "{} is a protected log (security, database, mail or kernel); its package should rotate it",
            l.path
        ));
    }
    let name = rule_name(&l.path);
    let path = Path::new(RULE_DIR).join(&name);
    if std::fs::symlink_metadata(cfg.real(&path)).is_ok() {
        return Err(format!(
            "{} already exists; dux never overwrites a rule",
            path.display()
        ));
    }
    let mut notes = Vec::new();
    // copytruncate only when the writer keeps the file open and no reload
    // is known: dux never writes a postrotate script.
    let copytruncate = l.writer.is_some();
    if copytruncate {
        notes.push(format!(
            "copytruncate: {} keeps the log open and dux knows no reload for it, so the log is copied and emptied in place (lines written during the copy can be lost); with a reload command, replace it by a postrotate script",
            l.writer.as_deref().unwrap_or("a process")
        ));
    } else {
        notes.push(
            "no copytruncate: no process has the log open now, so it is renamed and the next write starts a new file".into(),
        );
    }
    // logrotate refuses a folder others can write unless `su` names who
    // rotates there.
    let mut su = None;
    let dir_real = cfg.real(Path::new(&l.path).parent().unwrap_or(Path::new("/")));
    if let Ok(m) = std::fs::metadata(&dir_real) {
        if m.uid() != 0 || m.mode() & 0o022 != 0 {
            let user = name_of(
                &cfg.real(Path::new("/etc/passwd")).to_string_lossy(),
                m.uid(),
            );
            let group = name_of(
                &cfg.real(Path::new("/etc/group")).to_string_lossy(),
                m.gid(),
            );
            if let (Some(u), Some(g)) = (user, group) {
                notes.push(format!(
                    "su {u} {g}: its folder is not root's alone, so logrotate rotates there as its owner"
                ));
                su = Some(format!("{u} {g}"));
            }
        }
    }
    let mut c = format!(
        "{HEADER} {} on {} for {}\n# remove with: dux logs --remove-rule {name}\n{} {{\n",
        env!("CARGO_PKG_VERSION"),
        ymd(now),
        l.path,
        l.path
    );
    for d in [
        "daily",
        "rotate 7",
        "compress",
        "delaycompress",
        "missingok",
        "notifempty",
        "maxsize 100M",
    ] {
        c.push_str(&format!("    {d}\n"));
    }
    if copytruncate {
        c.push_str("    copytruncate\n");
    }
    if let Some(s) = su {
        c.push_str(&format!("    su {s}\n"));
    }
    c.push_str("}\n");
    Ok(Proposal {
        name,
        path,
        content: c,
        copytruncate,
        notes,
    })
}

/// Is `path` (a real path) a place dux may write or remove its own rule:
/// `<root>/etc/logrotate.d/dux-<name>`, the name of [A-Za-z0-9_-]?
fn rule_path_ok(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::refuse_unless!(
        name.starts_with("dux-")
            && name.len() > 4
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        "{} is not a rule dux writes (dux-<name>)",
        path.display()
    );
    let parent = path.parent().unwrap_or(Path::new(""));
    crate::refuse_unless!(
        parent.ends_with("etc/logrotate.d") && path.is_absolute(),
        "{} is not in /etc/logrotate.d",
        path.display()
    );
    #[cfg(not(test))]
    crate::refuse_unless!(
        parent == Path::new(RULE_DIR),
        "{} is not in /etc/logrotate.d",
        path.display()
    );
    Ok(())
}

/// A stand-in for `logrotate -d FILE` in tests.
#[cfg(test)]
type Verify = fn(&Path) -> Result<(), String>;

#[cfg(test)]
thread_local! {
    /// Tests stand in for `logrotate -d FILE`: Ok or Err(error).
    static TEST_VERIFY: std::cell::RefCell<Option<Verify>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_verify(f: Option<Verify>) {
    TEST_VERIFY.with(|t| *t.borrow_mut() = f);
}

/// `logrotate -d FILE`: Err with its first error line when it fails.
fn verify(path: &Path) -> Result<(), String> {
    #[cfg(test)]
    if let Some(f) = TEST_VERIFY.with(|t| *t.borrow()) {
        return f(path);
    }
    if crate::util::which("logrotate").is_none() {
        return Err("logrotate is not installed".into());
    }
    let out = crate::util::command("logrotate")
        .arg("-d")
        .arg(path)
        .capped_output(std::time::Duration::from_secs(30), 1 << 20)
        .map_err(|e| format!("running logrotate -d: {e}"))?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("error:"))
        .map(str::to_string);
    match (out.status.success() && !out.timed_out, first) {
        (true, None) => Ok(()),
        (_, Some(e)) => Err(e),
        (false, None) => Err(format!("logrotate -d exited with {}", out.status)),
    }
}

/// The checks writing a rule makes, also for a dry run.
pub fn check_write(path: &Path, content: &str) -> Result<()> {
    rule_path_ok(path)?;
    crate::refuse_unless!(
        content.starts_with(HEADER),
        "the rule text does not carry dux's header; not written"
    );
    crate::refuse_unless!(
        !SCRIPTS.iter().any(|s| content
            .lines()
            .any(|l| l.split_whitespace().next() == Some(s))),
        "a rule dux writes never runs a script"
    );
    crate::refuse_unless!(
        std::fs::symlink_metadata(path).is_err(),
        "{} already exists; dux never overwrites a rule",
        path.display()
    );
    let dir = path.parent().unwrap_or(Path::new("/"));
    anyhow::ensure!(
        std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()),
        "{} does not exist (is logrotate installed?)",
        dir.display()
    );
    Ok(())
}

/// Write a new rule (0644, never over an existing file), then check it
/// with `logrotate -d`; a rule that fails is removed again and the error
/// returned.
pub fn write_rule(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    check_write(path, content)?;
    let (parent, name) = crate::cleanup::split_parent(path)?;
    let dir = crate::cleanup::open_dir_nofollow(&parent)?;
    // A name logrotate skips (hidden, ends in ~) until it is complete.
    let tmp = std::ffi::CString::new(format!(".{}.tmp~", name.to_string_lossy()))?;
    // SAFETY: dir is open; tmp is NUL-terminated. A stale temp file of
    // ours from an interrupted write is replaced.
    unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
    // SAFETY: as above; O_EXCL makes it a new file.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        )
    };
    anyhow::ensure!(
        fd >= 0,
        "creating a rule in {}: {}",
        parent.display(),
        std::io::Error::last_os_error()
    );
    // SAFETY: fd was just created and is owned by nothing else.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    let written = (|| -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o644))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    // linkat fails when the name exists: never an overwrite.
    let linked = written.and_then(|()| {
        // SAFETY: dir is open; both names are NUL-terminated.
        let r = unsafe {
            libc::linkat(
                dir.as_raw_fd(),
                tmp.as_ptr(),
                dir.as_raw_fd(),
                name.as_ptr(),
                0,
            )
        };
        anyhow::ensure!(
            r == 0,
            "writing {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        Ok(())
    });
    // SAFETY: dir is open; tmp is NUL-terminated.
    unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
    // SAFETY: dir is an open directory fd.
    unsafe { libc::fsync(dir.as_raw_fd()) };
    linked?;
    if let Err(e) = verify(path) {
        // SAFETY: dir is open; name is NUL-terminated.
        let r = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
        let gone = if r == 0 {
            "removed again".to_string()
        } else {
            format!(
                "and could not be removed: {}",
                std::io::Error::last_os_error()
            )
        };
        anyhow::bail!("{} failed logrotate -d ({e}); {gone}", path.display());
    }
    Ok(())
}

/// The checks removing a rule makes: dux's own, regular, with its header.
pub fn check_remove(path: &Path) -> Result<()> {
    rule_path_ok(path)?;
    let m = std::fs::symlink_metadata(path)
        .with_context(|| format!("{} is not there", path.display()))?;
    crate::refuse_unless!(
        m.file_type().is_file(),
        "{} is not a regular file; not removed",
        path.display()
    );
    crate::refuse_unless!(
        written_by_dux(path),
        "{} was not written by dux; not removed",
        path.display()
    );
    Ok(())
}

/// Remove a rule dux wrote (through its folder's handle, never a link).
pub fn remove_rule(path: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;
    check_remove(path)?;
    let (parent, name) = crate::cleanup::split_parent(path)?;
    let dir = crate::cleanup::open_dir_nofollow(&parent)?;
    let st = crate::cleanup::fstatat_nofollow(&dir, &name)
        .with_context(|| format!("{}", path.display()))?;
    crate::refuse_unless!(
        st.st_mode & libc::S_IFMT == libc::S_IFREG,
        "{} is not a regular file; not removed",
        path.display()
    );
    // SAFETY: dir is open; name is NUL-terminated.
    let r = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    anyhow::ensure!(
        r == 0,
        "removing {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    // SAFETY: dir is an open directory fd.
    unsafe { libc::fsync(dir.as_raw_fd()) };
    Ok(())
}

/// `NAME` or `dux-NAME` or a full path -> /etc/logrotate.d/dux-NAME.
pub fn rule_path_for(name: &str) -> PathBuf {
    let base = Path::new(name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base = if base.starts_with("dux-") {
        base
    } else {
        format!("dux-{base}")
    };
    Path::new(RULE_DIR).join(base)
}

/// The action removing a rule dux wrote (`dux logs --remove-rule`; also
/// what an undo of the write runs).
pub fn remove_item(path: &Path) -> crate::cleanup::Item {
    crate::cleanup::Item {
        level: 2,
        what: format!("remove logrotate rule {} (written by dux)", path.display()),
        action: crate::cleanup::Action::Log(crate::logops::LogOp::RemoveRule {
            path: path.to_path_buf(),
        }),
        frees: 0,
        provenance: crate::cleanup::Provenance::LogrotateRule,
    }
}

// ------------------------------------------------------------ suggestions

/// Rotation findings as Cleanup suggestions: a rule to write (CAUTION) for
/// a log no rule covers, explanations for broken rules and rules without
/// compress or a size limit, and compressing rotated logs (SAFE).
pub fn suggestions(r: &Report, now: i64) -> Vec<crate::fix::Suggestion> {
    let cfg = Config::load(Path::new("/"));
    let mut v = suggestions_with(&cfg, r, now);
    v.extend(r.uncompressed.iter().map(crate::compress::suggestion));
    v
}

/// The rule suggestions for a report, with the config they were made on.
pub fn suggestions_with(cfg: &Config, r: &Report, now: i64) -> Vec<crate::fix::Suggestion> {
    use crate::fix::{suggestion, Safety};
    let h = |b: u64| crate::util::human(b as i64);
    let mut out = Vec::new();
    for l in r.with_issues() {
        for i in &l.issues {
            match i {
                Issue::NoRule => match propose(cfg, l, now) {
                    Ok(p) => {
                        let item = crate::cleanup::Item {
                            level: 2,
                            what: format!(
                                "write logrotate rule {} for {} ({}, no rule rotates it)",
                                p.path.display(),
                                l.path,
                                h(l.bytes)
                            ),
                            action: crate::cleanup::Action::Log(
                                crate::logops::LogOp::WriteRule {
                                    path: cfg.real(&p.path),
                                    content: p.content.clone(),
                                },
                            ),
                            frees: 0,
                            provenance: crate::cleanup::Provenance::LogrotateRule,
                        };
                        out.push(crate::fix::assess(item).with_category(CATEGORY));
                    }
                    Err(why) => out.push(
                        suggestion(
                            Safety::Caution,
                            format!("no logrotate rule rotates {} ({})", l.path, h(l.bytes)),
                            "Nothing rotates this log, so it grows until the disk is full.",
                            "Not applicable.",
                            0,
                            None,
                            Some(why),
                        )
                        .with_category(CATEGORY),
                    ),
                },
                Issue::Broken(e) => out.push(
                    suggestion(
                        Safety::Caution,
                        format!(
                            "logrotate rule {} for {} fails: {e}",
                            l.rule.as_deref().unwrap_or("?"),
                            l.path
                        ),
                        "logrotate -d reports an error for this rule, so the log may never be rotated.",
                        "Not applicable.",
                        0,
                        None,
                        Some(format!(
                            "fix {} and check it with: logrotate -d {}",
                            l.rule.as_deref().unwrap_or("the rule"),
                            l.rule
                                .as_deref()
                                .and_then(|r| r.rsplit_once(':'))
                                .map_or("/etc/logrotate.conf", |(f, _)| f)
                        )),
                    )
                    .with_category(CATEGORY),
                ),
                Issue::NoCompress => out.push(
                    suggestion(
                        Safety::Safe,
                        format!(
                            "logrotate rule {} for {} ({}) has no compress",
                            l.rule.as_deref().unwrap_or("?"),
                            l.path,
                            h(l.bytes)
                        ),
                        "Its rotated copies stay uncompressed; text logs shrink about 90 % with gzip.",
                        "Remove the line again.",
                        0,
                        None,
                        Some(format!(
                            "add `compress` (and `delaycompress` if the writer keeps it open) to {}",
                            l.rule.as_deref().unwrap_or("its rule")
                        )),
                    )
                    .with_category(CATEGORY),
                ),
                Issue::NoSizeLimit => out.push(
                    suggestion(
                        Safety::Safe,
                        format!(
                            "logrotate rule {} for {} ({}) has no size limit",
                            l.rule.as_deref().unwrap_or("?"),
                            l.path,
                            h(l.bytes)
                        ),
                        "It is rotated only by time, so a burst can fill the disk between rotations.",
                        "Remove the line again.",
                        0,
                        None,
                        Some(format!(
                            "add `maxsize 100M` to {}",
                            l.rule.as_deref().unwrap_or("its rule")
                        )),
                    )
                    .with_category(CATEGORY),
                ),
            }
        }
    }
    for b in &r.broken {
        // Broken rules no big log points at are listed on their own.
        let place = format!("{}:{}", b.file.display(), b.line);
        let shown = r.logs.iter().any(|l| {
            l.issues
                .iter()
                .any(|i| matches!(i, Issue::Broken(e) if *e == b.error))
        });
        if !shown && r.host_wide {
            out.push(
                suggestion(
                    Safety::Caution,
                    format!("logrotate config {place} fails: {}", b.error),
                    "logrotate -d reports an error here, so some logs may never be rotated.",
                    "Not applicable.",
                    0,
                    None,
                    Some(format!(
                        "fix it and check with: logrotate -d {}",
                        b.file.display()
                    )),
                )
                .with_category(CATEGORY),
            );
        }
    }
    out
}

// ------------------------------------------------------------------- JSON

pub fn json(r: &Report) -> Value {
    let logs: Vec<Value> = r
        .logs
        .iter()
        .map(|l| {
            json!({"path": l.path, "bytes": l.bytes, "growing": l.growing, "rule": l.rule, "copytruncate": l.copytruncate,
                "issues": l.issues.iter().map(Issue::label).collect::<Vec<_>>(),
                "error": l.issues.iter().find_map(|i| match i { Issue::Broken(e) => Some(e.clone()), _ => None })})
        })
        .collect();
    let broken: Vec<Value> = r
        .broken
        .iter()
        .map(|b| json!({"file": b.file, "line": b.line, "error": b.error}))
        .collect();
    let unc: Vec<Value> = r
        .uncompressed
        .iter()
        .map(|c| json!({"path": c.path, "bytes": c.bytes, "frees_about": c.frees()}))
        .collect();
    json!({"configured": r.configured, "checked": r.checked, "rules": r.rules, "host_wide": r.host_wide, "logs": logs,
        "broken": broken, "other_errors": r.other_errors, "dux_rules": r.dux_rules,
        "uncompressed": unc})
}

// ------------------------------------------------------------------ text

/// The short "Rotation" section of `dux logs`; every finding with `all`.
pub fn text(r: &Report, all: bool) -> Vec<String> {
    let h = |b: u64| crate::util::human(b as i64);
    let mut out = Vec::new();
    if !r.configured {
        out.push("Rotation: no /etc/logrotate.conf here; nothing rotates these logs.".into());
        return out;
    }
    let count = |k: &str| {
        r.logs
            .iter()
            .filter(|l| l.issues.iter().any(|i| i.label() == k))
            .count()
    };
    let mut parts = Vec::new();
    for k in ["no rule", "rule broken", "no compress", "no size limit"] {
        let n = count(k);
        if n > 0 {
            parts.push(format!("{n} {k}"));
        }
    }
    let broken_files: HashSet<&Path> = r.broken.iter().map(|b| b.file.as_path()).collect();
    if !broken_files.is_empty() {
        parts.push(format!(
            "{} config{} failing logrotate -d",
            broken_files.len(),
            if broken_files.len() == 1 { "" } else { "s" }
        ));
    }
    let save: u64 = r.uncompressed.iter().map(|c| c.frees()).sum();
    if !r.uncompressed.is_empty() {
        parts.push(format!(
            "{} rotated logs uncompressed (about {} to gain)",
            r.uncompressed.len(),
            h(save)
        ));
    }
    out.push(format!(
        "Rotation: {} big or growing logs checked against {} rules{}{}",
        r.logs.len(),
        r.rules,
        if parts.is_empty() {
            ", all fine".to_string()
        } else {
            format!(": {}", parts.join(", "))
        },
        if r.checked {
            ""
        } else {
            " (logrotate -d not run: needs root)"
        }
    ));
    let mut lines: Vec<String> = Vec::new();
    for l in r.with_issues() {
        let what: Vec<&str> = l.issues.iter().map(Issue::label).collect();
        lines.push(format!(
            "  {:<24} {:>10}  {}{}",
            what.join(", "),
            h(l.bytes),
            l.path,
            l.rule
                .as_deref()
                .map(|r| format!("  (rule {r})"))
                .unwrap_or_default()
        ));
        if all {
            for i in &l.issues {
                if let Issue::Broken(e) = i {
                    lines.push(format!("      error: {e}"));
                }
            }
        }
    }
    if all {
        for b in &r.broken {
            lines.push(format!(
                "  {:<24} {:>10}  {}:{}  error: {}",
                "config fails",
                "",
                b.file.display(),
                b.line,
                b.error
            ));
        }
        for c in &r.uncompressed {
            lines.push(format!(
                "  {:<24} {:>10}  {}  (about {} to gain)",
                "uncompressed",
                h(c.bytes),
                c.path.display(),
                h(c.frees())
            ));
        }
        for e in &r.other_errors {
            lines.push(format!("  logrotate -d: {e}"));
        }
    }
    let n = lines.len();
    if all || n <= 3 {
        out.extend(lines);
    } else {
        out.extend(lines.into_iter().take(3));
        out.push(format!("  ... {} more (--details)", n - 3));
    }
    for p in &r.dux_rules {
        let name = p.file_name().unwrap_or_default().to_string_lossy();
        out.push(format!(
            "  rule written by dux: {} (remove: dux logs --remove-rule {name})",
            p.display()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "dux-lr-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("etc/logrotate.d")).unwrap();
        d
    }

    fn put(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    pub(crate) fn log(path: &str, bytes: u64) -> LogFile {
        LogFile {
            path: path.into(),
            bytes,
            mtime: 0,
            kind: crate::insight::classify_log(path),
            rotated: false,
            protected: false,
            per_min: None,
            writer: None,
            service: None,
            container: None,
        }
    }

    const MAIN: &str = "# comment\nweekly\nrotate 4\ncreate\n#compress\ninclude /etc/logrotate.d\n\n/var/log/wtmp {\n    missingok\n    monthly\n}\n";

    #[test]
    fn globs_follow_shell_rules() {
        assert!(glob("/var/log/*.log", "/var/log/app.log"));
        assert!(!glob("/var/log/*.log", "/var/log/sub/app.log"));
        assert!(!glob("/var/log/*.log", "/var/log/.hidden.log"));
        assert!(glob("/var/log/app?.log", "/var/log/app1.log"));
        assert!(!glob("/var/log/app?.log", "/var/log/app.log"));
        assert!(glob("/var/log/app[0-9].log", "/var/log/app7.log"));
        assert!(!glob("/var/log/app[!0-9].log", "/var/log/app7.log"));
        assert!(glob("/var/log/app[!0-9].log", "/var/log/appx.log"));
        assert!(glob("/var/log/*/*.log", "/var/log/nginx/access.log"));
        assert!(glob("/srv/[ab]pp/log", "/srv/app/log"));
        assert!(glob("/var/log/x[", "/var/log/x["));
        assert!(!glob("/var/log/app.log", "/var/log/app.log.1"));
    }

    #[test]
    fn parses_includes_globals_blocks_and_scripts() {
        let r = tmp("parse");
        put(&r.join("etc/logrotate.conf"), MAIN);
        put(
            &r.join("etc/logrotate.d/nginx"),
            "/var/log/nginx/*.log\n/var/log/nginx/extra.log {\n  daily\n  compress\n  delaycompress\n  postrotate\n    invoke-rc.d nginx rotate } >/dev/null\n  endscript\n  size=50M\n}\n",
        );
        put(
            &r.join("etc/logrotate.d/app"),
            "\"/srv/my app/logs/out.log\" /srv/app/err.log {\n copytruncate\n maxsize 1G\n nocompress\n}\n/srv/two.log { daily }\n",
        );
        // Skipped by logrotate: backups and hidden files.
        put(
            &r.join("etc/logrotate.d/app.dpkg-old"),
            "/srv/old.log {\n}\n",
        );
        put(&r.join("etc/logrotate.d/.hidden"), "/srv/hidden.log {\n}\n");
        let c = Config::load(&r);
        assert_eq!(c.files.len(), 3, "{:?}", c.files);
        assert_eq!(c.rules.len(), 4, "{:#?}", c.rules);
        let app = c.rule_for("/srv/my app/logs/out.log").unwrap();
        assert_eq!(app.file, Path::new("/etc/logrotate.d/app"));
        assert!(app.opts.copytruncate && !app.opts.compress);
        assert_eq!(app.opts.size.as_deref(), Some("maxsize 1G"));
        assert!(c.rule_for("/srv/app/err.log").is_some());
        assert!(c.rule_for("/srv/two.log").is_some());
        let n = c.rule_for("/var/log/nginx/access.log").unwrap();
        assert_eq!(n.patterns.len(), 2, "paths over two lines");
        assert_eq!((n.start, n.end), (1, 10));
        assert!(n.opts.compress && n.opts.delaycompress && n.opts.postrotate);
        assert_eq!(n.opts.size.as_deref(), Some("size 50M"), "after the script");
        assert!(c.rule_for("/var/log/wtmp").is_some());
        assert!(c.rule_for("/srv/old.log").is_none());
        assert!(c.rule_for("/srv/hidden.log").is_none());
        assert!(c.rule_for("/var/log/other.log").is_none());
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn global_options_reach_later_rules_only() {
        let r = tmp("global");
        put(
            &r.join("etc/logrotate.conf"),
            "/var/log/a.log {\n}\ncompress\nmaxsize 10M\ninclude /etc/logrotate.d/b\n",
        );
        put(
            &r.join("etc/logrotate.d/b"),
            "/var/log/b.log {\n nocompress\n}\n/var/log/c.log {\n}\n",
        );
        let c = Config::load(&r);
        let a = c.rule_for("/var/log/a.log").unwrap();
        assert!(!a.opts.compress && a.opts.size.is_none());
        let b = c.rule_for("/var/log/b.log").unwrap();
        assert!(!b.opts.compress && b.opts.size.is_some());
        assert!(c.rule_for("/var/log/c.log").unwrap().opts.compress);
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn include_loops_and_odd_files_do_not_hang() {
        let r = tmp("loop");
        put(
            &r.join("etc/logrotate.conf"),
            "include /etc/logrotate.conf\ninclude /etc/logrotate.d\n",
        );
        put(
            &r.join("etc/logrotate.d/x"),
            "include /etc/logrotate.d\n/var/log/x.log {\n daily\n",
        );
        let c = Config::load(&r);
        // An unclosed block still names its log.
        assert!(c.rule_for("/var/log/x.log").is_some());
        std::fs::remove_dir_all(&r).unwrap();
        // No config at all.
        let empty = Config::load(Path::new("/nonexistent-dux-root"));
        assert!(empty.files.is_empty() && empty.rules.is_empty());
    }

    #[test]
    fn debug_errors_name_files_lines_and_logs() {
        let files = vec![PathBuf::from("/etc/logrotate.d/bad")];
        let out = "reading config file /etc/logrotate.d/bad\n\
            error: /etc/logrotate.d/bad:3 unknown option 'dayly' -- ignoring line\n\
            error: skipping \"/var/log/app/app.log\" because parent directory has insecure permissions\n\
            error: Ignoring /etc/logrotate.d/bad because it is writable by group or others.\n\
            error: error opening state file\n\
            considering log /var/log/x.log\n";
        let e = parse_debug(out, &files);
        assert_eq!(e.len(), 4);
        assert_eq!(
            e[0].file.as_deref(),
            Some(Path::new("/etc/logrotate.d/bad"))
        );
        assert_eq!(e[0].line, 3);
        assert_eq!(e[1].log.as_deref(), Some("/var/log/app/app.log"));
        assert_eq!(
            e[2].file.as_deref(),
            Some(Path::new("/etc/logrotate.d/bad"))
        );
        assert_eq!(e[2].line, 0);
        assert!(e[3].file.is_none() && e[3].log.is_none());
    }

    #[test]
    fn check_finds_missing_broken_uncompressed_and_unlimited_rules() {
        let r = tmp("check");
        put(&r.join("etc/logrotate.conf"), MAIN);
        put(
            &r.join("etc/logrotate.d/ok"),
            "/var/log/ok.log {\n compress\n maxsize 100M\n}\n",
        );
        put(
            &r.join("etc/logrotate.d/plain"),
            "/var/log/plain.log {\n daily\n}\n",
        );
        put(&r.join("etc/logrotate.d/bad"), "/var/log/bad.log {\n dayly\n compress\n size 1M\n}\n/var/log/fine.log {\n compress\n size 1M\n}\n");
        let c = Config::load(&r);
        let mut grow = log("/var/log/small-growing.log", 1 << 20);
        grow.per_min = Some(4096.0);
        let mut docker = log("/var/lib/docker/containers/abc/abc-json.log", 1 << 30);
        docker.kind = LogKind::Docker;
        let mut rotated = log("/var/log/none.log.1", 1 << 30);
        rotated.rotated = true;
        let logs = vec![
            log("/var/log/ok.log", 200 << 20),
            log("/var/log/plain.log", 200 << 20),
            log("/var/log/none.log", 300 << 20),
            log("/var/log/bad.log", 150 << 20),
            log("/var/log/fine.log", 150 << 20),
            log("/var/log/quiet.log", 20 << 20),
            grow,
            docker,
            rotated,
        ];
        let debug = "error: /etc/logrotate.d/bad:2 unknown option 'dayly' -- ignoring line\nerror: error opening state file\n";
        let rep = check(&c, &logs, Some(debug));
        assert!(rep.checked && rep.configured);
        let issues = |p: &str| -> Vec<&str> {
            rep.logs
                .iter()
                .find(|l| l.path == p)
                .map(|l| l.issues.iter().map(Issue::label).collect())
                .unwrap_or_else(|| vec!["(not considered)"])
        };
        assert!(issues("/var/log/ok.log").is_empty());
        assert_eq!(
            issues("/var/log/plain.log"),
            ["no compress", "no size limit"]
        );
        assert_eq!(issues("/var/log/none.log"), ["no rule"]);
        assert_eq!(issues("/var/log/bad.log"), ["rule broken"]);
        assert!(
            issues("/var/log/fine.log").is_empty(),
            "the error is in the other block"
        );
        assert_eq!(issues("/var/log/quiet.log"), ["(not considered)"]);
        assert_eq!(issues("/var/log/small-growing.log"), ["no rule"]);
        assert_eq!(
            issues("/var/lib/docker/containers/abc/abc-json.log"),
            ["(not considered)"]
        );
        assert_eq!(issues("/var/log/none.log.1"), ["(not considered)"]);
        assert_eq!(rep.broken.len(), 1);
        assert_eq!(rep.other_errors, ["error opening state file"]);
        assert_eq!(rep.marker("/var/log/none.log"), Some("no rule"));
        assert_eq!(rep.marker("/var/log/bad.log"), Some("rule broken"));
        // Without logrotate -d nothing is called broken.
        let quiet = check(&c, &logs, None);
        assert!(!quiet.checked && quiet.broken.is_empty());
        assert!(quiet
            .logs
            .iter()
            .all(|l| !l.issues.iter().any(|i| matches!(i, Issue::Broken(_)))));
        // Text: short by default, everything with details.
        let short = text(&rep, false);
        assert!(short[0].starts_with("Rotation: "), "{short:?}");
        assert!(short[0].contains("2 no rule") && short[0].contains("1 rule broken"));
        assert!(
            short.iter().any(|l| l.contains("more (--details)")),
            "{short:?}"
        );
        let long = text(&rep, true);
        assert!(long
            .iter()
            .any(|l| l.contains("error: unknown option 'dayly'")));
        let j = json(&rep);
        assert_eq!(j["logs"][0]["path"], "/var/log/none.log");
        assert_eq!(j["logs"][0]["issues"][0], "no rule");
        assert_eq!(j["broken"][0]["line"], 2);
        // Suggestions: a rule to write for the uncovered log, explanations
        // for the rest.
        let s = suggestions_with(&c, &rep, 0);
        let write: Vec<_> = s.iter().filter(|x| x.item.is_some()).collect();
        assert_eq!(write.len(), 2, "none.log and small-growing.log");
        assert!(write
            .iter()
            .all(|x| x.safety == crate::fix::Safety::Caution));
        assert!(s
            .iter()
            .any(|x| x.title.contains("has no compress") && x.item.is_none()));
        assert!(s.iter().any(|x| x.title.contains("fails: unknown option")));
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn proposals_are_full_rules_with_copytruncate_only_for_open_logs() {
        let r = tmp("propose");
        put(&r.join("etc/logrotate.conf"), MAIN);
        std::fs::create_dir_all(r.join("var/log/myapp")).unwrap();
        let c = Config::load(&r);
        let mut l = LogRotation {
            path: "/var/log/myapp/app.log".into(),
            bytes: 200 << 20,
            growing: false,
            protected: false,
            writer: None,
            rule: None,
            copytruncate: false,
            issues: vec![Issue::NoRule],
        };
        let now = 1_798_329_600; // 2026-12-27
        let p = propose(&c, &l, now).unwrap();
        assert_eq!(p.name, "dux-myapp-app");
        assert_eq!(p.path, Path::new("/etc/logrotate.d/dux-myapp-app"));
        assert!(p.content.starts_with(&format!(
            "# written by dux {} on 2026-12-27 for /var/log/myapp/app.log\n",
            env!("CARGO_PKG_VERSION")
        )));
        for d in [
            "daily",
            "rotate 7",
            "compress",
            "delaycompress",
            "missingok",
            "notifempty",
            "maxsize 100M",
        ] {
            assert!(p.content.contains(&format!("    {d}\n")), "{d}");
        }
        assert!(!p.content.contains("copytruncate") && !p.copytruncate);
        assert!(p.notes[0].starts_with("no copytruncate"));
        l.writer = Some("123 myapp".into());
        let p = propose(&c, &l, now).unwrap();
        assert!(p.content.contains("    copytruncate\n") && p.notes[0].contains("123 myapp"));
        // The proposal parses as a rule for that log.
        let mut c2 = Config::default();
        c2.parse(
            Path::new("/x"),
            &p.content,
            &mut Opts::default(),
            0,
            &mut HashSet::new(),
        );
        let rule = c2.rule_for("/var/log/myapp/app.log").unwrap();
        assert!(rule.opts.compress && rule.opts.copytruncate);
        // Never over an existing file, never for patterns or protected logs.
        put(&r.join("etc/logrotate.d/dux-myapp-app"), "x");
        assert!(propose(&c, &l, now)
            .unwrap_err()
            .contains("never overwrites"));
        l.path = "/var/log/*.log".into();
        assert!(propose(&c, &l, now).is_err());
        l.path = "/var/log/auth.log".into();
        l.protected = true;
        assert!(propose(&c, &l, now).is_err());
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn names_are_plain() {
        assert_eq!(rule_name("/var/log/myapp/app.log"), "dux-myapp-app");
        assert_eq!(rule_name("/var/log/app.log"), "dux-app");
        assert_eq!(rule_name("/srv/Web App/logs/out.log"), "dux-out");
        assert_eq!(rule_name("/opt/svc/svc.log"), "dux-svc");
        assert_eq!(rule_name("/opt/x/a.b.c.log"), "dux-x-a-b-c");
        assert_eq!(rule_path_for("app"), Path::new("/etc/logrotate.d/dux-app"));
        assert_eq!(
            rule_path_for("dux-app"),
            Path::new("/etc/logrotate.d/dux-app")
        );
        assert_eq!(ymd(0), "1970-01-01");
        assert_eq!(ymd(951_782_400), "2000-02-29");
    }

    fn ok(_: &Path) -> Result<(), String> {
        Ok(())
    }
    fn fails(_: &Path) -> Result<(), String> {
        Err("error: bad rule".into())
    }

    #[test]
    fn write_verify_and_remove_rules() {
        let r = tmp("write");
        let audit = r.join("audit.log");
        crate::cleanup::set_test_audit_log(Some(audit.clone()));
        let p = r.join("etc/logrotate.d/dux-app");
        let content = format!(
            "{HEADER} 0 on 2026-12-27 for /var/log/app.log\n/var/log/app.log {{\n    daily\n}}\n"
        );
        set_test_verify(Some(ok));
        let item = crate::cleanup::Item {
            level: 2,
            what: "write".into(),
            action: crate::cleanup::Action::Log(crate::logops::LogOp::WriteRule {
                path: p.clone(),
                content: content.clone(),
            }),
            frees: 0,
            provenance: crate::cleanup::Provenance::LogrotateRule,
        };
        assert!(crate::cleanup::check(&item).is_ok());
        crate::cleanup::apply(&item).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), content);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o644
        );
        let log = std::fs::read_to_string(&audit).unwrap();
        assert!(log.contains("write_logrotate_rule") && log.contains("\"phase\":\"result\""));
        // Never over an existing file, also not its own.
        let again = crate::cleanup::apply(&item).unwrap_err();
        assert!(format!("{again:#}").contains("already exists"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), content);
        // No temp file is left behind.
        let left: Vec<_> = std::fs::read_dir(p.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 1, "{left:?}");
        // Removing: only dux's own.
        let rm = crate::cleanup::Item {
            action: crate::cleanup::Action::Log(crate::logops::LogOp::RemoveRule {
                path: p.clone(),
            }),
            ..remove_item(&p)
        };
        crate::cleanup::apply(&rm).unwrap();
        assert!(!p.exists());
        let theirs = r.join("etc/logrotate.d/dux-theirs");
        std::fs::write(&theirs, "/var/log/x {\n}\n").unwrap();
        let rm = crate::cleanup::Item {
            action: crate::cleanup::Action::Log(crate::logops::LogOp::RemoveRule {
                path: theirs.clone(),
            }),
            ..remove_item(&theirs)
        };
        assert!(
            format!("{:#}", crate::cleanup::apply(&rm).unwrap_err()).contains("not written by dux")
        );
        assert!(theirs.exists());
        let other = r.join("etc/logrotate.d/nginx");
        std::fs::write(&other, format!("{HEADER}\n")).unwrap();
        assert!(check_remove(&other).is_err(), "not a dux- name");
        // A rule that fails logrotate -d is removed again and reported.
        set_test_verify(Some(fails));
        let bad = crate::cleanup::Item {
            action: crate::cleanup::Action::Log(crate::logops::LogOp::WriteRule {
                path: r.join("etc/logrotate.d/dux-bad"),
                content: content.clone(),
            }),
            ..item.clone()
        };
        let e = format!("{:#}", crate::cleanup::apply(&bad).unwrap_err());
        assert!(
            e.contains("failed logrotate -d") && e.contains("removed again"),
            "{e}"
        );
        assert!(!r.join("etc/logrotate.d/dux-bad").exists());
        // Text without the header, with a script, or outside logrotate.d is refused.
        set_test_verify(Some(ok));
        assert!(check_write(&r.join("etc/logrotate.d/dux-x"), "/var/log/x {\n}\n").is_err());
        assert!(check_write(
            &r.join("etc/logrotate.d/dux-x"),
            &format!("{HEADER}\n/var/log/x {{\n postrotate\n  rm -rf /\n endscript\n}}\n")
        )
        .is_err());
        assert!(check_write(&r.join("etc/dux-x"), &content).is_err());
        assert!(check_write(&r.join("etc/logrotate.d/dux-a.b"), &content).is_err());
        set_test_verify(None);
        crate::cleanup::set_test_audit_log(None);
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn real_logrotate_accepts_a_proposal() {
        // Only where logrotate is installed; -d changes nothing.
        if crate::util::which("logrotate").is_none() {
            return;
        }
        let r = tmp("reallr");
        std::fs::create_dir_all(r.join("var/log/app")).unwrap();
        std::fs::write(r.join("var/log/app/app.log"), "x\n").unwrap();
        let c = Config::load(&r);
        let l = LogRotation {
            path: r.join("var/log/app/app.log").to_string_lossy().into_owned(),
            bytes: 200 << 20,
            growing: false,
            protected: false,
            writer: Some("1 app".into()),
            rule: None,
            copytruncate: false,
            issues: vec![Issue::NoRule],
        };
        let p = propose(&c, &l, 0).unwrap();
        let f = r.join("rule");
        std::fs::write(&f, &p.content).unwrap();
        let res = verify(&f);
        // A temp folder others may write needs `su`; propose added it.
        assert!(res.is_ok(), "{res:?}\n{}", p.content);
        std::fs::remove_dir_all(&r).unwrap();
    }
}
