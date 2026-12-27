//! `dux biggest`, `dux logs` and `dux pp`: answers built on one fast walk.

use crate::cleanup::{Action, Item};
use crate::util::CommandExt;
use crate::walker::{self, DirNode, FileView, FoundFile, Tree, WalkOptions};
use anyhow::Result;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;

/// uid -> user name, from /etc/passwd.
pub fn users() -> HashMap<u32, String> {
    std::fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some((f.get(2)?.parse().ok()?, f.first()?.to_string()))
        })
        .collect()
}

/// (dev, ino) of every open regular file -> "pid name".
pub fn open_file_owners() -> HashMap<(u64, u64), String> {
    let mut out = HashMap::new();
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return out;
    };
    for p in procs.flatten() {
        let pid = p.file_name().to_string_lossy().into_owned();
        if !pid.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let comm = std::fs::read_to_string(p.path().join("comm"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let Ok(fds) = std::fs::read_dir(p.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(m) = std::fs::metadata(fd.path()) {
                if m.is_file() {
                    out.entry((m.dev(), m.ino()))
                        .or_insert_with(|| format!("{pid} {comm}"));
                }
            }
        }
    }
    out
}

pub fn age_text(mtime: i64, now: i64) -> String {
    let d = (now - mtime).max(0);
    match d {
        0..=3599 => format!("{}m", d / 60),
        3600..=86_399 => format!("{}h", d / 3600),
        _ => format!("{}d", d / 86_400),
    }
}

// ---------------------------------------------------------------- biggest

pub struct Biggest {
    pub tree: Tree,
    pub files: Vec<FoundFile>,
    /// Set when this came from the sentinel's snapshot (its walk start).
    pub snapshot_at: Option<i64>,
}

#[cfg(test)]
pub fn biggest(root: &str, threads: usize, n: usize, min_bytes: u64) -> Result<Biggest> {
    biggest_aged(root, threads, n, min_bytes, Default::default())
}

/// `biggest` limited to files whose age (mtime) passes `age`; the filter
/// runs before the top-N cut, so N old files are listed when they exist.
pub fn biggest_aged(
    root: &str,
    threads: usize,
    n: usize,
    min_bytes: u64,
    age: crate::agefilter::AgeFilter,
) -> Result<Biggest> {
    let now0 = crate::util::now_secs();
    let opts = WalkOptions {
        filter: Some(Box::new(move |f: &FileView| {
            f.bytes >= min_bytes && age.matches(f.mtime, now0)
        })),
        max_found: 500_000,
        progress: None,
        ..Default::default()
    };
    // The snapshot holds every file of 50 MiB and more (spec CACHE-3).
    let now = crate::util::now_secs();
    let (tree, mut files, snapshot_at) = match (min_bytes >= 50 << 20)
        .then(|| crate::cache::load(root, now))
        .flatten()
    {
        Some(c) => {
            let files = c
                .found
                .into_iter()
                .filter(|f| f.bytes >= min_bytes && age.matches(f.mtime, now))
                .collect();
            (c.tree, files, Some(c.at))
        }
        None => {
            let (t, f) = walker::walk_with(root, threads, opts)?;
            (t, f, None)
        }
    };
    files.sort_by_key(|f| std::cmp::Reverse(f.bytes));
    files.truncate(n);
    Ok(Biggest {
        tree,
        files,
        snapshot_at,
    })
}

// ---------------------------------------------------------------- logs

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogKind {
    System,
    Docker,
    App,
}

impl LogKind {
    pub fn label(self) -> &'static str {
        match self {
            LogKind::System => "system",
            LogKind::Docker => "docker",
            LogKind::App => "app",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LogFile {
    pub path: String,
    pub bytes: u64,
    pub mtime: i64,
    pub kind: LogKind,
    pub rotated: bool,
    pub protected: bool,
    pub per_min: Option<f64>,
    pub writer: Option<String>,
    /// systemd unit of the writing process, e.g. "myapp.service".
    pub service: Option<String>,
    pub container: Option<String>,
}

/// The systemd service a process belongs to, from /proc/<pid>/cgroup.
pub fn service_of(pid: &str) -> Option<String> {
    let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    cg.lines()
        .flat_map(|l| l.rsplit(':').next().unwrap_or("").split('/'))
        .rfind(|u| u.ends_with(".service") && !u.starts_with("user@"))
        .map(str::to_string)
}

/// Is this file a log, by name or location?
pub fn is_log(dir: &[u8], name: &[u8]) -> bool {
    let n = String::from_utf8_lossy(name);
    let d = String::from_utf8_lossy(dir);
    n.ends_with(".log")
        || n.contains(".log.")
        || n.ends_with("_log")
        || n.ends_with(".log.gz")
        || d.starts_with("/var/log")
        || d.contains("/log/")
        || d.contains("/logs/")
        || d.ends_with("/log")
        || d.ends_with("/logs")
}

pub fn classify_log(path: &str) -> LogKind {
    if path.contains("/docker/containers/") && path.ends_with("-json.log") {
        LogKind::Docker
    } else if path.starts_with("/var/log/") {
        LogKind::System
    } else {
        LogKind::App
    }
}

pub fn container_name(path: &str) -> Option<String> {
    let id = path.split("/containers/").nth(1)?.split('/').next()?;
    let cfg = std::fs::read_to_string(format!(
        "{}/containers/{id}/config.v2.json",
        path.split("/containers/").next()?
    ))
    .ok()?;
    let v: serde_json::Value = serde_json::from_str(&cfg).ok()?;
    Some(v["Name"].as_str()?.trim_start_matches('/').to_string())
}

pub struct LogReport {
    pub journal_bytes: Option<u64>,
    pub logs: Vec<LogFile>,
    pub walk_seconds: f64,
    /// Set when this came from the sentinel's snapshot (its walk start).
    pub snapshot_at: Option<i64>,
}

impl LogReport {
    pub fn rotated_total(&self) -> u64 {
        self.logs
            .iter()
            .filter(|l| l.rotated)
            .map(|l| l.bytes)
            .sum()
    }
}

/// Classify found log files: kind, rotated, protected, writer, container.
pub fn logs_from_found(found: Vec<FoundFile>) -> Vec<LogFile> {
    let owners = open_file_owners();
    let mut logs: Vec<LogFile> = found
        .into_iter()
        .map(|f| {
            let name = f.path.rsplit('/').next().unwrap_or("").to_string();
            let rel = f.path.strip_prefix("/var/log/").unwrap_or(&f.path);
            let kind = classify_log(&f.path);
            LogFile {
                rotated: crate::cleanup::rotated_base(&name).is_some(),
                protected: crate::cleanup::is_protected(std::path::Path::new(rel)),
                writer: owners.get(&(f.dev, f.ino)).cloned(),
                service: owners
                    .get(&(f.dev, f.ino))
                    .and_then(|w| service_of(w.split(' ').next().unwrap_or(""))),
                container: (kind == LogKind::Docker)
                    .then(|| container_name(&f.path))
                    .flatten(),
                kind,
                bytes: f.bytes,
                mtime: f.mtime,
                path: f.path,
                per_min: None,
            }
        })
        .collect();
    logs.sort_by_key(|l| std::cmp::Reverse(l.bytes));
    logs
}

/// Find every log of at least `min_bytes` on `root`'s filesystem, then sample
/// the growth of the largest active ones for `sample_secs`.
pub fn logs(root: &str, threads: usize, min_bytes: u64, sample_secs: u64) -> Result<LogReport> {
    let opts = WalkOptions {
        filter: Some(Box::new(move |f: &FileView| {
            f.bytes >= min_bytes && is_log(f.dir, f.name)
        })),
        max_found: 200_000,
        progress: None,
        ..Default::default()
    };
    // The snapshot holds every log of 10 MiB and more (spec CACHE-3).
    let now = crate::util::now_secs();
    let (tree, found, snapshot_at) = match (min_bytes >= 10 << 20)
        .then(|| crate::cache::load(root, now))
        .flatten()
    {
        Some(c) => {
            let found = c
                .found
                .into_iter()
                .filter(|f| {
                    let (dir, name) = f.path.rsplit_once('/').unwrap_or(("", &f.path));
                    f.bytes >= min_bytes && is_log(dir.as_bytes(), name.as_bytes())
                })
                .collect();
            (c.tree, found, Some(c.at))
        }
        None => {
            let (t, f) = walker::walk_with(root, threads, opts)?;
            (t, f, None)
        }
    };
    let mut logs = logs_from_found(found);

    if sample_secs > 0 {
        let watch: Vec<usize> = logs
            .iter()
            .enumerate()
            .filter(|(_, l)| !l.rotated)
            .map(|(i, _)| i)
            .take(40)
            .collect();
        let before: Vec<Option<u64>> = watch
            .iter()
            .map(|&i| std::fs::metadata(&logs[i].path).ok().map(|m| m.len()))
            .collect();
        std::thread::sleep(std::time::Duration::from_secs(sample_secs));
        for (k, &i) in watch.iter().enumerate() {
            if let (Some(b), Ok(m)) = (before[k], std::fs::metadata(&logs[i].path)) {
                logs[i].per_min =
                    Some(m.len().saturating_sub(b) as f64 * 60.0 / sample_secs as f64);
            }
        }
    }
    let journal_bytes = (root == "/").then(crate::cleanup::journal_usage).flatten();
    Ok(LogReport {
        journal_bytes,
        logs,
        walk_seconds: tree.stats.seconds,
        snapshot_at,
    })
}

// ---------------------------------------------------------------- projects

/// Build output and dependency folders that rebuild themselves.
pub const ARTIFACTS: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    "venv",
    "dist",
    "build",
    ".next",
    ".nuxt",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".gradle",
    ".tox",
    ".parcel-cache",
    ".turbo",
    ".angular",
    "coverage",
    ".cache",
    "_build",
    ".build",
    ".terraform",
    ".svelte-kit",
    ".output",
    ".vite",
    "storybook-static",
    ".nyc_output",
    ".ruff_cache",
    ".hypothesis",
    ".nox",
    ".stack-work",
    "dist-newstyle",
    ".zig-cache",
    "zig-cache",
    ".dart_tool",
];

/// Build output that only counts as such next to a matching project file
/// (spec A8.2): `vendor` for PHP always and for Go when git does not track
/// it; `bin` and `obj` for .NET.
pub fn conditional_artifact(name: &str, parent_markers: u16, parent: &str) -> bool {
    use crate::walker::{MARK_DOTNET, MARK_GO, MARK_PHP};
    match name {
        "bin" | "obj" => parent_markers & MARK_DOTNET != 0,
        ".pulumi" => parent_markers & crate::walker::MARK_PULUMI != 0,
        "deps" => parent_markers & crate::walker::MARK_ELIXIR != 0,
        "CMakeFiles" => parent_markers & crate::walker::MARK_CMAKE != 0,
        n if n.starts_with("cmake-build-") => parent_markers & crate::walker::MARK_CMAKE != 0,
        n if n.ends_with(".egg-info") => parent_markers & crate::walker::MARK_PYTHON != 0,
        "vendor" => {
            parent_markers & MARK_PHP != 0
                || (parent_markers & MARK_GO != 0 && git_tracks(parent, "vendor") == Some(false))
        }
        _ => false,
    }
}

/// Does git track anything under `dir/rel`? None when it cannot tell (no
/// git binary); Some(false) when `dir` is not in a repository.
pub fn git_tracks(dir: &str, rel: &str) -> Option<bool> {
    let out = crate::util::command("git")
        .args(["-C", dir, "ls-files", "--", rel])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .capped_output(std::time::Duration::from_secs(10), 8 << 20)
        .ok()?;
    if out.status.success() {
        return Some(!out.stdout.is_empty());
    }
    String::from_utf8_lossy(&out.stderr)
        .contains("not a git repository")
        .then_some(false)
}

/// Marker bits of the files directly in `dir`, read from disk.
pub fn markers_on_disk(dir: &std::path::Path) -> u16 {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .map(|e| crate::walker::marker_for(e.file_name().as_encoded_bytes()))
                .fold(0, |a, b| a | b)
        })
        .unwrap_or(0)
}

