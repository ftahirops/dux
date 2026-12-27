//! Database logs (owner-approved RISKY actions, never automatic):
//! MySQL/MariaDB binary logs purged through the server itself
//! (`PURGE BINARY LOGS BEFORE NOW() - INTERVAL N DAY`), PostgreSQL WAL
//! reported (size, inactive slots, archiver failures) with one inactive
//! replication slot dropped on typed confirmation of its name. WAL and
//! binlog files are never deleted directly. Clients run with fixed argument
//! vectors, the local socket and the system's own credentials file or peer
//! authentication; dux never asks for, passes or stores a password.

use super::activity::ProcessTable;
use super::preview::{Estimate, InstancePlan, Reason, Status};
use super::registry;
use super::schema::CleanerDef;
use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Binary logs newer than this many days are kept.
pub const BINLOG_KEEP_DAYS: u64 = 7;
const T30: Duration = Duration::from_secs(30);

// ------------------------------------------------------------------ MySQL

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binlog {
    pub name: String,
    pub size: u64,
}

pub fn valid_binlog_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// `mysql --batch --skip-column-names -e 'SHOW BINARY LOGS'`:
/// `Log_name\tFile_size[\tEncrypted]` rows in index order.
pub fn parse_show_binary_logs(text: &str) -> Result<Vec<Binlog>, String> {
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let mut f = line.split('\t');
        let name = f.next().unwrap_or("");
        let size = f
            .next()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .ok_or_else(|| "SHOW BINARY LOGS row without a size".to_string())?;
        if !valid_binlog_name(name) {
            return Err("binary log name is not a plain file name".into());
        }
        out.push(Binlog {
            name: name.to_string(),
            size,
        });
    }
    Ok(out)
}

/// Logs `PURGE BINARY LOGS BEFORE <cutoff>` removes: in index order, every
/// log whose file mtime is before the cutoff, stopping at the first newer
/// one, never the last (current) log. A log without an mtime stops the scan.
pub fn binlog_purge_set(
    logs: &[Binlog],
    mtimes: &BTreeMap<String, i64>,
    now: i64,
    keep_days: u64,
) -> Vec<Binlog> {
    let cutoff = now.saturating_sub((keep_days as i64).saturating_mul(86_400));
    let mut out = Vec::new();
    let Some((_current, older)) = logs.split_last() else {
        return out;
    };
    for l in older {
        match mtimes.get(&l.name) {
            Some(&t) if t < cutoff => out.push(l.clone()),
            _ => break,
        }
    }
    out
}

/// Replication guard: `None` when purging cannot hurt a connected replica.
/// Every binlog dump thread must report that it has sent everything
/// ("Source/Master has sent all binlog to replica/slave").
pub fn replica_block_reason(registered: usize, dump_states: &[String]) -> Option<String> {
    for s in dump_states {
        let l = s.to_ascii_lowercase();
        if !l.contains("has sent all binlog to") {
            return Some(format!(
                "a connected replica is still reading binary logs (state: {})",
                s.chars()
                    .filter(|c| !c.is_control())
                    .take(80)
                    .collect::<String>()
            ));
        }
    }
    if registered > 0 && dump_states.is_empty() {
        return Some(format!(
            "{registered} replica(s) registered but none connected; they may need the logs when they reconnect"
        ));
    }
    None
}

/// Rows of `SELECT COMMAND, STATE FROM information_schema.PROCESSLIST
/// WHERE COMMAND LIKE 'Binlog Dump%'` → states.
pub fn parse_dump_states(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.split_once('\t').map(|(_, s)| s).unwrap_or("").to_string())
        .collect()
}

pub struct MysqlFacts {
    pub logs: Vec<Binlog>,
    pub dir: PathBuf,
    pub mtimes: BTreeMap<String, i64>,
    /// `Some(reason)` when replicas refuse the purge.
    pub replica_block: Option<String>,
}

pub fn purge_sql(keep_days: u64) -> String {
    format!("PURGE BINARY LOGS BEFORE NOW() - INTERVAL {keep_days} DAY")
}

