//! The sentinel runs sandboxed (`ProtectSystem=strict`): this drop-in lets
//! it write the quarantine folder of each local disk, and nothing else, so
//! expired entries go on time (spec CLN-6). The installer runs
//! `dux undo --prepare-service`, which creates the folders (empty, mode 700)
//! and writes the drop-in.

use crate::util::CommandExt;
use anyhow::{Context, Result};
use std::path::Path;

pub const DROPIN: &str = "/etc/systemd/system/dux-sentinel.service.d/dux-quarantine.conf";

/// Local disk filesystems that can hold a quarantine, one per device.
pub fn local_disks(mountinfo: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    crate::sentinel::parse_mountinfo(mountinfo)
        .into_iter()
        .filter(|m| {
            matches!(
                m.fstype.as_str(),
                "ext2"
                    | "ext3"
                    | "ext4"
                    | "xfs"
                    | "btrfs"
                    | "f2fs"
                    | "zfs"
                    | "jfs"
                    | "reiserfs"
                    | "bcachefs"
            )
        })
        // Temporary and loop mounts (test images, other tools' scratch
        // space) get no quarantine folder from the installer.
        .filter(|m| {
            !["/tmp", "/var/tmp", "/run", "/dev"]
                .iter()
                .any(|t| m.path == *t || m.path.starts_with(&format!("{t}/")))
                && !m.device.starts_with("/dev/loop")
        })
        .filter(|m| seen.insert(m.dev_id.clone()))
        .map(|m| m.path)
        .collect()
}

/// The drop-in for these quarantine folders.
pub fn dropin_text(bases: &[String]) -> String {
    let mut t = String::from(
        "# Written by dux (dux undo --prepare-service, run by the installer): the\n\
         # sentinel may write each disk's quarantine folder so expired entries go\n\
         # on time. Nothing else becomes writable.\n[Service]\n",
    );
    for b in bases {
        // "-": a folder that is gone never stops the service.
        t.push_str(&format!("ReadWritePaths=-{b}\n"));
    }
    t
}

/// Create the folders, write the drop-in (when it changes) and reload
/// systemd. Disks where the folder cannot be made (read-only, someone
/// else's folder) are skipped and named.
pub fn prepare() -> Result<String> {
    let text =
        std::fs::read_to_string("/proc/self/mountinfo").context("reading /proc/self/mountinfo")?;
    let mut bases = Vec::new();
    let mut skipped = Vec::new();
    for m in local_disks(&text) {
        match crate::quarantine::ensure_base(Path::new(&m)) {
            Ok(b) => bases.push(b.to_string_lossy().into_owned()),
            Err(e) => skipped.push(format!("{m}: {e:#}")),
        }
    }
    let want = dropin_text(&bases);
    let path = Path::new(DROPIN);
    if std::fs::read_to_string(path).ok().as_deref() != Some(want.as_str()) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
        let tmp = path.with_extension("conf.dux-new");
        std::fs::write(&tmp, &want).with_context(|| format!("writing {DROPIN} (run as root)"))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
        std::fs::rename(&tmp, path)?;
        if Path::new("/run/systemd/system").exists() {
            let _ = crate::util::command("systemctl")
                .arg("daemon-reload")
                .capped_output(std::time::Duration::from_secs(30), 1 << 16);
        }
    }
    let mut out = format!("quarantine folders the sentinel may write: {}", bases.len());
    for s in &skipped {
        out.push_str(&format!("\nskipped {s}"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_quarantine_per_local_disk_and_nothing_else() {
        let mi = "\
22 1 252:0 / / rw,relatime - ext4 /dev/mapper/vg-root rw
23 22 252:0 /srv /srv-bind rw - ext4 /dev/mapper/vg-root rw
24 22 8:1 / /boot rw - ext4 /dev/sda1 rw
25 24 8:2 / /boot/efi rw - vfat /dev/sda2 rw
26 22 0:30 / /tmp rw - tmpfs tmpfs rw
27 22 0:40 / /mnt/nfs rw - nfs4 srv:/x rw
28 22 0:41 / /data rw - xfs /dev/sdb1 rw
29 22 0:42 / /var/lib/docker/overlay2/x/merged rw - overlay overlay rw
30 22 7:3 / /tmp/xtop-quota/mnt rw - ext4 /dev/loop3 rw
31 22 7:4 / /srv/image rw - ext4 /dev/loop4 rw
32 22 0:43 / /run/media/x rw - ext4 /dev/sdc1 rw
";
        assert_eq!(local_disks(mi), ["/", "/boot", "/data"]);
    }

    #[test]
    fn the_drop_in_allows_exactly_the_quarantine_folders() {
        let t = dropin_text(&["/.dux-quarantine".into(), "/data/.dux-quarantine".into()]);
        assert!(t.starts_with("# Written by dux"));
        assert!(t.contains("[Service]\n"));
        assert!(t.contains("ReadWritePaths=-/.dux-quarantine\n"));
        assert!(t.contains("ReadWritePaths=-/data/.dux-quarantine\n"));
        assert_eq!(t.matches("ReadWritePaths").count(), 2);
        assert!(!t.contains("ProtectHome"));
    }

    #[test]
    fn ensure_base_makes_a_private_folder_once() {
        let d = std::env::temp_dir().join(format!("dux-qsvc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let b = crate::quarantine::ensure_base(&d).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&b).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            crate::quarantine::ensure_base(&d).unwrap(),
            b,
            "again: the same folder"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