/// Never treated as projects: system and package-manager trees.
const NOT_PROJECTS: &[&str] = &[
    "/proc",
    "/sys",
    "/usr",
    "/lib",
    "/lib64",
    "/bin",
    "/sbin",
    "/boot",
    "/snap",
    "/etc",
    "/dev",
    "/run",
    "/var/lib",
    "/var/cache",
    "/tmp",
    "/var/tmp",
    "/dev/shm",
    "/root/.cargo",
    "/root/.rustup",
    "/root/go/pkg",
];

#[derive(Clone, Debug)]
pub struct Project {
    pub path: String,
    pub kinds: Vec<&'static str>,
    pub total: u64,
    pub artifacts: u64,
    pub artifact_dirs: Vec<(String, u64)>,
    pub git: u64,
    pub last_activity: i64,
    /// From the manifest (package.json, Cargo.toml, go.mod...), else the folder name.
    pub name: String,
    pub description: String,
    pub branch: Option<String>,
    /// Git remote with any credentials removed.
    pub remote: Option<String>,
    /// Marker folders inside the project (ui/, backend/, a nested clone):
    /// parts of it, never projects of their own.
    pub components: Vec<Component>,
}

/// A part of a project: a folder below its root with its own project file.
#[derive(Clone, Debug, PartialEq)]
pub struct Component {
    pub path: String,
    pub kinds: Vec<&'static str>,
}

