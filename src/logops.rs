//! Log maintenance actions (one `cleanup::Action::Log` variant): compress a
//! rotated log, write a logrotate rule dux proposes, remove a rule dux
//! wrote. `cleanup::apply` runs them with its usual checks (never-touch,
//! kill switch, audit intent and result).
//!
//! Undo: a written rule is removed by `RemoveRule` on the same path (`dux
//! logs --remove-rule NAME`); `undo_of` returns that action for a write, so
//! an undo command can offer it from the audit log. A compressed log is not
//! undone (gunzip restores it; nothing is lost).

use crate::cleanup::PlannedFile;
use crate::fix::Safety;
use anyhow::Result;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub enum LogOp {
    /// gzip one rotated, uncompressed log next to itself, remove the original.
    Compress { file: PlannedFile },
    /// Write a new rule file in /etc/logrotate.d (never over an existing file).
    WriteRule { path: PathBuf, content: String },
    /// Remove a rule file dux wrote (name dux-*, dux's header).
    RemoveRule { path: PathBuf },
}

impl LogOp {
    /// The main path it changes.
    pub fn path(&self) -> &Path {
        match self {
            LogOp::Compress { file } => &file.path,
            LogOp::WriteRule { path, .. } | LogOp::RemoveRule { path } => path,
        }
    }

    /// Every path it changes, for never-touch and approved-folder checks.
    pub fn targets(&self) -> Vec<PathBuf> {
        match self {
            LogOp::Compress { file } => {
                vec![file.path.clone(), crate::compress::gz_path(&file.path)]
            }
            LogOp::WriteRule { path, .. } | LogOp::RemoveRule { path } => vec![path.clone()],
        }
    }

    /// The audit log's name for it.
    pub fn label(&self) -> String {
        match self {
            LogOp::Compress { file } => format!("compress_rotated_log({})", file.path.display()),
            LogOp::WriteRule { path, .. } => format!(
                "write_logrotate_rule({}; undo: dux logs --remove-rule {})",
                path.display(),
                path.file_name().unwrap_or_default().to_string_lossy()
            ),
            LogOp::RemoveRule { path } => format!("remove_logrotate_rule({})", path.display()),
        }
    }

    /// Every check `apply` makes, nothing changed (`dux fix --dry-run`).
    pub fn check(&self) -> Result<String> {
        match self {
            LogOp::Compress { file } => crate::compress::check(file),
            LogOp::WriteRule { path, content } => {
                crate::logrotate::check_write(path, content)?;
                Ok(format!(
                    "would write {} ({} lines), then check it with logrotate -d",
                    path.display(),
                    content.lines().count()
                ))
            }
            LogOp::RemoveRule { path } => {
                crate::logrotate::check_remove(path)?;
                Ok(format!("would remove {}", path.display()))
            }
        }
    }

    pub fn apply(&self) -> Result<()> {
        match self {
            LogOp::Compress { file } => crate::compress::compress(file),
            LogOp::WriteRule { path, content } => crate::logrotate::write_rule(path, content),
            LogOp::RemoveRule { path } => crate::logrotate::remove_rule(path),
        }
    }

    /// Rating, why and undo (spec CLN-1).
    pub fn rating(&self) -> (Safety, &'static str, &'static str) {
        match self {
            LogOp::Compress { .. } => (
                Safety::Safe,
                "Compresses an old rotated copy of a log with gzip (about 90 % smaller); open files and the newest copy logrotate compresses itself are left alone.",
                "gunzip restores it; nothing is lost.",
            ),
            LogOp::WriteRule { .. } => (
                Safety::Caution,
                "Writes a new logrotate rule so this log is rotated daily or at 100 MiB, 7 compressed copies kept; older copies are deleted by logrotate from then on. Checked with logrotate -d and removed again if it fails.",
                "dux logs --remove-rule NAME removes the rule; rotated copies stay.",
            ),
            LogOp::RemoveRule { .. } => (
                Safety::Caution,
                "Removes a logrotate rule dux wrote; the log is no longer rotated by it.",
                "Write it again from dux logs --fix.",
            ),
        }
    }

    /// What to show in full before it is applied: the rule text.
    pub fn preview(&self) -> Option<String> {
        match self {
            LogOp::WriteRule { content, .. } => {
                let mut s = content.clone();
                if content.contains("copytruncate") {
                    s.push_str("# copytruncate: the writer keeps the log open and dux knows no reload for it; lines written during the copy can be lost\n");
                } else {
                    s.push_str("# no copytruncate: no process had the log open; it is renamed and a new one is started on the next write\n");
                }
                Some(s)
            }
            _ => None,
        }
    }

    /// The action that undoes this one, when there is one (for `dux undo`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn undo_of(&self) -> Option<LogOp> {
        match self {
            LogOp::WriteRule { path, .. } => Some(LogOp::RemoveRule { path: path.clone() }),
            _ => None,
        }
    }
}

/// The full text to show before applying `action`, if it needs one.
pub fn preview(action: &crate::cleanup::Action) -> Option<String> {
    match action {
        crate::cleanup::Action::Log(op) => op.preview(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_written_rule_is_undone_by_removing_it_and_shown_in_full() {
        let w = LogOp::WriteRule {
            path: "/etc/logrotate.d/dux-app".into(),
            content: "# written by dux\n/var/log/app.log {\n    copytruncate\n}\n".into(),
        };
        assert_eq!(
            w.undo_of(),
            Some(LogOp::RemoveRule {
                path: "/etc/logrotate.d/dux-app".into()
            })
        );
        assert!(w.label().contains("undo: dux logs --remove-rule dux-app"));
        let p = w.preview().unwrap();
        assert!(p.starts_with("# written by dux\n/var/log/app.log {"));
        assert!(p.contains("# copytruncate: the writer keeps the log open"));
        assert_eq!(w.rating().0, Safety::Caution);
        assert_eq!(w.targets(), [PathBuf::from("/etc/logrotate.d/dux-app")]);
        let c = LogOp::Compress {
            file: PlannedFile {
                path: "/var/log/a.log.1".into(),
                dev: 1,
                ino: 2,
                mtime: 3,
                size: 4,
                single_link: true,
            },
        };
        assert_eq!(c.undo_of(), None);
        assert!(c.preview().is_none());
        assert_eq!(c.rating().0, Safety::Safe);
        assert_eq!(
            c.targets(),
            [
                PathBuf::from("/var/log/a.log.1"),
                PathBuf::from("/var/log/a.log.1.gz")
            ]
        );
        assert_eq!(
            crate::fix::group(&crate::fix::assess(crate::cleanup::Item {
                level: 2,
                what: "x".into(),
                action: crate::cleanup::Action::Log(c),
                frees: 1,
                provenance: crate::cleanup::Provenance::CompressRotated,
            })),
            "Logs"
        );
    }
}
