use anyhow::{Context, Result};
use std::time::{SystemTime, UNIX_EPOCH};

/// Directories trusted when dux runs as root. A planted tool in an
/// attacker-writable `$PATH` entry must never be executed by a root daemon.
pub const SAFE_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin";

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

/// Resolve a bare program name against the trusted directories when root.
fn resolve_program(program: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = std::path::Path::new(program);
    if program.contains('/') || !is_root() {
        return p.to_path_buf();
    }
    for dir in SAFE_PATH.split(':') {
        let cand = std::path::Path::new(dir).join(program);
        if let Ok(m) = std::fs::metadata(&cand) {
            if m.is_file() && m.permissions().mode() & 0o111 != 0 {
                return cand;
            }
        }
    }
    // Not in a trusted dir: keep the name, but a scrubbed PATH will fail
    // closed rather than run something writable by an attacker.
    p.to_path_buf()
}

/// Build a `Command` with a hardened `$PATH` when running as root.
pub fn command(program: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(resolve_program(program));
    if is_root() {
        cmd.env("PATH", SAFE_PATH);
    }
    cmd
}

/// Locate an executable the same way `command` resolves it (trusted dirs
/// only when root), for existence checks before offering an action.
pub fn which(program: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |p: &std::path::Path| {
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    };
    if program.contains('/') {
        let p = std::path::PathBuf::from(program);
        return executable(&p).then_some(p);
    }
    if is_root() {
        for dir in SAFE_PATH.split(':') {
            let cand = std::path::Path::new(dir).join(program);
            if executable(&cand) {
                return Some(cand);
            }
        }
        return None;
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(program))
            .find(|c| executable(c))
    })
}

/// A configured helper binary that is safe to execute as root: it must be an
/// executable owned by root and not writable by group or others.
pub fn trusted_bin(p: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let resolved = if p.is_absolute() || p.to_string_lossy().contains('/') {
        p.to_path_buf()
    } else {
        which(&p.to_string_lossy())?
    };
    let m = std::fs::metadata(&resolved).ok()?;
    if !m.is_file() {
        return None;
    }
    if is_root() && (m.uid() != 0 || m.mode() & 0o022 != 0) {
        return None;
    }
    Some(resolved)
}