impl Project {
    /// Human-readable type, e.g. "Node.js + Docker Compose (git)".
    pub fn name_or_dir(&self) -> String {
        if self.name.is_empty() {
            self.path
                .rsplit('/')
                .next()
                .unwrap_or(&self.path)
                .to_string()
        } else {
            self.name.clone()
        }
    }

    pub fn type_label(&self) -> String {
        let mut parts: Vec<&str> = self
            .kinds
            .iter()
            .filter(|k| **k != "git")
            .map(|k| match *k {
                "node" => "Node.js",
                "rust" => "Rust",
                "go" => "Go",
                "python" => "Python",
                "php" => "PHP",
                "ruby" => "Ruby",
                "java" => "Java",
                ".net" => ".NET",
                "c/c++" => "C/C++",
                "compose" => "Docker Compose",
                "dart" => "Flutter/Dart",
                "elixir" => "Elixir",
                "swift" => "Swift",
                "terraform" => "Terraform",
                "pulumi" => "Pulumi",
                other => other,
            })
            .collect();
        if parts.is_empty() {
            parts.push("Git repository");
        }
        let mut s = parts.join(" + ");
        if self.kinds.contains(&"git") && s != "Git repository" {
            s.push_str(" (git)");
        }
        s
    }

    pub fn source(&self) -> u64 {
        self.total.saturating_sub(self.artifacts + self.git)
    }
}

pub fn kinds(m: u16) -> Vec<&'static str> {
    use crate::walker::*;
    let all = [
        (MARK_NODE, "node"),
        (MARK_RUST, "rust"),
        (MARK_GO, "go"),
        (MARK_PYTHON, "python"),
        (MARK_PHP, "php"),
        (MARK_RUBY, "ruby"),
        (MARK_JAVA, "java"),
        (MARK_DOTNET, ".net"),
        (MARK_CMAKE, "c/c++"),
        (MARK_COMPOSE, "compose"),
        (MARK_DART, "dart"),
        (MARK_ELIXIR, "elixir"),
        (MARK_SWIFT, "swift"),
        (MARK_TERRAFORM, "terraform"),
        (MARK_PULUMI, "pulumi"),
        (MARK_GIT, "git"),
    ];
    all.iter()
        .filter(|(b, _)| m & b != 0)
        .map(|(_, n)| *n)
        .collect()
}

/// Newest change in a subtree, ignoring build output and .git (those change
/// when tools run, not when people work).
fn activity(n: &DirNode) -> i64 {
    n.children
        .iter()
        .filter(|c| c.name != ".git" && !ARTIFACTS.contains(&c.name.as_str()))
        .map(activity)
        .fold(n.own_change, i64::max)
}

/// Folders that hold test data, samples or someone else's code: never a
/// project root, nor anything inside them. Their marker files describe
/// fixtures, not projects.
pub const NEVER_ROOT: &[&str] = &[
    "fixtures",
    "testdata",
    "test-data",
    "examples",
    "example",
    "samples",
    "__fixtures__",
    "node_modules",
    "vendor",
    "third_party",
];

/// Test data and samples: their build-looking folders are data, never
/// offered as build output.
const FIXTURE_DIRS: &[&str] = &[
    "fixtures",
    "testdata",
    "test-data",
    "examples",
    "example",
    "samples",
    "__fixtures__",
];

fn collect_artifacts(n: &DirNode, path: &str, depth: usize, out: &mut Vec<(String, u64)>) {
    for c in &n.children {
        artifacts_in_child(n, path, c, depth, out);
    }
}

/// Build output at or below `c`, a child of `n` (at `path`).
fn artifacts_in_child(
    n: &DirNode,
    path: &str,
    c: &DirNode,
    depth: usize,
    out: &mut Vec<(String, u64)>,
) {
    let p = format!("{path}/{}", c.name);
    // .pulumi may hold the only copy of a stack's state: offered apart,
    // as RISKY with its warning (catalog::pulumi_suggestions), never as
    // plain build output.
    // Generic names (dist, build, bin...) are build output only right next
    // to their project file; deep under assets/ they are vendored code.
    const GENERIC: &[&str] = &[
        "dist", "build", "_build", ".build", "out", "target", "coverage", "bin", "obj", "vendor",
        "deps", ".cache",
    ];
    let generic_ok = !GENERIC.contains(&c.name.as_str()) || n.markers != 0;
    if c.name != ".pulumi"
        && generic_ok
        && (ARTIFACTS.contains(&c.name.as_str()) || conditional_artifact(&c.name, n.markers, path))
    {
        out.push((p, c.total_bytes));
    } else if c.name != ".git" && !FIXTURE_DIRS.contains(&c.name.as_str()) && depth < 6 {
        collect_artifacts(c, &p, depth + 1, out);
    }
}

/// A home folder: /root or /home/<user>.
fn is_home(path: &str) -> bool {
    path == "/root" || (path.starts_with("/home/") && path.matches('/').count() == 2)
}

/// Inside a tool's own cache (~/.npm/_npx/...) or a hidden folder of a home.
fn in_tool_cache(path: &str) -> bool {
    [
        "/.npm/",
        "/.cache/",
        "/.cargo/",
        "/.rustup/",
        "/go/pkg/mod/",
        "/.local/",
        "/.nvm/",
        "/.pyenv/",
    ]
    .iter()
    .any(|c| format!("{path}/").contains(c))
        || in_home_dot_dir(path)
}

/// A real git checkout: a `.git` file (worktree, submodule) or a `.git`
/// folder with a HEAD. An empty `.git` folder is not a repository.
pub fn real_git(path: &str) -> bool {
    let g = std::path::Path::new(path).join(".git");
    match std::fs::symlink_metadata(&g) {
        Ok(m) if m.is_file() => true,
        Ok(m) if m.is_dir() => g.join("HEAD").is_file(),
        _ => false,
    }
}