pub fn plan_mysql_with(
    def: &CleanerDef,
    facts: Result<MysqlFacts, String>,
    client_args: &[String],
    now: i64,
) -> InstancePlan {
    let facts = match facts {
        Ok(f) => f,
        Err(e) => {
            let mut p = registry::base_instance_from_def(
                def,
                "/var/lib/mysql".into(),
                "/var/lib/mysql".into(),
                0,
            );
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.manual_hint = format!("MySQL facts unavailable ({}); nothing offered", short(&e));
            p.finalize_status();
            return p;
        }
    };
    let mut p = registry::base_instance_from_def(def, facts.dir.clone(), facts.dir.clone(), 0);
    p.observed_at = now;
    p.estimate = Estimate::Allocated;
    let set = binlog_purge_set(&facts.logs, &facts.mtimes, now, BINLOG_KEEP_DAYS);
    p.packages = set.iter().map(|b| (b.name.clone(), None)).collect();
    p.native_items = set.len() as u64;
    p.native_bytes = Some(set.iter().fold(0u64, |a, b| a.saturating_add(b.size)));
    let total: u64 = facts
        .logs
        .iter()
        .fold(0u64, |a, b| a.saturating_add(b.size));
    p.manual_hint = format!(
        "{} binary logs ({} bytes); purges {} older than {BINLOG_KEEP_DAYS} days, keeps the current log {}",
        facts.logs.len(),
        total,
        set.len(),
        facts.logs.last().map(|l| l.name.as_str()).unwrap_or("-")
    );
    if let Some(r) = facts.replica_block {
        p.status = Status::Blocked;
        p.reason = Some(Reason::PolicyDenied);
        p.manual_hint = format!("Refused: {r}. {}", p.manual_hint);
    } else if set.is_empty() {
        p.status = Status::Blocked;
        p.reason = Some(Reason::Retained);
    } else if crate::protect::check(&facts.dir).is_err() {
        p.status = Status::Blocked;
        p.reason = Some(Reason::Protected);
    } else {
        // runuser keeps the dux convention: the scope the never-touch list
        // checks is the binlog folder.
        let mut args: Vec<String> = vec![
            "-u".into(),
            "root".into(),
            "--".into(),
            "env".into(),
            format!("DUX_SCOPE={}", facts.dir.display()),
            "mysql".into(),
        ];
        args.extend(client_args.iter().cloned());
        args.extend(["--batch".into(), "-e".into(), purge_sql(BINLOG_KEEP_DAYS)]);
        p.native_program = Some("runuser".into());
        p.native_args = args;
    }
    if p.status != Status::Eligible {
        p.finalize_status();
    }
    p
}

fn trusted_cnf(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| {
        m.is_file()
            && !m.file_type().is_symlink()
            && m.uid() == 0
            && m.permissions().mode() & 0o022 == 0
    })
}

/// The system's credentials file (`--defaults-file` must come first), else
/// root's own `~/.my.cnf` / socket authentication through the defaults.
pub fn mysql_client_args() -> Vec<String> {
    let deb = Path::new("/etc/mysql/debian.cnf");
    if trusted_cnf(deb) {
        vec![format!("--defaults-file={}", deb.display())]
    } else {
        Vec::new()
    }
}

fn mysql_query(client: &[String], sql: &str) -> Result<String, String> {
    let mut args: Vec<&str> = client.iter().map(String::as_str).collect();
    args.extend(["--batch", "--skip-column-names", "-e", sql]);
    let out = super::pkg::run_pinned("mysql", &args, T30)?;
    if !out.status.success() {
        return Err(format!("mysql exited {}", out.status.code().unwrap_or(-1)));
    }
    String::from_utf8(out.stdout).map_err(|_| "mysql output not UTF-8".into())
}

pub fn mysql_facts(client: &[String]) -> Result<MysqlFacts, String> {
    let logs = parse_show_binary_logs(&mysql_query(client, "SHOW BINARY LOGS")?)?;
    let base = mysql_query(client, "SELECT @@log_bin_basename")?;
    let base = PathBuf::from(base.trim());
    let dir = base
        .parent()
        .filter(|d| d.is_absolute() && d.components().count() >= 3)
        .ok_or_else(|| "log_bin_basename has no usable folder".to_string())?
        .to_path_buf();
    let mut mtimes = BTreeMap::new();
    for l in &logs {
        if let Ok(m) = std::fs::symlink_metadata(dir.join(&l.name)) {
            if m.is_file() {
                mtimes.insert(l.name.clone(), m.mtime());
            }
        }
    }
    let registered = mysql_query(client, "SHOW REPLICAS")
        .or_else(|_| mysql_query(client, "SHOW SLAVE HOSTS"))?
        .lines()
        .filter(|l| !l.is_empty())
        .count();
    let dumps = parse_dump_states(&mysql_query(
        client,
        "SELECT COMMAND, STATE FROM information_schema.PROCESSLIST WHERE COMMAND LIKE 'Binlog Dump%'",
    )?);
    Ok(MysqlFacts {
        logs,
        dir,
        mtimes,
        replica_block: replica_block_reason(registered, &dumps),
    })
}

