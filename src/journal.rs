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
    /// Who really logged it, from fields journald sets itself and a sender
    /// cannot forge: "kernel", "unit:<service>" or "uid:<n>". `who` may come
    /// from SYSLOG_IDENTIFIER or the process name, which any user can set,
    /// so rate limits count per `source`, not per `who`.
    pub source: String,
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
    let unit =
        field("_SYSTEMD_UNIT").filter(|u| u.ends_with(".service") && !u.starts_with("user@"));
    let source = if transport_kernel {
        "kernel".to_string()
    } else if let Some(u) = unit {
        format!("unit:{u}")
    } else {
        format!("uid:{}", field("_UID").unwrap_or_else(|| "?".into()))
    };
    Some(Event {
        kind,
        who,
        pid,
        message: message.chars().take(300).collect(),
        source,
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
        source: "kernel".into(),
    })
}

/// Start following the journal (or /dev/kmsg) on a background thread.
/// journalctl is restarted if it exits, at most once every 30 s.
pub fn follow() -> Receiver<Event> {
    let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
    let started = crate::util::spawn_named("dux-journal", move || loop {
        // A panic while following is logged and the follow starts again.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let ran = run_journalctl(&tx);
            if tx.send_probe_closed() {
                return true;
            }
            !ran && read_kmsg(&tx)
        }));
        match r {
            Ok(true) => return,
            Ok(false) => {}
            Err(p) => tracing::error!(
                "following the journal panicked: {}",
                crate::util::panic_text(&*p)
            ),
        }
        std::thread::sleep(std::time::Duration::from_secs(30));
    });
    if let Err(e) = started {
        tracing::warn!("cannot follow the journal (no thread): {e}; write failures are not seen");
    }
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
            source: String::new(),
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
        forward(BufReader::new(out), tx);
    }
    let _ = child.kill();
    let _ = child.wait();
    true
}

/// Pass the matching lines of `journalctl -o json` on. Returns true when
/// the receiver is gone.
fn forward(r: impl BufRead, tx: &SyncSender<Event>) -> bool {
    for line in r.lines() {
        let Ok(line) = line else { break };
        if let Some(e) = classify(&line) {
            match tx.try_send(e) {
                Ok(()) => {}
                // Full: drop the event rather than grow memory.
                Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => return true,
            }
        }
    }
    false
}

/// Follow kernel messages from the end. Returns true when the receiver is gone.
fn read_kmsg(tx: &SyncSender<Event>) -> bool {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open("/dev/kmsg") else {
        return false;
    };
    let _ = f.seek(SeekFrom::End(0));
    read_records(f, tx)
}