/// Find projects (spec A8):
/// 1. A folder with a real git checkout (`.git` folder or file) is one
///    project, even a home folder; never `/` itself.
/// 2. Without git: the top-most folder with a project file on each branch;
///    home, top-level, system and temp folders never count.
/// 3. Never a root: fixtures, test data, examples, samples, node_modules,
///    vendor, third_party, tool caches, and anything inside them.
///
/// Marker folders inside a project (ui/, backend/, a nested git clone or
/// submodule) are its components, not projects of their own. System and
/// temp folders count only when the walk itself was started inside one of
/// them (`dux projects /tmp/build` asks for exactly that).
pub fn projects(tree: &Tree) -> Vec<Project> {
    projects_with(tree, &real_git)
}

pub(crate) fn projects_with(tree: &Tree, is_git: &dyn Fn(&str) -> bool) -> Vec<Project> {
    use crate::walker::MARK_GIT;
    let mut out = Vec::new();
    fn under(path: &str, x: &str) -> bool {
        path == x || path.starts_with(&format!("{x}/"))
    }
    struct Ctx<'a> {
        root: &'a str,
        is_git: &'a dyn Fn(&str) -> bool,
    }
    /// Marker bits of a folder, with the git bit only for a real checkout.
    /// `probe`: also look on disk where the tree has no git bit, for a home
    /// or a marker folder (snapshots written before `.git` files were
    /// marked miss worktree checkouts).
    fn bits(n: &DirNode, path: &str, cx: &Ctx, probe: bool) -> u16 {
        let maybe = n.markers & MARK_GIT != 0 || (probe && (n.markers != 0 || is_home(path)));
        let git = if maybe && path != "/" && (cx.is_git)(path) {
            MARK_GIT
        } else {
            0
        };
        (n.markers & !MARK_GIT) | git
    }
    fn skipped(n: &DirNode, path: &str, cx: &Ctx) -> bool {
        (NOT_PROJECTS
            .iter()
            .any(|x| under(path, x) && !under(cx.root, x)))
            || (path != cx.root
                && (ARTIFACTS.contains(&n.name.as_str()) || NEVER_ROOT.contains(&n.name.as_str())))
            || in_tool_cache(path)
    }
    /// Every marker folder below a project: its components.
    fn components(
        n: &DirNode,
        path: &str,
        top_home: bool,
        depth: usize,
        cx: &Ctx,
        comps: &mut Vec<(String, u16)>,
        arts: &mut Vec<(String, u64)>,
    ) {
        if depth > 4096 {
            return;
        }
        for c in &n.children {
            if c.name == ".git" || (top_home && depth == 0 && c.name.starts_with('.')) {
                continue;
            }
            let p = format!("{path}/{}", c.name);
            if skipped(c, &p, cx) {
                continue;
            }
            let m = bits(c, &p, cx, false);
            if m != 0 {
                comps.push((p.clone(), m));
                collect_artifacts(c, &p, 0, arts);
            }
            components(c, &p, top_home, depth + 1, cx, comps, arts);
        }
    }
    fn build(n: &DirNode, path: &str, own: u16, cx: &Ctx) -> Project {
        let home = is_home(path);
        // A home that is a git checkout: its hidden folders (.cache, .npm,
        // .vscode-server...) belong to apps, not to the project.
        let member = |c: &&DirNode| !(home && c.name.starts_with('.') && c.name != ".git");
        let mut arts = Vec::new();
        for c in n.children.iter().filter(member) {
            artifacts_in_child(n, path, c, 0, &mut arts);
        }
        let mut comps = Vec::new();
        components(n, path, home, 0, cx, &mut comps, &mut arts);
        // Build output found both from the root and from a component, or
        // inside another one, counts once.
        arts.sort();
        arts.dedup_by(|b, a| b.0 == a.0 || b.0.starts_with(&format!("{}/", a.0)));
        arts.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
        let all = comps.iter().fold(own, |a, (_, m)| a | m);
        let hidden: u64 = n
            .children
            .iter()
            .filter(|c| !member(c))
            .map(|c| c.total_bytes)
            .sum();
        Project {
            path: path.to_string(),
            kinds: kinds(all),
            total: n.total_bytes.saturating_sub(hidden),
            artifacts: arts.iter().map(|(_, b)| *b).sum(),
            git: n
                .children
                .iter()
                .find(|c| c.name == ".git")
                .map_or(0, |g| g.total_bytes),
            last_activity: n
                .children
                .iter()
                .filter(member)
                .filter(|c| c.name != ".git" && !ARTIFACTS.contains(&c.name.as_str()))
                .map(activity)
                .fold(n.own_change, i64::max),
            artifact_dirs: arts,
            components: comps
                .into_iter()
                .map(|(p, m)| Component {
                    path: p,
                    kinds: kinds(m),
                })
                .collect(),
            name: String::new(),
            description: String::new(),
            branch: None,
            remote: None,
        }
    }
    fn rec(n: &DirNode, path: &str, depth_n: usize, cx: &Ctx, out: &mut Vec<Project>) {
        // A pathologically deep tree must not overflow the stack.
        if depth_n > 4096 || skipped(n, path, cx) {
            return;
        }
        let m = bits(n, path, cx, true);
        // Top-level folders (/srv, /opt...) and home folders count only as
        // git checkouts.
        let depth = path.matches('/').count();
        let plain = m & !MARK_GIT != 0 && path != "/" && depth >= 2 && !is_home(path);
        if m & MARK_GIT != 0 || plain {
            out.push(build(n, path, m, cx));
            return;
        }
        for c in &n.children {
            let p = if path == "/" {
                format!("/{}", c.name)
            } else {
                format!("{path}/{}", c.name)
            };
            rec(c, &p, depth_n + 1, cx, out);
        }
    }
    // `dux pp .` walks "."; judge depth and exclusions on the absolute path.
    let abs = std::path::absolute(&tree.root_path)
        .map(|p| crate::protect::normalize(&p.to_string_lossy()))
        .unwrap_or_else(|_| tree.root_path.clone());
    let root = abs.trim_end_matches('/');
    let root = if root.is_empty() { "/" } else { root };
    let cx = Ctx { root, is_git };
    rec(&tree.root, root, 0, &cx, &mut out);
    out.sort_by_key(|p| std::cmp::Reverse(p.total));
    for p in &mut out {
        fill_details(p);
    }
    out
}