/// A command's result with capped output, like `std::process::Output`.
pub struct CappedOutput {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

fn drain_capped<R: std::io::Read>(mut r: R, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < cap {
                    let room = cap - out.len();
                    out.extend_from_slice(&buf[..n.min(room)]);
                }
                // Read past the cap and drop it so the child never blocks.
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

/// Extension so external tools are always bounded in time and memory.
pub trait CommandExt {
    fn capped_output(
        &mut self,
        timeout: std::time::Duration,
        max_each: usize,
    ) -> std::io::Result<CappedOutput>;
}

impl CommandExt for std::process::Command {
    fn capped_output(
        &mut self,
        timeout: std::time::Duration,
        max_each: usize,
    ) -> std::io::Result<CappedOutput> {
        use std::process::Stdio;
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Own process group, so a timeout kills grandchildren too (a shell
        // running `sleep` would otherwise keep the pipe open).
        // SAFETY: setpgid is async-signal-safe and only uses the child pid.
        let _ = unsafe {
            std::os::unix::process::CommandExt::pre_exec(self, || {
                libc::setpgid(0, 0);
                Ok(())
            })
        };
        let mut child = self.spawn()?;
        let pid = child.id() as i32;
        let out = child.stdout.take();
        let err = child.stderr.take();
        let t_out = out.map(|o| {
            let cap = max_each;
            std::thread::spawn(move || drain_capped(o, cap))
        });
        let t_err = err.map(|e| {
            let cap = max_each;
            std::thread::spawn(move || drain_capped(e, cap))
        });
        let start = std::time::Instant::now();
        let (status, timed_out) = loop {
            if let Some(st) = child.try_wait()? {
                break (st, false);
            }
            if start.elapsed() >= timeout {
                let _ = child.kill();
                // Kill the whole process group to release the pipes.
                // SAFETY: the negative pgid addresses the group we created.
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                break (child.wait()?, true);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let stdout = t_out.and_then(|t| t.join().ok()).unwrap_or_default();
        let stderr = t_err.and_then(|t| t.join().ok()).unwrap_or_default();
        Ok(CappedOutput {
            status,
            stdout,
            stderr,
            timed_out,
        })
    }
}

/// Convert the kernel's 512-byte allocated-block count to the signed byte
/// representation used in SQLite. Refuse overflow so disk totals never become
/// negative or silently wrap when a filesystem exposes an unusually large file.
pub fn allocated_bytes(metadata: &std::fs::Metadata) -> Result<i64> {
    use std::os::unix::fs::MetadataExt;
    let bytes = u128::from(metadata.blocks()) * 512;
    i64::try_from(bytes).context("allocated file size exceeds supported range")
}

/// A change dux refused on purpose for safety (never-touch, kill switch,
/// system path, open file...), as opposed to a failure. Exit code 3.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Like `anyhow::ensure!`, but the error is a safety refusal (exit code 3).
#[macro_export]
macro_rules! refuse_unless {
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            return Err(anyhow::Error::new($crate::util::Refused(format!($($arg)+))));
        }
    };
}

#[cfg(test)]
fn allocated_bytes_from_blocks(blocks: u64) -> Result<i64> {
    let bytes = u128::from(blocks) * 512;
    i64::try_from(bytes).context("allocated file size exceeds supported range")
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Send an sd_notify datagram when systemd supplied NOTIFY_SOCKET. Implemented
/// directly to avoid a runtime dependency and to support both pathname and
/// Linux abstract (@name) UNIX sockets. Best-effort outside systemd.
pub fn systemd_notify(message: &str) {
    use std::os::unix::ffi::OsStrExt;
    let Some(socket) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let bytes = socket.as_os_str().as_bytes();
    if bytes.is_empty() {
        return;
    }
    // SAFETY: socket takes scalar arguments and returns a new owned descriptor.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return;
    }
    // SAFETY: zero is valid for sockaddr_un; the family and path are filled below.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let max = addr.sun_path.len();
    let (copy, abstract_socket) = if bytes[0] == b'@' {
        (&bytes[1..], true)
    } else {
        (bytes, false)
    };
    let start = usize::from(abstract_socket);
    // A pathname needs room for a trailing NUL (`len + 1 <= max`); an
    // abstract name has no trailing NUL (`len + 1 <= max` still fits at
    // indices 1..=len). Reject only what does not fit.
    let too_long = if abstract_socket {
        copy.len() + start > max
    } else {
        copy.len() + start >= max
    };
    if too_long {
        // SAFETY: `fd` is the newly created socket and has not been transferred.
        unsafe { libc::close(fd) };
        return;
    }
    for (i, b) in copy.iter().enumerate() {
        addr.sun_path[start + i] = *b as libc::c_char;
    }
    // One leading NUL for abstract sockets or one trailing NUL for path sockets.
    let path_len = copy.len() + 1;
    let addr_len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path_len) as libc::socklen_t;
    // SAFETY: `addr` is initialized, `addr_len` is bounded by sun_path, and the
    // message slice remains alive for the duration of the synchronous sendto.
    let _ = unsafe {
        libc::sendto(
            fd,
            message.as_ptr().cast(),
            message.len(),
            libc::MSG_NOSIGNAL,
            (&addr as *const libc::sockaddr_un).cast(),
            addr_len,
        )
    };
    // SAFETY: `fd` is still uniquely owned by this function.
    unsafe { libc::close(fd) };
}

#[repr(C)]
struct InodeStatxTime {
    tv_sec: i64,
    tv_nsec: u32,
    _reserved: i32,
}

// Linux UAPI linux/stat.h. libc's musl bindings do not expose this structure;
// the kernel syscall uses the same fixed 256-byte layout with either libc.
#[repr(C)]
struct InodeStatx {
    stx_mask: u32,
    _blksize: u32,
    _attributes: u64,
    _nlink: u32,
    _uid: u32,
    _gid: u32,
    _mode: u16,
    _spare0: u16,
    stx_ino: u64,
    _size: u64,
    _blocks: u64,
    _attributes_mask: u64,
    _atime: InodeStatxTime,
    stx_btime: InodeStatxTime,
    _ctime: InodeStatxTime,
    _mtime: InodeStatxTime,
    _rdev_major: u32,
    _rdev_minor: u32,
    stx_dev_major: u32,
    stx_dev_minor: u32,
    stx_mnt_id: u64,
    _reserved: [u64; 13],
}
const _: () = {
    assert!(std::mem::size_of::<InodeStatx>() == 256);
    assert!(std::mem::offset_of!(InodeStatx, stx_btime) == 80);
    assert!(std::mem::offset_of!(InodeStatx, stx_dev_major) == 136);
    assert!(std::mem::offset_of!(InodeStatx, stx_mnt_id) == 144);
};
const STATX_INODE: u32 = 0x100;
const STATX_MNT_ID: u32 = 0x1000;

/// Which mount an open file descriptor is on: (device, mount id), using the
/// raw statx syscall so it works with glibc and musl alike. The mount id is
/// 0 on kernels that do not report it.
pub fn fd_mount(fd: libc::c_int) -> Option<(u64, u64)> {
    let mut stat = std::mem::MaybeUninit::<InodeStatx>::zeroed();
    // SAFETY: an empty path with AT_EMPTY_PATH stats the open fd itself; the
    // output storage is sized as InodeStatx; success is checked before reading.
    let result = unsafe {
        libc::syscall(
            libc::SYS_statx,
            fd,
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            STATX_INODE | STATX_MNT_ID,
            stat.as_mut_ptr(),
        )
    };
    if result != 0 {
        return None;
    }
    // SAFETY: a successful statx call initialized the structure.
    let stat = unsafe { stat.assume_init() };
    let dev = (u64::from(stat.stx_dev_major) << 32) | u64::from(stat.stx_dev_minor);
    let mnt = if stat.stx_mask & STATX_MNT_ID != 0 {
        stat.stx_mnt_id
    } else {
        0
    };
    Some((dev, mnt))
}

/// Parse durations like "1h", "30m", "24h", "7d", "90s" into seconds.
pub fn parse_duration(s: &str) -> Result<i64> {
    let s = s.trim();
    // Zero needs no unit ("0" = never, for repeat settings).
    if s == "0" {
        return Ok(0);
    }
    let (num, unit) = s.split_at(
        s.find(|c: char| c.is_alphabetic())
            .context("duration needs a unit, e.g. 1h, 30m, 7d")?,
    );
    let n: i64 = num.trim().parse().context("invalid duration number")?;
    if n < 0 {
        anyhow::bail!("duration must not be negative");
    }
    let mult: i64 = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        "w" => 604800,
        other => anyhow::bail!("unknown duration unit: {other}"),
    };
    n.checked_mul(mult).context("duration too large")
}

pub fn human(bytes: i64) -> String {
    use humansize::{format_size, BINARY};
    format_size(bytes.max(0) as u64, BINARY)
}

/// Format the magnitude of a signed delta without overflowing on `i64::MIN`.
pub fn human_magnitude(bytes: i64) -> String {
    use humansize::{format_size, BINARY};
    format_size(bytes.unsigned_abs(), BINARY)
}

/// Same escaping for an already-decoded path string (CLI output paths).
pub fn display_path(s: &str) -> String {
    escape_controls(s)
}

fn escape_controls(s: &str) -> String {
    // Fast path: most paths have no control characters.
    if !s.chars().any(char::is_control) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Human-readable "time ago" — coarse (no ticking seconds).
pub fn ago(secs: i64) -> String {
    let d = now_secs().saturating_sub(secs).max(0);
    if d < 60 {
        "now".to_string()
    } else if d < 3600 {
        format!("{}m", d / 60)
    } else if d < 86400 {
        format!("{}h", d / 3600)
    } else {
        format!("{}d", d / 86400)
    }
}

/// Terminal width for laying out lines (COLUMNS, then the tty, then 100).
pub fn term_width() -> usize {
    if let Some(c) = std::env::var("COLUMNS").ok().and_then(|v| v.parse().ok()) {
        return c;
    }
    let mut ws = std::mem::MaybeUninit::<libc::winsize>::zeroed();
    // SAFETY: TIOCGWINSZ writes a winsize into the provided storage on success.
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, ws.as_mut_ptr()) };
    if rc == 0 {
        // SAFETY: ioctl succeeded.
        let ws = unsafe { ws.assume_init() };
        if ws.ws_col > 20 {
            return usize::from(ws.ws_col);
        }
    }
    100
}

