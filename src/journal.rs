//! Follow the system journal for write failures and filesystem errors
//! (spec RT-4): "No space left on device", "Disk quota exceeded", and
//! kernel filesystem errors. These catch a disk that filled and emptied
//! between two samples, because the app that failed logs it.
//!
//! journalctl runs as a child (`-f -o json -n 0`); each line is checked for a
//! few fixed words before it is parsed, so a busy journal costs little.
//! Without journalctl, kernel messages are read from /dev/kmsg.

use crate::notify::{Alert, Severity};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};

/// Queued events. A filesystem-error storm must not grow memory without
/// bound; when the queue is full, events are dropped.
const QUEUE: usize = 4096;

/// One problem seen in the log.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub kind: Kind,
    /// systemd unit, or the program name when there is no unit.
    pub who: String,
    pub pid: Option<u32>,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    NoSpace,
    Quota,
    FsError,
}

/// Words that mark a line worth parsing; anything else is skipped unparsed.
const NEEDLES: [&str; 8] = [
    "No space left on device",
    "Disk quota exceeded",
    "EXT4-fs error",
    "XFS (",
    "BTRFS error",
    "Remounting filesystem read-only",
    "metadata I/O error",
    "ENOSPC",
];

fn kind_of(msg: &str) -> Option<Kind> {
    if msg.contains("No space left on device") || msg.contains("ENOSPC") {
        Some(Kind::NoSpace)
    } else if msg.contains("Disk quota exceeded") {
        Some(Kind::Quota)
    } else if msg.contains("EXT4-fs error")
        || msg.contains("BTRFS error")
        || msg.contains("Remounting filesystem read-only")
        || msg.contains("metadata I/O error")
        || (msg.contains("XFS (") && (msg.contains("error") || msg.contains("shutdown")))
    {
        Some(Kind::FsError)
    } else {
        None
    }
}

/// Classify one `journalctl -o json` line. Lines written by dux itself are
/// ignored, so its own alert texts can never trigger another alert.
pub fn classify(line: &str) -> Option<Event> {
    if !NEEDLES.iter().any(|n| line.contains(n)) {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let message = field("MESSAGE")?;
    let comm = field("_COMM");
    let ident = field("SYSLOG_IDENTIFIER");
    if comm.as_deref() == Some("dux") || ident.as_deref() == Some("dux") {
        return None;
    }
    if field("_SYSTEMD_UNIT").is_some_and(|u| u.starts_with("dux-")) {
        return None;
    }
    let kind = kind_of(&message)?;
    let transport_kernel = field("_TRANSPORT").as_deref() == Some("kernel");
    // A service names the writer best; then the name the app logs under
    // (logger -t, syslog ident); then the process name.
    let who = if transport_kernel {
        "kernel".to_string()
    } else {
        field("_SYSTEMD_UNIT")
            .filter(|u| u.ends_with(".service") && !u.starts_with("user@"))
            .or(ident)
            .or(comm)
            .unwrap_or_else(|| "unknown".into())
    };
    let pid = field("_PID").and_then(|p| p.parse().ok());
    Some(Event {
        kind,
        who,
        pid,
        message: message.chars().take(300).collect(),
    })
}

/// Classify one /dev/kmsg record ("6,1234,5678,-;EXT4-fs error ...").
pub fn classify_kmsg(line: &str) -> Option<Event> {
    let msg = line.split_once(';').map(|(_, m)| m).unwrap_or(line).trim();
    let kind = kind_of(msg)?;
    Some(Event {
        kind,
        who: "kernel".into(),
        pid: None,
        message: msg.chars().take(300).collect(),
    })
}

/// Start following the journal (or /dev/kmsg) on a background thread.
/// journalctl is restarted if it exits, at most once every 30 s.
pub fn follow() -> Receiver<Event> {
    let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
    let _ = std::thread::Builder::new()
        .name("dux-journal".into())
        .spawn(move || loop {
            let ran = run_journalctl(&tx);
            if tx.send_probe_closed() {
                return;
            }
            if !ran && read_kmsg(&tx) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_secs(30));
        });
    rx
}

trait Closed {
    fn send_probe_closed(&self) -> bool;
}

impl Closed for SyncSender<Event> {
    /// The receiving side is gone (the sentinel stopped).
    fn send_probe_closed(&self) -> bool {
        // A Sender cannot test this without sending; an Event with an empty
        // `who` is ignored by the receiver.
        match self.try_send(Event {
            kind: Kind::FsError,
            who: String::new(),
            pid: None,
            message: String::new(),
        }) {
            Ok(()) => false,
            Err(TrySendError::Full(_)) => false,
            Err(TrySendError::Disconnected(_)) => true,
        }
    }
}