/// The folder a project is listed under: the nearest folder above it that
/// holds two or more projects (copies side by side, a folder of clones),
/// else its parent folder. One entry per project, in the same order.
pub fn project_groups(projects: &[Project]) -> Vec<String> {
    fn parent(p: &str) -> &str {
        match p.rfind('/') {
            Some(0) => "/",
            Some(i) => &p[..i],
            None => "/",
        }
    }
    let mut count: HashMap<&str, usize> = HashMap::new();
    for p in projects {
        let mut a = p.path.as_str();
        while a != "/" {
            a = parent(a);
            *count.entry(a).or_default() += 1;
        }
    }
    projects
        .iter()
        .map(|p| {
            let mut a = parent(&p.path);
            while a != "/" {
                if count.get(a).copied().unwrap_or(0) >= 2 {
                    return a.to_string();
                }
                a = parent(a);
            }
            // Nothing shares a folder with it: its own parent.
            parent(&p.path).to_string()
        })
        .collect()
}

/// Remove user:password@ or token@ from a remote URL.
pub fn redact_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let end = rest.find('/').unwrap_or(rest.len());
            match rest[..end].rfind('@') {
                Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
                None => url.to_string(),
            }
        }
        None => url.to_string(),
    }
}

pub(crate) fn toml_value(text: &str, section: &str, key: &str) -> Option<String> {
    let mut in_sec = section.is_empty();
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_sec = l == format!("[{section}]");
            continue;
        }
        if in_sec {
            if let Some((k, v)) = l.split_once('=') {
                if k.trim() == key {
                    return Some(v.trim().trim_matches('"').trim_matches('\'').to_string());
                }
            }
        }
    }
    None
}

/// Read the project's name, description, git branch and remote from disk.
/// Read a small regular file without blocking: FIFOs, devices and other
/// special files are skipped, and at most `max` bytes are read.
pub fn read_small(path: &std::path::Path, max: u64) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > max {
        return None;
    }
    let mut out = String::new();
    f.take(max).read_to_string(&mut out).ok()?;
    Some(out)
}

/// Join git-config backslash-newline continuations into logical lines.
pub(crate) fn git_config_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in text.lines() {
        if let Some(head) = line.strip_suffix('\\') {
            cur.push_str(head);
            continue;
        }
        cur.push_str(line);
        out.push(std::mem::take(&mut cur));
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A hidden folder in a home (~/.opencode, ~/.vscode-server...) belongs to an
/// app: its node_modules are the app's own plugins, not a project's output.
fn in_home_dot_dir(path: &str) -> bool {
    let rest = if let Some(r) = path.strip_prefix("/root/") {
        r
    } else if let Some(r) = path.strip_prefix("/home/") {
        match r.split_once('/') {
            Some((_, r)) => r,
            None => return false,
        }
    } else {
        return false;
    };
    rest.starts_with('.')
}

pub fn fill_details(p: &mut Project) {
    let dir = std::path::Path::new(&p.path);
    let read = |f: &str| read_small(&dir.join(f), 1 << 20);
    if let Some(t) = read("package.json") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
            p.name = v["name"].as_str().unwrap_or("").to_string();
            p.description = v["description"].as_str().unwrap_or("").to_string();
        }
    }
    if p.name.is_empty() {
        if let Some(t) = read("Cargo.toml") {
            p.name = toml_value(&t, "package", "name").unwrap_or_default();
            p.description = toml_value(&t, "package", "description").unwrap_or_default();
        }
    }
    if p.name.is_empty() {
        if let Some(t) = read("pyproject.toml") {
            p.name = toml_value(&t, "project", "name")
                .or_else(|| toml_value(&t, "tool.poetry", "name"))
                .unwrap_or_default();
            p.description = toml_value(&t, "project", "description").unwrap_or_default();
        }
    }
    if p.name.is_empty() {
        if let Some(t) = read("go.mod") {
            p.name = t
                .lines()
                .find_map(|l| l.strip_prefix("module "))
                .unwrap_or("")
                .trim()
                .to_string();
        }
    }
    if p.name.is_empty() {
        if let Some(t) = read("composer.json") {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                p.name = v["name"].as_str().unwrap_or("").to_string();
                p.description = v["description"].as_str().unwrap_or("").to_string();
            }
        }
    }
    if p.name.is_empty() {
        p.name = p.path.rsplit('/').next().unwrap_or("").to_string();
    }
    if let Some(head) = read(".git/HEAD") {
        p.branch = Some(
            head.trim()
                .strip_prefix("ref: refs/heads/")
                .unwrap_or("(detached)")
                .to_string(),
        );
    }
    if let Some(cfg) = read(".git/config") {
        let mut in_origin = false;
        for line in git_config_lines(&cfg) {
            let l = line.trim();
            if l.starts_with('[') {
                in_origin = l == "[remote \"origin\"]";
            } else if in_origin {
                if let Some(u) = l
                    .strip_prefix("url")
                    .and_then(|r| r.trim_start().strip_prefix('='))
                {
                    p.remote = Some(redact_url(u.trim().trim_matches('"')));
                }
            }
        }
    }
    // Manifests are untrusted text: no control characters, bounded length.
    p.name = clean_text(&p.name, 60);
    p.description = clean_text(&p.description, 200);
    p.branch = p.branch.as_deref().map(|b| clean_text(b, 60));
    p.remote = p.remote.as_deref().map(|r| clean_text(r, 200));
}

/// Make text safe for one terminal line: control characters become spaces,
/// and it is cut to `max` characters (with an ellipsis).
pub fn clean_text(s: &str, max: usize) -> String {
    let t: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let t = t.trim();
    if t.chars().count() > max {
        let mut cut: String = t.chars().take(max.saturating_sub(1)).collect();
        cut.push('…');
        cut
    } else {
        t.to_string()
    }
}