/// Apply-time: replicas still allow it and what `BEFORE` would purge now is
/// a non-empty subset of the previewed logs.
pub fn recheck_mysql(p: &InstancePlan) -> bool {
    let Ok(f) = mysql_facts(&mysql_client_args()) else {
        return false;
    };
    if f.replica_block.is_some() || f.dir != p.target {
        return false;
    }
    let set = binlog_purge_set(
        &f.logs,
        &f.mtimes,
        crate::util::now_secs(),
        BINLOG_KEEP_DAYS,
    );
    super::kube::subset_nonempty(set.iter().map(|b| b.name.as_str()), &p.packages)
}

// ------------------------------------------------------------- PostgreSQL

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub name: String,
    pub kind: String,
    pub active: bool,
    /// Bytes of WAL the slot holds back (`-1` in SQL = unknown → None).
    pub retained: Option<u64>,
}

/// PostgreSQL slot names: lower-case letters, digits and underscore, ≤ 63.
pub fn valid_slot_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

pub const SLOTS_SQL: &str = "SELECT slot_name, slot_type, active::int, coalesce(pg_wal_lsn_diff(CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_lsn() END, restart_lsn), -1)::bigint FROM pg_replication_slots ORDER BY slot_name";
pub const WAL_SQL: &str = "SELECT current_setting('data_directory'), (SELECT coalesce(sum(size), 0) FROM pg_ls_waldir())::bigint, (SELECT count(*) FROM pg_ls_waldir())::bigint";
pub const ARCHIVER_SQL: &str = "SELECT current_setting('archive_mode'), archived_count, failed_count, coalesce(last_failed_wal, ''), coalesce(extract(epoch FROM last_failed_time)::bigint, 0), coalesce(extract(epoch FROM last_archived_time)::bigint, 0) FROM pg_stat_archiver";

/// `psql -At -F '\t'` rows of [`SLOTS_SQL`].
pub fn parse_slots(text: &str) -> Result<Vec<Slot>, String> {
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 4 || !valid_slot_name(f[0]) || !matches!(f[1], "physical" | "logical") {
            return Err("pg_replication_slots row has an unexpected shape".into());
        }
        let active = match f[2] {
            "1" => true,
            "0" => false,
            _ => return Err("slot active flag unreadable".into()),
        };
        let r: i64 = f[3]
            .parse()
            .map_err(|_| "slot lsn diff unreadable".to_string())?;
        out.push(Slot {
            name: f[0].into(),
            kind: f[1].into(),
            active,
            retained: u64::try_from(r).ok(),
        });
    }
    Ok(out)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wal {
    pub data_dir: PathBuf,
    pub bytes: u64,
    pub files: u64,
}