/// Shorten text to `max` characters by cutting the middle ("/var/…/file.log").
pub fn shorten_middle(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max || max < 8 {
        return s.to_string();
    }
    let keep = max - 1;
    let head = keep / 3;
    let tail = keep - head;
    let a: String = s.chars().take(head).collect();
    let b: String = s.chars().skip(n - tail).collect();
    format!("{a}…{b}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocated_block_conversion_rejects_overflow() {
        assert_eq!(allocated_bytes_from_blocks(2).unwrap(), 1024);
        assert!(allocated_bytes_from_blocks(u64::MAX)
            .unwrap_err()
            .to_string()
            .contains("allocated file size exceeds supported range"));
    }

    #[test]
    fn a_command_is_killed_after_its_timeout() {
        let start = std::time::Instant::now();
        let out = command("sh")
            .args(["-c", "sleep 5"])
            .capped_output(std::time::Duration::from_millis(200), 1024)
            .unwrap();
        assert!(out.timed_out);
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    fn command_output_is_capped_but_the_child_still_finishes() {
        let out = command("sh")
            .args(["-c", "head -c 100000 /dev/zero; echo err >&2"])
            .capped_output(std::time::Duration::from_secs(10), 1024)
            .unwrap();
        assert!(!out.timed_out);
        assert!(out.stdout.len() <= 1024);
        assert!(out.status.success());
    }

    #[test]
    fn which_finds_a_standard_tool() {
        assert!(which("sh").is_some());
        assert!(which("definitely-not-a-real-tool-xyz").is_none());
    }
}

/// "2026-08-01T10:20:30Z" or "2026-08-01T10:20:30+02:00" -> unix seconds.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, rest) = s.split_once('T')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>());
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let hms: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ':')
        .collect();
    let mut t = hms.split(':').map(|x| x.parse::<i64>().unwrap_or(0));
    let (h, mi, se) = (t.next()?, t.next().unwrap_or(0), t.next().unwrap_or(0));
    let tail = &rest[hms.len()..];
    let tail = tail.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let off = match tail.chars().next() {
        Some(sign @ ('+' | '-')) => {
            let mut o = tail[1..].split(':').map(|x| x.parse::<i64>().unwrap_or(0));
            let v = o.next().unwrap_or(0) * 3600 + o.next().unwrap_or(0) * 60;
            if sign == '+' {
                v
            } else {
                -v
            }
        }
        _ => 0,
    };
    // Days from civil (Howard Hinnant).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3600 + mi * 60 + se - off)
}

/// Terminal colours, off when stdout is not a terminal or NO_COLOR is set.
pub struct Colors {
    pub bold: &'static str,
    pub dim: &'static str,
    pub red: &'static str,
    pub yellow: &'static str,
    pub green: &'static str,
    pub blue: &'static str,
    pub cyan: &'static str,
    pub reset: &'static str,
}

impl Colors {
    pub fn detect() -> Colors {
        use std::io::IsTerminal;
        let on = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        let p = |s: &'static str| if on { s } else { "" };
        Colors {
            bold: p("\x1b[1m"),
            dim: p("\x1b[2m"),
            red: p("\x1b[31m"),
            yellow: p("\x1b[33m"),
            green: p("\x1b[32m"),
            blue: p("\x1b[34m"),
            cyan: p("\x1b[36m"),
            reset: p("\x1b[0m"),
        }
    }
}

#[cfg(test)]
mod rfc_tests {
    #[test]
    fn rfc3339() {
        assert_eq!(super::parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            super::parse_rfc3339("2026-11-28T13:06:41Z"),
            Some(1795871201)
        );
        assert_eq!(
            super::parse_rfc3339("2026-11-28T15:06:41+02:00"),
            Some(1795871201)
        );
    }
}