/// Well-known application data folders and every folder under /opt, /srv, /home.
pub fn apps(tree: &Tree) -> Vec<(String, String, u64, i64)> {
    const KNOWN: &[(&str, &str)] = &[
        ("var/lib/mysql", "MySQL / MariaDB"),
        ("var/lib/postgresql", "PostgreSQL"),
        ("var/lib/redis", "Redis"),
        ("var/lib/mongodb", "MongoDB"),
        ("var/lib/elasticsearch", "Elasticsearch"),
        ("var/lib/clickhouse", "ClickHouse"),
        ("var/lib/docker", "Docker"),
        ("var/lib/containerd", "containerd"),
        ("var/lib/snapd", "Snap packages"),
        ("var/lib/flatpak", "Flatpak"),
        ("var/www", "web root"),
        ("var/lib/apt", "apt package lists"),
        ("var/cache", "system caches"),
        ("var/log", "system logs"),
        ("var/lib/xgs", "XGenStack agent"),
        ("var/lib/libvirt", "libvirt VMs"),
        ("var/lib/lxd", "LXD"),
        ("var/mail", "mail"),
        ("var/spool", "spools"),
    ];
    if tree.root_path != "/" {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (rel, name) in KNOWN {
        if let Some(n) = tree.root.find(rel) {
            out.push((
                name.to_string(),
                format!("/{rel}"),
                n.total_bytes,
                n.newest_change,
            ));
        }
    }
    for top in ["opt", "srv", "home"] {
        if let Some(t) = tree.root.find(top) {
            for c in &t.children {
                let label = if top == "home" {
                    format!("home of {}", c.name)
                } else {
                    c.name.to_string()
                };
                out.push((
                    label,
                    format!("/{top}/{}", c.name),
                    c.total_bytes,
                    c.newest_change,
                ));
            }
        }
    }
    if let Some(r) = tree.root.find("root") {
        out.push((
            "home of root".into(),
            "/root".into(),
            r.total_bytes,
            r.newest_change,
        ));
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.2));
    out
}

/// Does a `pp_plan` title say the project has been idle at least `days`?
pub fn idle_at_least(title: &str, days: u64) -> bool {
    title
        .rsplit("idle ")
        .next()
        .filter(|_| title.contains("idle "))
        .and_then(|s| s.split(' ').next())
        .and_then(|n| n.parse::<u64>().ok())
        .is_some_and(|n| n >= days)
}

/// What a build-output folder is, by its name.
pub fn artifact_kind(name: &str) -> &'static str {
    match name {
        "node_modules" => "npm packages, rebuilt by npm install",
        "target" => "build output, rebuilt by cargo or maven",
        ".venv" | "venv" => "Python virtualenv, rebuilt from requirements",
        "dist" | "build" | "_build" | ".build" => "build output",
        ".next" | ".nuxt" | ".angular" | ".turbo" | ".parcel-cache" => "framework build cache",
        "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".tox" => "Python cache",
        ".gradle" => "Gradle cache",
        "coverage" => "test coverage report",
        ".cache" => "tool cache",
        ".terraform" => "Terraform providers and modules, rebuilt by terraform init",
        "vendor" => "dependencies, rebuilt by composer/go mod vendor",
        "bin" | "obj" => ".NET build output",
        _ => "build output",
    }
}

/// Remove build output in projects idle for at least `stale_days`.
pub fn pp_plan(projects: &[Project], stale_days: u64, now: i64) -> Vec<Item> {
    let mut items = Vec::new();
    for p in projects {
        let idle = (now - p.last_activity).max(0) as u64 / 86_400;
        if idle < stale_days {
            continue;
        }
        for (dir, bytes) in &p.artifact_dirs {
            // A folder git tracks files in is source (vendored or committed
            // build output), never deletable build output.
            if *bytes >= 1 << 20
                && git_tracks(
                    &p.path,
                    dir.strip_prefix(&format!("{}/", p.path)).unwrap_or(dir),
                ) == Some(false)
            {
                items.push(Item {
                    level: 4,
                    what: format!(
                        "{dir} ({}, project {} idle {idle} days)",
                        artifact_kind(dir.rsplit('/').next().unwrap_or("")),
                        p.name_or_dir()
                    ),
                    action: Action::RemoveTree { path: dir.into() },
                    provenance: crate::cleanup::Provenance::ProjectBuildOutput,
                    frees: *bytes,
                });
            }
        }
    }
    items.sort_by_key(|i| std::cmp::Reverse(i.frees));
    items
}