pub fn parse_wal(text: &str) -> Result<Wal, String> {
    let line = text
        .lines()
        .next()
        .ok_or_else(|| "no WAL row".to_string())?;
    let f: Vec<&str> = line.split('\t').collect();
    if f.len() != 3 || !f[0].starts_with('/') || f[0].contains("..") {
        return Err("WAL row has an unexpected shape".into());
    }
    Ok(Wal {
        data_dir: PathBuf::from(f[0]),
        bytes: f[1]
            .parse()
            .map_err(|_| "WAL size unreadable".to_string())?,
        files: f[2]
            .parse()
            .map_err(|_| "WAL count unreadable".to_string())?,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Archiver {
    pub mode: String,
    pub archived: u64,
    pub failed: u64,
    pub last_failed_wal: String,
    pub last_failed: i64,
    pub last_archived: i64,
}

impl Archiver {
    /// Failing now: the last failure is newer than the last success.
    pub fn failing(&self) -> bool {
        self.mode != "off" && self.failed > 0 && self.last_failed > self.last_archived
    }
}

pub fn parse_archiver(text: &str) -> Result<Archiver, String> {
    let line = text
        .lines()
        .next()
        .ok_or_else(|| "no archiver row".to_string())?;
    let f: Vec<&str> = line.split('\t').collect();
    if f.len() != 6 {
        return Err("pg_stat_archiver row has an unexpected shape".into());
    }
    let n = |s: &str| {
        s.parse::<i64>()
            .map_err(|_| "archiver number unreadable".to_string())
    };
    Ok(Archiver {
        mode: f[0]
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(16)
            .collect(),
        archived: n(f[1])?.max(0) as u64,
        failed: n(f[2])?.max(0) as u64,
        last_failed_wal: f[3]
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
            .take(64)
            .collect(),
        last_failed: n(f[4])?,
        last_archived: n(f[5])?,
    })
}

pub fn drop_slot_sql(slot: &str) -> Option<String> {
    valid_slot_name(slot).then(|| {
        format!("SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name = '{slot}' AND NOT active")
    })
}

/// One RISKY instance per slot: inactive slots are droppable on typed
/// confirmation of the slot name, active ones are shown blocked (busy).
pub fn plan_slots_with(
    def: &CleanerDef,
    wal: &Result<Wal, String>,
    slots: Result<Vec<Slot>, String>,
) -> Vec<InstancePlan> {
    let (wal, slots) = match (wal, slots) {
        (Ok(w), Ok(s)) => (w, s),
        _ => {
            let mut p = registry::base_instance_from_def(
                def,
                "/var/lib/postgresql".into(),
                "/var/lib/postgresql".into(),
                0,
            );
            p.status = Status::Blocked;
            p.reason = Some(Reason::VisibilityUnknown);
            p.manual_hint =
                "PostgreSQL could not be queried as the postgres user; nothing offered".into();
            p.finalize_status();
            return vec![p];
        }
    };
    let mut out = Vec::new();
    for s in slots {
        let target = wal.data_dir.join("pg_replslot").join(&s.name);
        let mut p = registry::base_instance_from_def(def, target, wal.data_dir.clone(), 0);
        p.estimate = Estimate::Estimated;
        p.confirm_token = Some(s.name.clone());
        p.native_items = 1;
        p.native_bytes = s.retained;
        p.packages = vec![(s.name.clone(), Some(s.kind.clone()))];
        p.manual_hint = format!(
            "{} slot {} holds about {} of WAL; PostgreSQL recycles it after the next checkpoint once the slot is dropped",
            s.kind,
            s.name,
            s.retained.map(|b| crate::util::human(b as i64)).unwrap_or_else(|| "an unknown amount".into())
        );
        if s.active {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Busy);
            p.manual_hint = format!(
                "slot {} is active (a consumer is connected); never dropped",
                s.name
            );
        } else if crate::protect::check(&wal.data_dir).is_err() {
            p.status = Status::Blocked;
            p.reason = Some(Reason::Protected);
        } else if let Some(sql) = drop_slot_sql(&s.name) {
            p.native_program = Some("runuser".into());
            p.native_args = vec![
                "-u".into(),
                "postgres".into(),
                "--".into(),
                "env".into(),
                format!("DUX_SCOPE={}", wal.data_dir.join("pg_wal").display()),
                "psql".into(),
                "-X".into(),
                "-q".into(),
                "-At".into(),
                "-v".into(),
                "ON_ERROR_STOP=1".into(),
                "-c".into(),
                sql,
            ];
        } else {
            p.status = Status::Blocked;
            p.reason = Some(Reason::PolicyDenied);
        }
        if p.status != Status::Eligible {
            p.finalize_status();
        }
        out.push(p);
    }
    if out.is_empty() {
        let mut p = registry::base_instance_from_def(
            def,
            wal.data_dir.join("pg_replslot"),
            wal.data_dir.clone(),
            0,
        );
        p.status = Status::Blocked;
        p.reason = Some(Reason::Retained);
        p.manual_hint = "no replication slots".into();
        p.finalize_status();
        out.push(p);
    }
    out
}

/// Report-only WAL row: size, inactive slots holding WAL, archiver
/// failures. `pg_archivecleanup` is only ever suggested, because which WAL
/// the base backups still need cannot be determined from the server.
pub fn plan_wal_report_with(
    def: &CleanerDef,
    wal: &Result<Wal, String>,
    slots: &Result<Vec<Slot>, String>,
    archiver: &Result<Archiver, String>,
) -> InstancePlan {
    let Ok(w) = wal else {
        let mut p = registry::base_instance_from_def(
            def,
            "/var/lib/postgresql".into(),
            "/var/lib/postgresql".into(),
            0,
        );
        p.report_only = true;
        p.status = Status::Blocked;
        p.reason = Some(Reason::VisibilityUnknown);
        p.finalize_status();
        return p;
    };
    let mut p =
        registry::base_instance_from_def(def, w.data_dir.join("pg_wal"), w.data_dir.clone(), 0);
    p.report_only = true;
    p.estimate = Estimate::Estimated;
    let inactive: Vec<&Slot> = slots
        .as_ref()
        .map(|s| s.iter().filter(|s| !s.active).collect())
        .unwrap_or_default();
    let held: u64 = inactive
        .iter()
        .filter_map(|s| s.retained)
        .fold(0u64, u64::saturating_add);
    let failing = archiver.as_ref().map(|a| a.failing()).unwrap_or(false);
    let mut hint = format!(
        "pg_wal: {} in {} files.",
        crate::util::human(w.bytes as i64),
        w.files
    );
    if !inactive.is_empty() {
        hint.push_str(&format!(
            " Inactive slots holding WAL: {} (about {}); see builtin.pg-inactive-slot.",
            inactive
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            crate::util::human(held as i64)
        ));
    }
    if let Ok(a) = archiver {
        if failing {
            hint.push_str(&format!(
                " archive_command is failing ({} failures, last on {}): WAL piles up until it succeeds; fix the command, never delete pg_wal files.",
                a.failed, a.last_failed_wal
            ));
        }
    } else {
        hint.push_str(" pg_stat_archiver unreadable.");
    }
    hint.push_str(" For a WAL archive folder, `pg_archivecleanup <archive> <oldest WAL your oldest base backup needs>` is yours to run: dux cannot tell which WAL your backups need.");
    p.manual_hint = hint;
    p.native_items = inactive.len() as u64 + u64::from(failing);
    p.native_bytes = Some(held);
    if p.native_items == 0 {
        p.status = Status::Blocked;
        p.reason = Some(Reason::Retained);
    }
    p.finalize_status();
    p
}

fn psql(sql: &str) -> Result<String, String> {
    let out = super::pkg::run_pinned(
        "runuser",
        &[
            "-u",
            "postgres",
            "--",
            "psql",
            "-X",
            "-q",
            "-At",
            "-F",
            "\t",
            "-v",
            "ON_ERROR_STOP=1",
            "-c",
            sql,
        ],
        T30,
    )?;
    if !out.status.success() {
        return Err(format!("psql exited {}", out.status.code().unwrap_or(-1)));
    }
    String::from_utf8(out.stdout).map_err(|_| "psql output not UTF-8".into())
}

fn postgres_present() -> bool {
    super::pkg::trusted_tool("psql").is_some()
        && super::pkg::trusted_tool("runuser").is_some()
        && std::fs::read_to_string("/etc/passwd")
            .is_ok_and(|t| t.lines().any(|l| l.starts_with("postgres:")))
}

/// Apply-time: the slot still exists and is still inactive.
pub fn recheck_slot(p: &InstancePlan) -> bool {
    let Some(name) = p.confirm_token.as_deref() else {
        return false;
    };
    psql(SLOTS_SQL)
        .and_then(|t| parse_slots(&t))
        .is_ok_and(|s| s.iter().any(|s| s.name == name && !s.active))
}

pub fn collect(def: &CleanerDef, _table: &ProcessTable) -> Vec<InstancePlan> {
    match def.provider.as_str() {
        "mysql_binlogs" => {
            if super::pkg::trusted_tool("mysql").is_none() {
                let mut p = registry::base_instance_from_def(
                    def,
                    "/var/lib/mysql".into(),
                    "/var/lib/mysql".into(),
                    0,
                );
                p.status = Status::Unavailable;
                p.reason = Some(Reason::MissingTool);
                p.finalize_status();
                return vec![p];
            }
            let client = mysql_client_args();
            vec![plan_mysql_with(
                def,
                mysql_facts(&client),
                &client,
                crate::util::now_secs(),
            )]
        }
        "pg_replication_slot" | "pg_wal_report" => {
            if !postgres_present() {
                let mut p = registry::base_instance_from_def(
                    def,
                    "/var/lib/postgresql".into(),
                    "/var/lib/postgresql".into(),
                    0,
                );
                p.status = Status::Unavailable;
                p.reason = Some(Reason::MissingTool);
                p.finalize_status();
                return vec![p];
            }
            let wal = psql(WAL_SQL).and_then(|t| parse_wal(&t));
            let slots = psql(SLOTS_SQL).and_then(|t| parse_slots(&t));
            if def.provider == "pg_wal_report" {
                let arch = psql(ARCHIVER_SQL).and_then(|t| parse_archiver(&t));
                vec![plan_wal_report_with(def, &wal, &slots, &arch)]
            } else {
                plan_slots_with(def, &wal, slots)
            }
        }
        _ => Vec::new(),
    }
}

fn short(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(160).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaners::apply::{verify_confirmation, ConfirmMethod};

    fn def_for(provider: &str) -> CleanerDef {
        registry::builtin_defs()
            .unwrap()
            .into_iter()
            .find(|d| d.provider == provider)
            .unwrap()
    }

    const BINLOGS: &str = "binlog.000041\t1073742000\tNo\nbinlog.000042\t1073741900\tNo\nbinlog.000043\t524288000\tNo\nbinlog.000044\t1024\tNo\n";

    fn facts(now: i64, block: Option<String>) -> MysqlFacts {
        let logs = parse_show_binary_logs(BINLOGS).unwrap();
        let mut m = BTreeMap::new();
        m.insert("binlog.000041".into(), now - 20 * 86_400);
        m.insert("binlog.000042".into(), now - 10 * 86_400);
        m.insert("binlog.000043".into(), now - 2 * 86_400);
        m.insert("binlog.000044".into(), now - 30 * 86_400); // odd mtime: still current
        MysqlFacts {
            logs,
            dir: "/var/lib/mysql".into(),
            mtimes: m,
            replica_block: block,
        }
    }

    #[test]
    fn binlog_fixture_purge_set_never_current() {
        let now = 1_800_000_000;
        let f = facts(now, None);
        assert_eq!(f.logs.len(), 4);
        let set = binlog_purge_set(&f.logs, &f.mtimes, now, 7);
        let names: Vec<&str> = set.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["binlog.000041", "binlog.000042"]);
        // Even with every log ancient, the current (last) log stays.
        let mut all_old = f.mtimes.clone();
        for v in all_old.values_mut() {
            *v = now - 100 * 86_400;
        }
        let set = binlog_purge_set(&f.logs, &all_old, now, 7);
        assert!(set.iter().all(|b| b.name != "binlog.000044"));
        assert_eq!(set.len(), 3);
        assert!(
            binlog_purge_set(&f.logs[..1], &all_old, now, 7).is_empty(),
            "only the current log"
        );
        assert!(parse_show_binary_logs("bin'log.1\t5\n").is_err());
        assert!(parse_show_binary_logs("binlog.1\tx\n").is_err());

        let def = def_for("mysql_binlogs");
        let client = vec!["--defaults-file=/etc/mysql/debian.cnf".to_string()];
        let p = plan_mysql_with(&def, Ok(facts(now, None)), &client, now);
        assert_eq!(p.status, Status::Eligible);
        assert_eq!(p.eligible_bytes(), Some(1073742000 + 1073741900));
        assert_eq!(p.native_program.as_deref(), Some("runuser"));
        assert_eq!(
            p.native_args.last().unwrap(),
            "PURGE BINARY LOGS BEFORE NOW() - INTERVAL 7 DAY"
        );
        assert!(p
            .native_args
            .contains(&"--defaults-file=/etc/mysql/debian.cnf".to_string()));
        assert!(p
            .native_args
            .iter()
            .all(|a| !a.to_lowercase().contains("password")));
        // RISKY: never with --yes; typed confirmation of the target only.
        assert!(verify_confirmation(&p, &ConfirmMethod::YesFlag).is_err());
        assert!(
            verify_confirmation(&p, &ConfirmMethod::TypedPath("/var/lib/mysql".into())).is_ok()
        );
    }

    #[test]
    fn lagging_or_missing_replicas_refuse() {
        let ok =
            vec!["Source has sent all binlog to replica; waiting for more updates".to_string()];
        assert_eq!(replica_block_reason(1, &ok), None);
        assert_eq!(
            replica_block_reason(
                0,
                &["Master has sent all binlog to slave; waiting for more updates".into()]
            ),
            None
        );
        assert!(replica_block_reason(1, &["Sending binlog event to replica".into()]).is_some());
        assert!(
            replica_block_reason(2, &[]).is_some(),
            "registered but disconnected"
        );
        assert_eq!(replica_block_reason(0, &[]), None);
        assert_eq!(
            parse_dump_states("Binlog Dump GTID\tSource has sent all binlog to replica; waiting for more updates\n"),
            ok
        );
        let now = 1_800_000_000;
        let def = def_for("mysql_binlogs");
        let p = plan_mysql_with(
            &def,
            Ok(facts(
                now,
                Some("a connected replica is still reading".into()),
            )),
            &[],
            now,
        );
        assert_eq!(p.status, Status::Blocked);
        assert_eq!(p.reason, Some(Reason::PolicyDenied));
        assert!(p.native_program.is_none());
        assert!(p.manual_hint.contains("replica"));
        let e = plan_mysql_with(&def, Err("access denied".into()), &[], now);
        assert_eq!(e.reason, Some(Reason::VisibilityUnknown));
    }

    #[test]
    fn pg_fixtures_slots_wal_archiver() {
        let slots = parse_slots("old_standby\tphysical\t0\t53687091200\nlive_sub\tlogical\t1\t1024\nunknown_lsn\tphysical\t0\t-1\n").unwrap();
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[2].retained, None);
        assert!(parse_slots("Bad-Name\tphysical\t0\t1\n").is_err());
        assert!(parse_slots("x\tphysical\tt\t1\n").is_err());
        let wal = parse_wal("/var/lib/postgresql/16/main\t68719476736\t4096\n").unwrap();
        assert_eq!(wal.files, 4096);
        assert!(parse_wal("relative\t1\t1\n").is_err());
        let arch = parse_archiver("on\t120\t7\t00000001000000A00000002F\t1800000100\t1800000000\n")
            .unwrap();
        assert!(arch.failing());
        let healthy =
            parse_archiver("on\t120\t7\t00000001000000A00000002F\t1700000000\t1800000000\n")
                .unwrap();
        assert!(!healthy.failing());

        let def = def_for("pg_replication_slot");
        let plans = plan_slots_with(&def, &Ok(wal.clone()), Ok(slots.clone()));
        assert_eq!(plans.len(), 3);
        let old = plans
            .iter()
            .find(|p| p.confirm_token.as_deref() == Some("old_standby"))
            .unwrap();
        assert_eq!(old.status, Status::Eligible);
        assert_eq!(old.eligible_bytes(), Some(53687091200));
        assert!(old
            .native_args
            .last()
            .unwrap()
            .contains("slot_name = 'old_standby' AND NOT active"));
        assert!(old.native_args.contains(&"postgres".to_string()));
        // Active slot: never droppable.
        let live = plans
            .iter()
            .find(|p| p.confirm_token.as_deref() == Some("live_sub"))
            .unwrap();
        assert_eq!(live.status, Status::Blocked);
        assert_eq!(live.reason, Some(Reason::Busy));
        assert!(live.native_program.is_none());
        // Typed confirmation must be the slot name; --yes refused.
        assert!(verify_confirmation(old, &ConfirmMethod::YesFlag).is_err());
        assert!(verify_confirmation(
            old,
            &ConfirmMethod::TypedPath(old.target.to_string_lossy().into_owned())
        )
        .is_err());
        assert!(verify_confirmation(old, &ConfirmMethod::TypedPath("old_standby".into())).is_ok());
        assert!(drop_slot_sql("x'; DROP TABLE t; --").is_none());

        let r = plan_wal_report_with(
            &def_for("pg_wal_report"),
            &Ok(wal.clone()),
            &Ok(slots),
            &Ok(arch),
        );
        assert!(r.report_only && r.native_program.is_none());
        assert_eq!(r.status, Status::Eligible);
        assert!(
            r.manual_hint.contains("old_standby")
                && r.manual_hint.contains("archive_command is failing")
        );
        assert!(r.manual_hint.contains("pg_archivecleanup"));
        let calm = plan_wal_report_with(
            &def_for("pg_wal_report"),
            &Ok(wal),
            &Ok(vec![]),
            &Ok(healthy),
        );
        assert_eq!(calm.reason, Some(Reason::Retained));
        let down = plan_slots_with(&def, &Err("no".into()), Ok(vec![]));
        assert_eq!(down[0].reason, Some(Reason::VisibilityUnknown));
    }

    #[test]
    fn mysql_edge_cases_without_a_server() {
        let now = 1_800_000_000;
        assert!(binlog_purge_set(&[], &BTreeMap::new(), now, 7).is_empty());
        let def = def_for("mysql_binlogs");
        // Nothing old enough: retained, no command.
        let mut young = facts(now, None);
        for v in young.mtimes.values_mut() {
            *v = now;
        }
        let r = plan_mysql_with(&def, Ok(young), &[], now);
        assert_eq!(r.reason, Some(Reason::Retained));
        assert!(r.native_program.is_none());
        // A binlog folder on (or containing) the never-touch list: refused
        // when this host's list covers it.
        let mut root = facts(now, None);
        root.dir = "/".into();
        let r = plan_mysql_with(&def, Ok(root), &[], now);
        if crate::protect::check(Path::new("/")).is_err() {
            assert_eq!(r.reason, Some(Reason::Protected));
            assert!(r.native_program.is_none());
        } else {
            assert_eq!(r.status, Status::Eligible);
        }
        // Credentials: only a root-owned, not group/world-writable file.
        let args = mysql_client_args();
        assert!(args.is_empty() || args == ["--defaults-file=/etc/mysql/debian.cnf"]);
        assert!(!trusted_cnf(Path::new("/nonexistent-dux.cnf")));
        // A root-owned file nobody else can write qualifies (where it is so).
        let passwd = Path::new("/etc/passwd");
        if let Ok(m) = std::fs::symlink_metadata(passwd) {
            assert_eq!(
                trusted_cnf(passwd),
                m.uid() == 0 && m.permissions().mode() & 0o022 == 0
            );
        }
        assert!(!trusted_cnf(Path::new("/tmp")), "a folder is not a file");
        if crate::cleaners::pkg::trusted_tool("mysql").is_none() {
            assert!(mysql_facts(&[]).is_err());
            let p = registry::base_instance_from_def(&def, "/x".into(), "/x".into(), 0);
            assert!(!recheck_mysql(&p));
        }
        assert_eq!(parse_dump_states("Binlog Dump\n"), vec![String::new()]);
        assert_eq!(short("a\u{7}b"), "ab");
    }

    #[test]
    fn pg_edge_cases_without_a_server() {
        assert!(parse_archiver("on\t1\t2\n").is_err());
        assert!(parse_archiver("").is_err());
        assert!(parse_archiver("on\tx\t0\t\t0\t0\n").is_err());
        assert!(parse_wal("").is_err());
        assert!(parse_wal("/a/../b\t1\t1\n").is_err());
        assert!(parse_wal("/a\tx\t1\n").is_err());
        assert!(parse_wal("/a\t1\tx\n").is_err());
        assert!(parse_slots("a\tphysical\t0\tx\n").is_err());
        assert!(!Archiver {
            mode: "off".into(),
            failed: 3,
            last_failed: 9,
            ..Default::default()
        }
        .failing());

        let def = def_for("pg_replication_slot");
        let wal = Wal {
            data_dir: "/var/lib/postgresql/16/main".into(),
            bytes: 1 << 30,
            files: 64,
        };
        // No slots at all: one retained row.
        let none = plan_slots_with(&def, &Ok(wal.clone()), Ok(vec![]));
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].reason, Some(Reason::Retained));
        // A name the SQL builder refuses never gets a command.
        let odd = Slot {
            name: "Odd-Name".into(),
            kind: "physical".into(),
            active: false,
            retained: Some(1),
        };
        let r = plan_slots_with(&def, &Ok(wal.clone()), Ok(vec![odd.clone()]));
        assert_eq!(r[0].reason, Some(Reason::PolicyDenied));
        assert!(r[0].native_program.is_none());
        // A data folder on the never-touch list (when this host lists one).
        let mut root = wal.clone();
        root.data_dir = "/".into();
        let ok = Slot {
            name: "old".into(),
            ..odd
        };
        let r = plan_slots_with(&def, &Ok(root), Ok(vec![ok]));
        if crate::protect::check(Path::new("/")).is_err() {
            assert_eq!(r[0].reason, Some(Reason::Protected));
        }

        // WAL report: unreadable WAL, unreadable archiver.
        let rep = def_for("pg_wal_report");
        let down = plan_wal_report_with(
            &rep,
            &Err("x".into()),
            &Ok(vec![]),
            &Ok(Archiver::default()),
        );
        assert!(down.report_only);
        assert_eq!(down.reason, Some(Reason::VisibilityUnknown));
        let a = plan_wal_report_with(&rep, &Ok(wal), &Err("x".into()), &Err("x".into()));
        assert!(a.manual_hint.contains("pg_stat_archiver unreadable"));
        assert_eq!(a.reason, Some(Reason::Retained));

        // A slot recheck needs the confirmed name.
        let p = registry::base_instance_from_def(&def, "/x".into(), "/x".into(), 0);
        assert!(!recheck_slot(&p));
        let mut other = def.clone();
        other.provider = "no_such_provider".into();
        assert!(collect(&other, &ProcessTable::default()).is_empty());
        if !postgres_present() {
            let c = collect(&def, &ProcessTable::default());
            assert_eq!(c[0].reason, Some(Reason::MissingTool));
        }
    }
}