/// Returns false when journalctl could not be started at all.
fn run_journalctl(tx: &SyncSender<Event>) -> bool {
    use std::os::unix::process::CommandExt;
    let mut cmd = crate::util::command("journalctl");
    cmd.args(["-f", "-n", "0", "-o", "json", "--no-pager"]);
    // Stop journalctl when dux exits, however it exits.
    // SAFETY: prctl is async-signal-safe and touches no memory of the parent.
    unsafe {
        cmd.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines() {
            let Ok(line) = line else { break };
            if let Some(e) = classify(&line) {
                match tx.try_send(e) {
                    Ok(()) => {}
                    // Full: drop the event rather than grow memory.
                    Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return true;
                    }
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    true
}

/// Follow kernel messages from the end. Returns true when the receiver is gone.
fn read_kmsg(tx: &SyncSender<Event>) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open("/dev/kmsg") else {
        return false;
    };
    let _ = f.seek(SeekFrom::End(0));
    let mut buf = vec![0u8; 8192];
    loop {
        // Each read returns one record.
        match f.read(&mut buf) {
            Ok(0) => return false,
            Ok(n) => {
                let line = String::from_utf8_lossy(&buf[..n]);
                if let Some(e) = classify_kmsg(&line) {
                    match tx.try_send(e) {
                        Ok(()) | Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => return true,
                    }
                }
            }
            // Persistent EPIPE would spin; back off by returning to the
            // caller, which sleeps before reopening.
            Err(e) if e.raw_os_error() == Some(libc::EPIPE) => return false,
            Err(_) => return false,
        }
    }
}

/// Turns events into alerts: one per (kind, who) per 10 minutes, counting
/// the repeats in between.
#[derive(Default)]
pub struct Limiter {
    last: HashMap<(Kind, String), (i64, u32)>,
}

pub const ALERT_GAP: i64 = 600;

impl Limiter {
    pub fn alert(&mut self, e: &Event, host: &str, now: i64) -> Option<Alert> {
        if e.who.is_empty() {
            return None;
        }
        let k = (e.kind, e.who.clone());
        let entry = self.last.entry(k).or_insert((i64::MIN / 2, 0));
        if now - entry.0 < ALERT_GAP {
            entry.1 += 1;
            return None;
        }
        let repeats = entry.1;
        *entry = (now, 0);
        let (severity, what, key) = match e.kind {
            Kind::NoSpace => (
                Severity::Critical,
                "could not write: no space left on device",
                "enospc",
            ),
            Kind::Quota => (Severity::Warning, "hit a disk quota", "quota"),
            Kind::FsError => (Severity::Critical, "reported a filesystem error", "fserror"),
        };
        let mut body = format!(
            "{}{}: {}",
            e.who,
            e.pid.map(|p| format!(" (pid {p})")).unwrap_or_default(),
            e.message
        );
        if repeats > 0 {
            body.push_str(&format!(
                "\n({repeats} more like this in the previous {} min)",
                ALERT_GAP / 60
            ));
        }
        Some(Alert {
            severity,
            title: format!("{} {what}", e.who),
            body,
            key: format!("{key}:{}", e.who),
            host: host.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enospc_from_an_app_is_named_by_its_unit() {
        let l = r#"{"MESSAGE":"ERROR: could not extend file \"base/16384/2619\": No space left on device","_SYSTEMD_UNIT":"postgresql@16-main.service","_COMM":"postgres","_PID":"4242","_TRANSPORT":"stdout"}"#;
        let e = classify(l).unwrap();
        assert_eq!(e.kind, Kind::NoSpace);
        assert_eq!(e.who, "postgresql@16-main.service");
        assert_eq!(e.pid, Some(4242));
    }

    #[test]
    fn a_script_in_a_session_is_named_by_its_log_name() {
        let l = r#"{"MESSAGE":"again: No space left on device","SYSLOG_IDENTIFIER":"myapp","_COMM":"logger","_SYSTEMD_UNIT":"session-3.scope","_PID":"7"}"#;
        assert_eq!(classify(l).unwrap().who, "myapp");
    }

    #[test]
    fn dux_own_lines_and_unrelated_lines_are_ignored() {
        let own = r#"{"MESSAGE":"[CRITICAL] / spiked: apps may have failed with \"No space left on device\"","_COMM":"dux","SYSLOG_IDENTIFIER":"dux","_SYSTEMD_UNIT":"dux-sentinel.service"}"#;
        assert!(classify(own).is_none());
        assert!(classify(r#"{"MESSAGE":"started nginx"}"#).is_none());
        assert!(classify("not json No space left on device").is_none());
    }

    #[test]
    fn kernel_filesystem_errors_are_found_in_journal_and_kmsg() {
        let l = r#"{"MESSAGE":"EXT4-fs error (device sda1): ext4_find_entry:1455: inode #2: comm ls: reading directory lblock 0","_TRANSPORT":"kernel"}"#;
        let e = classify(l).unwrap();
        assert_eq!((e.kind, e.who.as_str()), (Kind::FsError, "kernel"));
        let k =
            classify_kmsg("3,812,1234567,-;XFS (sdb1): metadata I/O error in xfs_trans_read_buf");
        assert_eq!(k.unwrap().kind, Kind::FsError);
        assert!(classify_kmsg("6,1,2,-;usb 1-1: new device").is_none());
    }

    #[test]
    fn one_alert_per_unit_per_ten_minutes_with_a_count() {
        let mut lim = Limiter::default();
        let e = Event {
            kind: Kind::NoSpace,
            who: "app.service".into(),
            pid: Some(1),
            message: "write failed: No space left on device".into(),
        };
        let a = lim.alert(&e, "h", 1000).unwrap();
        assert_eq!(a.key, "enospc:app.service");
        assert_eq!(a.severity, Severity::Critical);
        assert!(lim.alert(&e, "h", 1100).is_none());
        assert!(lim.alert(&e, "h", 1200).is_none());
        let b = lim.alert(&e, "h", 1700).unwrap();
        assert!(b.body.contains("2 more like this"), "{}", b.body);
        let probe = Event {
            who: String::new(),
            ..e
        };
        assert!(lim.alert(&probe, "h", 5000).is_none());
    }
}