/// A plain name for a file whose path says little: a container's log, an
/// image layer, the swap file. None when the path speaks for itself.
pub fn describe(path: &str) -> Option<String> {
    if path == "/swap.img" || path == "/swapfile" || path.ends_with("/swapfile") {
        return Some("swap file".into());
    }
    if let Some(rest) = path.strip_prefix("/var/lib/docker/containers/") {
        let id = rest.split('/').next().unwrap_or("");
        if path.ends_with("-json.log") {
            let name =
                std::fs::read_to_string(format!("/var/lib/docker/containers/{id}/config.v2.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                    .and_then(|v| {
                        v["Name"]
                            .as_str()
                            .map(|n| n.trim_start_matches('/').to_string())
                    });
            return Some(match name {
                Some(n) => format!("log of container {n}"),
                None => format!("log of container {}", &id[..id.len().min(12)]),
            });
        }
    }
    if path.contains("/io.containerd.snapshotter.") || path.starts_with("/var/lib/docker/overlay2/")
    {
        return Some("inside a container or image layer".into());
    }
    if path.contains("/io.containerd.content.v1.content/blobs/") {
        return Some("downloaded image layer (containerd)".into());
    }
    if path.starts_with("/var/lib/containers/storage/") {
        return Some("Podman image or container layer".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_days_are_read_from_the_title() {
        let t = "/p/build (build output, project p idle 111 days)";
        assert!(idle_at_least(t, 30));
        assert!(!idle_at_least(t, 200));
        assert!(!idle_at_least("/p/build (build output)", 0));
    }

    #[test]
    fn app_folders_in_a_home_are_not_projects() {
        assert!(in_home_dot_dir("/root/.opencode"));
        assert!(in_home_dot_dir("/home/vpn/.opencode/x"));
        assert!(!in_home_dot_dir("/home/vpn/velrix-repo/client"));
        assert!(!in_home_dot_dir("/home/vpn"));
        assert!(!in_home_dot_dir("/srv/.app"));
    }

    #[test]
    fn generic_build_names_count_only_next_to_their_project_file() {
        let d = std::env::temp_dir().join(format!("dux-gen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("app");
        std::fs::create_dir_all(p.join("dist")).unwrap();
        std::fs::create_dir_all(p.join("assets/ag_grid/dist")).unwrap();
        std::fs::create_dir_all(p.join("web/node_modules/x")).unwrap();
        std::fs::write(p.join("package.json"), b"{}").unwrap();
        for f in [
            "dist/a.js",
            "assets/ag_grid/dist/grid.js",
            "web/node_modules/x/i.js",
        ] {
            std::fs::write(p.join(f), vec![1u8; 4096]).unwrap();
        }
        let t = crate::walker::walk(d.to_str().unwrap(), 1).unwrap();
        let pr = projects(&t);
        let dirs: Vec<&str> = pr[0]
            .artifact_dirs
            .iter()
            .map(|(x, _)| x.as_str())
            .collect();
        assert!(dirs.iter().any(|x| x.ends_with("/app/dist")), "{dirs:?}");
        assert!(
            dirs.iter().any(|x| x.ends_with("/web/node_modules")),
            "{dirs:?}"
        );
        assert!(
            !dirs.iter().any(|x| x.contains("ag_grid")),
            "vendored: {dirs:?}"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dux-insight-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(p: &std::path::Path, bytes: usize) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, vec![7u8; bytes]).unwrap();
    }

    #[test]
    fn log_detection() {
        assert!(is_log(b"/srv/app", b"server.log"));
        assert!(is_log(b"/srv/app", b"server.log.3"));
        assert!(is_log(b"/var/log/nginx", b"access"));
        assert!(is_log(b"/opt/x/logs", b"out"));
        assert!(!is_log(b"/srv/app", b"catalog.db"));
        assert_eq!(
            classify_log("/var/lib/docker/containers/ab/ab-json.log"),
            LogKind::Docker
        );
        assert_eq!(classify_log("/var/log/syslog"), LogKind::System);
        assert_eq!(classify_log("/srv/app/x.log"), LogKind::App);
    }

    #[test]
    fn biggest_and_logs_on_a_tree() {
        let d = tmp("big");
        put(&d.join("a/huge.bin"), 3 << 20);
        put(&d.join("a/app.log"), 2 << 20);
        put(&d.join("b/app.log.1"), 1 << 20);
        put(&d.join("b/tiny.log"), 100);
        let b = biggest(d.to_str().unwrap(), 2, 2, 1 << 20).unwrap();
        assert_eq!(b.files.len(), 2);
        assert!(b.files[0].path.ends_with("a/huge.bin"));
        let r = logs(d.to_str().unwrap(), 2, 1 << 20, 0).unwrap();
        let names: Vec<&str> = r
            .logs
            .iter()
            .map(|l| l.path.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(names, vec!["app.log", "app.log.1"]);
        assert!(!r.logs[0].rotated && r.logs[1].rotated);
        assert!(r.logs.iter().all(|l| l.kind == LogKind::App));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn continued_git_config_lines_still_lose_credentials() {
        let cfg = "[remote \"origin\"]\n    url = https://user:secret\\\n@github.com/o/r.git\n";
        let lines = git_config_lines(cfg);
        let url = lines
            .iter()
            .find_map(|l| {
                l.trim()
                    .strip_prefix("url")
                    .and_then(|r| r.trim_start().strip_prefix('='))
            })
            .unwrap();
        let r = redact_url(url.trim());
        assert!(!r.contains("secret"), "{r}");
        assert!(r.contains("github.com/o/r.git"), "{r}");
    }

    #[test]
    fn special_manifest_files_are_skipped_without_blocking() {
        let d = std::env::temp_dir().join(format!("dux-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let fifo = d.join("package.json");
        let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: c is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        assert!(
            read_small(&fifo, 1 << 20).is_none(),
            "a FIFO must not block or be read"
        );
        std::fs::write(d.join("big.json"), vec![b' '; 2 << 20]).unwrap();
        assert!(read_small(&d.join("big.json"), 1 << 20).is_none());
        std::fs::write(d.join("ok.json"), b"{}").unwrap();
        assert_eq!(
            read_small(&d.join("ok.json"), 1 << 20).as_deref(),
            Some("{}")
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn remote_urls_lose_credentials() {
        assert_eq!(
            redact_url("https://user:tok3n@github.com/o/r.git"),
            "https://github.com/o/r.git"
        );
        assert_eq!(
            redact_url("https://ghp_abc@github.com/o/r"),
            "https://github.com/o/r"
        );
        assert_eq!(
            redact_url("https://github.com/o/r"),
            "https://github.com/o/r"
        );
        assert_eq!(
            redact_url("git@github.com:o/r.git"),
            "git@github.com:o/r.git"
        );
    }

    #[test]
    fn top_level_and_temp_folders_are_never_projects_and_details_are_read() {
        let d = tmp("top");
        // tmp() lives under /tmp, which is excluded, so build a fake root tree instead.
        let mk = |name: &str, children: Vec<DirNode>, markers: u16| DirNode {
            name: name.into(),
            children,
            markers,
            total_bytes: 1,
            ..DirNode::default()
        };
        let tree = Tree {
            root_path: "/".into(),
            root: mk(
                "/",
                vec![
                    mk(
                        "root",
                        vec![mk("app", vec![], crate::walker::MARK_NODE)],
                        crate::walker::MARK_GIT,
                    ),
                    mk("tmp", vec![mk("x", vec![], crate::walker::MARK_GIT)], 0),
                ],
                0,
            ),
            stats: Default::default(),
            started_at: 0,
        };
        // An empty .git folder is not a repository: /root stays a home.
        let ps = projects_with(&tree, &|_| false);
        let paths: Vec<&str> = ps.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["/root/app"],
            "/root itself and /tmp/x are excluded"
        );
        // A home folder that is a real git checkout is one project; its
        // marker folders are its components. /tmp/x stays excluded.
        let ps = projects_with(&tree, &|p| p == "/root" || p == "/tmp/x");
        let paths: Vec<&str> = ps.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths, vec!["/root"]);
        assert_eq!(
            ps[0].components,
            vec![Component {
                path: "/root/app".into(),
                kinds: vec!["node"]
            }]
        );
        assert_eq!(ps[0].kinds, vec!["node", "git"]);
        std::fs::write(
            d.join("package.json"),
            r#"{"name":"shop","description":"web shop"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(d.join(".git")).unwrap();
        std::fs::write(d.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            d.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://u:secret@github.com/a/shop.git\n",
        )
        .unwrap();
        let mut p = Project {
            path: d.to_string_lossy().into_owned(),
            kinds: vec!["node", "compose", "git"],
            total: 0,
            artifacts: 0,
            artifact_dirs: vec![],
            git: 0,
            last_activity: 0,
            name: String::new(),
            description: String::new(),
            branch: None,
            remote: None,
            components: vec![],
        };
        fill_details(&mut p);
        assert_eq!(
            (p.name.as_str(), p.description.as_str()),
            ("shop", "web shop")
        );
        assert_eq!(p.branch.as_deref(), Some("main"));
        assert_eq!(p.remote.as_deref(), Some("https://github.com/a/shop.git"));
        assert_eq!(p.type_label(), "Node.js + Docker Compose (git)");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn projects_split_source_artifacts_and_git() {
        let d = tmp("pp");
        put(&d.join("web/package.json"), 100);
        put(&d.join("web/src/index.js"), 200_000);
        put(&d.join("web/node_modules/lib/index.js"), 3 << 20);
        put(&d.join("web/node_modules/lib/package.json"), 50);
        put(&d.join("web/.git/objects/pack"), 1 << 20);
        put(&d.join("web/.git/HEAD"), 20);
        put(&d.join("api/Cargo.toml"), 50);
        put(&d.join("api/target/debug/api"), 2 << 20);
        put(&d.join("notes/readme.txt"), 10);
        let (t, _) = walker::walk_with(d.to_str().unwrap(), 2, WalkOptions::default()).unwrap();
        let ps = projects(&t);
        let names: Vec<String> = ps
            .iter()
            .map(|p| p.path.rsplit('/').next().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            vec!["web", "api"],
            "nested node_modules package.json is not a project; notes has no marker"
        );
        let web = &ps[0];
        assert_eq!(web.kinds, vec!["node", "git"]);
        assert!(web.artifacts >= 3 << 20 && web.git >= 1 << 20);
        assert!(web.source() >= 200_000 && web.source() < 1 << 20);
        // Fresh projects are never planned for cleanup; idle ones are.
        let now = crate::util::now_secs();
        assert!(pp_plan(&ps, 30, now).is_empty());
        let items = pp_plan(&ps, 30, now + 40 * 86_400);
        assert_eq!(items.len(), 2);
        assert!(
            matches!(&items[0].action, Action::RemoveTree { path } if path.ends_with("node_modules"))
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn rel_paths(d: &std::path::Path, v: impl Iterator<Item = String>) -> Vec<String> {
        let pre = format!("{}/", d.to_string_lossy());
        let mut out: Vec<String> = v.map(|p| p.trim_start_matches(&pre).to_string()).collect();
        out.sort();
        out
    }

    #[test]
    fn git_root_is_one_project_with_components_and_fixtures_are_ignored() {
        let d = tmp("rule");
        // A git checkout with parts, a nested clone and test fixtures.
        put(&d.join("mono/.git/HEAD"), 20);
        put(&d.join("mono/package.json"), 10);
        put(&d.join("mono/ui/package.json"), 10);
        put(&d.join("mono/ui/node_modules/lib/index.js"), 50_000);
        put(&d.join("mono/backend/go.mod"), 10);
        put(&d.join("mono/sub/.git"), 30); // a .git file: submodule or worktree
        put(&d.join("mono/sub/Cargo.toml"), 10);
        put(&d.join("mono/sub/target/debug/x"), 40_000);
        put(
            &d.join("mono/tests/certification/fixtures/generic/go/go.mod"),
            10,
        );
        put(&d.join("mono/tests/fixtures/node/package.json"), 10);
        put(
            &d.join("mono/tests/fixtures/node/node_modules/a/index.js"),
            9_000,
        );
        put(&d.join("mono/testdata/x/Cargo.toml"), 10);
        // Without git: the top-most folder with a marker.
        put(&d.join("plain/app/package.json"), 10);
        put(&d.join("plain/app/web/package.json"), 10);
        // Never a root, nor anything inside.
        put(&d.join("examples/demo/package.json"), 10);
        put(&d.join("third_party/lib/Cargo.toml"), 10);
        // An empty .git folder is no repository.
        std::fs::create_dir_all(d.join("emptygit/.git")).unwrap();
        put(&d.join("emptygit/svc/Cargo.toml"), 10);
        // Copies side by side.
        put(&d.join("copies/a-1/package.json"), 10);
        put(&d.join("copies/a-2/package.json"), 10);
        put(&d.join("copies/src-x/backend/go.mod"), 10);
        let (t, _) = walker::walk_with(d.to_str().unwrap(), 2, WalkOptions::default()).unwrap();
        let ps = projects(&t);
        assert_eq!(
            rel_paths(&d, ps.iter().map(|p| p.path.clone())),
            vec![
                "copies/a-1",
                "copies/a-2",
                "copies/src-x/backend",
                "emptygit/svc",
                "mono",
                "plain/app"
            ]
        );
        let mono = ps.iter().find(|p| p.path.ends_with("/mono")).unwrap();
        assert_eq!(
            rel_paths(&d, mono.components.iter().map(|c| c.path.clone())),
            vec!["mono/backend", "mono/sub", "mono/ui"],
            "parts and the nested clone are components; fixtures are not"
        );
        let sub = mono
            .components
            .iter()
            .find(|c| c.path.ends_with("/sub"))
            .unwrap();
        assert_eq!(sub.kinds, vec!["rust", "git"]);
        assert_eq!(mono.kinds, vec!["node", "rust", "go", "git"]);
        assert_eq!(
            rel_paths(&d, mono.artifact_dirs.iter().map(|(p, _)| p.clone())),
            vec!["mono/sub/target", "mono/ui/node_modules"],
            "build output of every part, never inside fixtures"
        );
        let app = ps.iter().find(|p| p.path.ends_with("/plain/app")).unwrap();
        assert_eq!(
            rel_paths(&d, app.components.iter().map(|c| c.path.clone())),
            vec!["plain/app/web"]
        );
        // Grouping: the nearest folder holding two or more projects.
        let groups = project_groups(&ps);
        let g = |end: &str| {
            let i = ps.iter().position(|p| p.path.ends_with(end)).unwrap();
            groups[i]
                .trim_start_matches(&*d.to_string_lossy())
                .to_string()
        };
        assert_eq!(g("/copies/a-1"), "/copies");
        assert_eq!(g("/copies/src-x/backend"), "/copies");
        assert_eq!(g("/mono"), "");
        assert_eq!(g("/plain/app"), "", "a lone project joins the folder above");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn project_groups_without_neighbours_use_the_parent() {
        let p = |path: &str| Project {
            path: path.into(),
            kinds: vec![],
            total: 0,
            artifacts: 0,
            artifact_dirs: vec![],
            git: 0,
            last_activity: 0,
            name: String::new(),
            description: String::new(),
            branch: None,
            remote: None,
            components: vec![],
        };
        let ps = [
            p("/srv/app"),
            p("/home/a/x"),
            p("/home/b"),
            p("/root/w/c-1"),
            p("/root/w/c-2/backend"),
        ];
        assert_eq!(
            project_groups(&ps),
            vec!["/srv", "/home", "/home", "/root/w", "/root/w"],
            "never / itself; a lone project keeps its parent"
        );
    }
}