/// Read kmsg records (one per read) and pass the matching ones on.
/// Returns true when the receiver is gone.
fn read_records(mut f: impl std::io::Read, tx: &SyncSender<Event>) -> bool {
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

/// Turns events into alerts: one per (kind, source) per 10 minutes,
/// counting the repeats in between, and at most `JOURNAL_MAX_PER_HOUR`
/// journal alerts in all per hour. Any local user can write a matching line
/// to the journal, so neither the number of senders nor the names they log
/// under can flood the alert channels or grow memory.
pub struct Limiter {
    last: HashMap<(Kind, String), (i64, u32)>,
    /// When each journal alert of the last hour went out.
    sent: std::collections::VecDeque<i64>,
    /// Events held back by the hourly cap since the last alert.
    held: u32,
    pub max_per_hour: usize,
}

impl Default for Limiter {
    fn default() -> Self {
        Limiter {
            last: HashMap::new(),
            sent: Default::default(),
            held: 0,
            max_per_hour: JOURNAL_MAX_PER_HOUR,
        }
    }
}

pub const ALERT_GAP: i64 = 600;
/// Journal-derived alerts per hour, all senders together.
pub const JOURNAL_MAX_PER_HOUR: usize = 12;
/// Senders remembered at most; the oldest are forgotten first.
pub const MAX_SOURCES: usize = 256;

impl Limiter {
    /// Senders currently remembered.
    #[cfg(test)]
    pub fn sources(&self) -> usize {
        self.last.len()
    }

    /// Forget senders quiet for an hour, then the oldest, leaving room for one
    /// more below `MAX_SOURCES`.
    fn prune(&mut self, now: i64) {
        self.last.retain(|_, (t, _)| now - *t < 3600);
        if self.last.len() >= MAX_SOURCES {
            let mut ages: Vec<((Kind, String), i64)> = self
                .last
                .iter()
                .map(|(k, (t, _))| (k.clone(), *t))
                .collect();
            ages.sort_by_key(|(_, t)| *t);
            // Room for the one about to be added.
            let extra = self.last.len() + 1 - MAX_SOURCES;
            for (k, _) in ages.into_iter().take(extra) {
                self.last.remove(&k);
            }
        }
    }

    pub fn alert(&mut self, e: &Event, host: &str, now: i64) -> Option<Alert> {
        if e.who.is_empty() {
            return None;
        }
        while self.sent.front().is_some_and(|&t| now - t >= 3600) {
            self.sent.pop_front();
        }
        let src = if e.source.is_empty() {
            e.who.clone()
        } else {
            e.source.clone()
        };
        let k = (e.kind, src);
        if !self.last.contains_key(&k) && self.last.len() >= MAX_SOURCES {
            self.prune(now);
        }
        let entry = self.last.entry(k).or_insert((i64::MIN / 2, 0));
        if now - entry.0 < ALERT_GAP {
            entry.1 = entry.1.saturating_add(1);
            return None;
        }
        if self.sent.len() >= self.max_per_hour {
            // Over the hourly cap: counted, said in the next alert.
            self.held = self.held.saturating_add(1);
            return None;
        }
        let repeats = entry.1;
        *entry = (now, 0);
        self.sent.push_back(now);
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
        if let Some(uid) = e.source.strip_prefix("uid:") {
            // The name is what the sender chose; the user id is not.
            body.push_str(&format!("\n(logged by user id {uid})"));
        }
        if repeats > 0 {
            body.push_str(&format!(
                "\n({repeats} more like this in the previous {} min)",
                ALERT_GAP / 60
            ));
        }
        if self.held > 0 {
            body.push_str(&format!(
                "\n({} more journal events were held back by the hourly limit)",
                self.held
            ));
            self.held = 0;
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
            source: "unit:app.service".into(),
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

    fn spoof(name: &str, uid: u32) -> Event {
        classify(&format!(
            r#"{{"MESSAGE":"x: No space left on device","SYSLOG_IDENTIFIER":"{name}","_COMM":"logger","_UID":"{uid}","_PID":"9"}}"#
        ))
        .unwrap()
    }

    #[test]
    fn a_user_cannot_flood_by_logging_under_many_names() {
        let mut lim = Limiter::default();
        // One user logs under 50 different names: one alert, since the
        // limit counts the user id journald recorded, not the chosen name.
        let a = lim.alert(&spoof("postgres", 1000), "h", 100).unwrap();
        assert!(a.body.contains("logged by user id 1000"), "{}", a.body);
        assert_eq!(a.key, "enospc:postgres", "the name is still shown");
        for i in 0..50 {
            assert!(lim
                .alert(&spoof(&format!("app{i}"), 1000), "h", 101)
                .is_none());
        }
        let b = lim
            .alert(&spoof("again", 1000), "h", 100 + ALERT_GAP)
            .unwrap();
        assert!(b.body.contains("50 more like this"), "{}", b.body);
        assert_eq!(lim.sources(), 1);
    }

    #[test]
    fn journal_alerts_have_a_global_hourly_cap_and_a_bounded_memory() {
        let mut lim = Limiter::default();
        let mut sent = 0;
        // Many distinct users (or units): at most the hourly cap goes out.
        for uid in 0..1000u32 {
            if lim.alert(&spoof("x", uid), "h", 1000).is_some() {
                sent += 1;
            }
        }
        assert_eq!(sent, JOURNAL_MAX_PER_HOUR);
        assert!(lim.sources() <= MAX_SOURCES, "{}", lim.sources());
        // An hour later the cap is free again, and says what was held back.
        let a = lim.alert(&spoof("y", 5000), "h", 1000 + 3600).unwrap();
        assert!(
            a.body.contains("held back by the hourly limit"),
            "{}",
            a.body
        );
        // Quiet senders are forgotten.
        lim.prune(1000 + 3 * 3600);
        assert_eq!(lim.sources(), 0);
    }

    #[test]
    fn the_source_comes_from_trusted_fields() {
        let k = classify(r#"{"MESSAGE":"EXT4-fs error (device sda1): x","_TRANSPORT":"kernel"}"#)
            .unwrap();
        assert_eq!(k.source, "kernel");
        let u = classify(r#"{"MESSAGE":"No space left on device","_SYSTEMD_UNIT":"db.service","SYSLOG_IDENTIFIER":"evil","_UID":"0"}"#)
            .unwrap();
        assert_eq!(u.source, "unit:db.service");
        assert_eq!(
            classify_kmsg("3,1,2,-;EXT4-fs error x").unwrap().source,
            "kernel"
        );
    }

    #[test]
    fn journal_lines_and_kmsg_records_are_forwarded_until_the_receiver_goes() {
        let (tx, rx) = std::sync::mpsc::sync_channel(2);
        let lines = concat!(
            r#"{"MESSAGE":"write: No space left on device","_SYSTEMD_UNIT":"a.service","_UID":"0"}"#,
            "\n",
            "unrelated\n",
            r#"{"MESSAGE":"Disk quota exceeded","_COMM":"cp","_UID":"1000"}"#,
            "\n",
            r#"{"MESSAGE":"Disk quota exceeded","_COMM":"cp","_UID":"1000"}"#,
            "\n",
        );
        // The third match finds the queue full and is dropped.
        assert!(!forward(std::io::Cursor::new(lines), &tx));
        let got: Vec<Event> = rx.try_iter().collect();
        assert_eq!(got.len(), 2);
        assert_eq!((got[0].kind, got[1].kind), (Kind::NoSpace, Kind::Quota));
        assert_eq!(got[1].source, "uid:1000");
        // Records come one per read, like /dev/kmsg; EOF ends the reader.
        let rec = "3,9,9,-;EXT4-fs error (device sdb1): bad block".as_bytes();
        assert!(!read_records(rec, &tx));
        assert_eq!(rx.try_recv().unwrap().kind, Kind::FsError);
        assert!(!tx.send_probe_closed());
        drop(rx);
        assert!(forward(std::io::Cursor::new(lines), &tx), "receiver gone");
        assert!(read_records(rec, &tx));
        assert!(tx.send_probe_closed());
    }
}
