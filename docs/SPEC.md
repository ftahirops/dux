# dux — Product Specification

Version: 1.0 · 2026-11-28 · Status: for owner approval

dux tells you, on a Linux server, when a disk is filling, where the space went,
who is writing it, and how to free it safely. It answers those questions in
seconds and never damages the system it protects.

Requirement levels: **MUST** blocks a release; **SHOULD** does not.
Items marked **[decided]** come from the owner. Items marked **[proposed]** are
my defaults and need confirmation (all are listed again in section 11).

---

## 1. Users and goals

dux is a **public, source-available tool** [decided]: anyone may install it on
any supported Linux server for non-commercial use. Defaults must be safe for a
stranger who has read nothing.

**License** [decided]: from the next release, PolyForm Noncommercial 1.0.0. Free
for personal and non-commercial use; any commercial use needs the owner's
written permission. Releases up to v0.8.4 remain under MIT (cannot be
withdrawn). The project keeps the name **dux** [decided].

| User | Primary need |
| --- | --- |
| Server owner / SRE on call | An alert before a disk is full, naming the folder and the process |
| Developer on a shared server | Which projects, caches, containers and logs are big, and a safe way to clean them |
| Automation (scripts, Prometheus) | The same data as JSON and metrics, through a stable API |
| Security / audit | What dux deleted, when, why; space held by deleted-but-open files |

Problems dux must solve:

1. A disk fills and nobody notices until a service fails.
2. Space disappears and nobody can say which folder, container or log took it.
3. Something writes fast and nobody can say which process or file.
4. Cleanup is risky: people delete a live log, a database or Docker's data.

## 2. Scope

| In scope | Out of scope |
| --- | --- |
| Free space and inode monitoring of every mount, alerts | A metrics database or long-term history UI |
| Folder sizes, biggest files, logs, Docker/Podman, projects, live I/O | A per-file index of the whole disk (the 0.6 design) [decided: code deleted] |
| Rated, previewed, confirmed cleanup; never-touch list; audit log | Reverse-SSH tunnel [decided: code deleted] |
| Optional automatic cleanup, off by default, limited to user-approved folders | Any deletion the user did not approve, ever |
| CLI reports, terminal UI, read-only web dashboard, read-only API | Changes through the web dashboard or the API [decided: read-only] |
| Central fleet dashboard | — (not now; possible later) |

## 3. Platforms and packaging [decided]

| Item | Requirement |
| --- | --- |
| PKG-1 MUST | `.deb` for Ubuntu 24.04 and Debian 12 and newer [decided]; older releases use the static binary |
| PKG-2 MUST | `.rpm` for RHEL/Rocky/Alma 9 and newer, Fedora (current) [decided]; older releases use the static binary |
| PKG-3 MUST | One static Linux binary per architecture: runs on any Linux, any libc, any age (the support floor) [decided] |
| PKG-4 MUST | x86_64 and arm64 for every package and binary |
| PKG-5 MUST | One-line install script that detects distro and architecture and installs the right package, with checksum verification |
| PKG-6 MUST | Install, upgrade (from every earlier public release), downgrade, remove and purge work; purge leaves nothing in /etc/dux or /var/lib/dux | (owner 2026-11-28: `rpm -e` removes everything like `apt purge`; both print, before removing, exactly what is deleted and how to back it up)
| PKG-7 MUST | Packages have no hard dependency beyond the base system; curl is recommended (for network alerts) |
| PKG-8 SHOULD | Signed checksums for every release asset |

## 4. Functional requirements

### 4.1 Monitoring and alerts (service: `dux-sentinel`)

| ID | Requirement |
| --- | --- |
| MON-1 MUST | Check free space and inodes on every real mount every 60 s, and every 5 s on a disk past its warning level (adaptive) [decided] |
| MON-2 MUST | Warning at 85 % and critical at 95 % used (space or inodes), configurable; recovery after 3 points of hysteresis [decided: keep defaults] |
| MON-3 MUST | A mount that does not answer (dead NFS/CIFS) is reported "not responding" within 3 s and never delays checks of other mounts |
| MON-4 MUST | Each alert names, when known, the folder that grew and the process writing |
| MON-5 MUST | Channels: system log, ntfy, Slack, generic webhook, email (TLS only), terminal broadcast |
| MON-6 MUST | Terminal broadcast only when a disk is critically full right now (97 %), at most 4 per hour, never for a projection |
| MON-7 SHOULD | Fill-time projection and burst alerts, off by default |
| MON-8 SHOULD | Health probes: filesystem errors, RAID degraded, disk latency, I/O and memory pressure, SMART |
| MON-9 MUST | A failing or hanging channel never delays other channels; every failure is logged |
| MON-10 MUST | No repeats: alert once on crossing a level, again only after +5 points (at most hourly), once on recovery (3 points below, held 2 min); at most 30 alerts per hour in total, critical alerts at most 100 per hour on their own cap; journal-derived alerts at most 12 per hour, limited per uid or unit (never per spoofable identifier); alert state survives a restart, so a restart re-sends nothing; a disk that is unmounted takes its alerts with it, silently [decided] |
| MON-11 MUST | Every writable tmpfs of the host is watched (read-only ones, container runtime mounts and mounts inside `/run/user/<uid>` are not; 1.4.0) and is named as memory in alerts, e.g. "/dev/shm (shared memory, tmpfs in RAM)"; its space alerts list its 5 biggest entries and, when deleted-but-open or mapped files hold 10 % or more of it, the processes holding them [decided 2026-12-16] |
| MON-12 MUST | Schedules use a monotonic clock: a wall-clock step (NTP, VM restore) never stops or delays checks. Slow work (SMART, tmpfs contents, deleted-file and rescan scans, snapshot load/save) runs off the main loop; the watchdog is petted between steps; a panicking worker is logged and retried, five failures in a row restart the service. status.json is written atomically with `mono`, `boot_id`, `stale_after` [1.2.3] |
| MON-13 SHOULD | Storage health every 5 min (`[storage] every`), off the main loop, only with tools that are installed (15 s cap each, argument vectors): ZFS pool health and capacity (`zpool:`), btrfs device errors (`btrfs:`), storcli/perccli/ssacli volumes (`hwraid:`), LVM thin pool data and metadata at the disk levels (`thinpool:`), and user/group/project quotas where enabled (warning at 90 % of the hard limit, critical at 100 %; `quota:`). A held storage alert whose pool, volume or quota is missing from two reports in a row is cleared. `[storage]` turns each off. ramfs (no size limit) is shown in reports with the RAM it holds and is never alerted [owner 2026-12-27] [decided 2026-12-27, 1.4.0] |
| MON-14 SHOULD | A full network share's alert names its biggest top-level folders from a look of at most 10 s and 200k entries; a share is never walked in full [decided 2026-12-27, 1.4.0] |

### 4.2 CLI reports

General rules are in section 6. Every report supports `--json`.

| ID | Command | What it must do |
| --- | --- | --- |
| CLI-1 MUST | `dux` | Open the terminal UI on `/` (or the given path) |
| CLI-2 MUST | `dux biggest [PATH]` | Top 10 biggest files and top 10 folders; readable names for container logs, image layers, swap; `-n`, `--files`, `--folders`, `-l` |
| CLI-3 MUST | `dux where [PATH]` | Biggest sub-folders of **any** folder and what grew under it, instantly, from the last snapshot; when used space exceeds the files by 1 GiB and 5 %, it names the snapshots (btrfs, ZFS, LVM) and reserved blocks behind the gap (1.4.0) |
| CLI-4 MUST | `dux doctor [PATH]` | One health report: biggest folders, known culprits with their fix, deleted-but-open files, top writers; a STORAGE section (pools, RAID, quotas near a limit, snapshots, reserved blocks with `tune2fs -m` advice, checks that cannot run such as a missing smartctl) and the quarantine per disk (1.4.0) |
| CLI-5 MUST | `dux logs [PATH]` | Every log grouped by owner (OS, journal, web server, database, container, pm2, .NET, app), size, writer, growth |
| CLI-6 MUST | `dux docker` | Docker and Podman: stacks, images, containers, volumes, build cache, what is inside each container's writable layer |
| CLI-7 MUST | `dux projects [PATH]` (was `pp`) | Projects and apps: type, source, build output, caches (incl. Go and Rust caches tied to projects), git |
| CLI-8 MUST | `dux io` | Live I/O: per disk, per process, per file being written or read |
| CLI-9 MUST | `dux fix [--level 1-3]` | Every cleanup suggestion rated SAFE / CAUTION / RISKY, pick and apply; `--level` replaces the old `dux cleanup` |
| CLI-10 MUST | `dux actions off` / `dux actions on` | Emergency brake: refuse every change until turned back on |
| CLI-11 MUST | `dux never-touch add\|remove\|list` | Manage paths dux must never clean |
| CLI-12 SHOULD | `dux leaks` | Deleted files still held open by a process |
| CLI-13 MUST | `dux notify-test` | Send a test alert through every configured channel |
| CLI-14 MUST | `dux setup` | Guided setup (section 4.7) |
| CLI-15 MUST | `dux web` | Read-only dashboard and API (section 4.6) |
| CLI-16 MUST | Removed | scan, overview, top, find, growth, diff, du, metrics, containers, by-owner, by-ext, explain, status, daemon, tunnel, tui (code deleted), walk (merged into biggest), cleanup (merged into fix) [decided] |
| CLI-17 MUST | `dux undo [ID] [--purge ID\|--all\|--older-than N] [--json]` | List, restore or purge the quarantine (UNDO-*) [decided 2026-12-27, 1.4.0] |
| CLI-18 MUST | `dux dupes [PATH]` | Duplicate files (CLN-DUP) [decided 2026-12-27, 1.4.0] |
| CLI-19 SHOULD | `dux biggest --older-than/--newer-than AGE` (d/w/m/y) | Biggest files and folders filtered by last change; Disk usage `o` shows only what has not changed for 30, 90 or 365 days, biggest first still [decided 2026-12-27, 1.4.0] |

### 4.3 Terminal UI

| ID | Requirement |
| --- | --- |
| UI-1 MUST | Views: 1 Disk usage (folder browser on /, disk selector on top), 2 Disk map (block map of the same folder), 3 Activity, 4 Usage by group (Docker, Projects, Services, Logs, each in detail), 5 Cleanup (what can be cleaned, summed per group), 6 History [decided; renumbered 2026-12-27] |
| UI-2 MUST | Key bar with names, letters and numbers only, never F-keys (terminals and multiplexers take them) [decided 2026-12-16]: 1-6 views (Tab/Shift-Tab), ? help, R rescan (the only rescan key; lowercase letters are per-screen actions), q quit, n never-touch, A apply in Cleanup, F Free space now, Esc back on every sub-page; project page: j/k move, u keep, x remove, Space toggle, A apply; Logs: x removes rotated logs; mouse support, lists biggest first, each list fits one screen with pages; never-touch can be added and removed everywhere [decided] |
| UI-3 MUST | Every action shows exactly what it will do, asks to confirm (RISKY: typed confirmation), runs with live progress, reports space measured as freed |
| UI-4 MUST | Responsive with 1,000,000 entries in one folder and 1,000 containers |
| UI-5 MUST | Renders without crashing at any terminal size |
| UI-6 MUST | A confirmation is bound to the exact item shown; a rescan can never change its target |
| UI-7 MUST | Usage by group opens on an Overview: every group's size, share of the disk used and what is biggest in it, with a note that groups overlap (Docker data counted under Services is named). One letter opens a group (o d p s l). Folders of projects, projects and log groups start folded with totals; items under 1 MiB sit behind one "+N small" row; columns are as wide as their content [decided 2026-12-16] |
| UI-8 MUST | Dark theme on any terminal (explicit dark background; green-teal accent, green/amber/red severity, never blue or cyan; 256-colour fallback without truecolor; monochrome under NO_COLOR). Every section sits in its own rounded, titled box with its size or count on the right; tables have aligned columns and right-aligned sizes. Header (version, host, scan age, disk gauges) on every screen. Layout adapts: wide >= 140 columns list + detail side by side, medium 100-139 detail below, narrow < 100 fewer columns; below 60x15 a boxed "terminal too small". Usage by group is a grid of cards (2-3 per row, 1 when narrow) [decided 2026-12-27] |
| UI-10 MUST | Disk map (view 2), WinDirStat-style: each item of the current folder is a block whose area is its share (squarified); big blocks show name, size and %; colours by kind with a legend; the tail is one "+N smaller" block. Arrows/hjkl move between blocks, Enter or a click opens a folder, Esc/Backspace, a breadcrumb click or a click on the frame goes up. A box under the map lists what the selected block holds. Views 1 and 2 share folder, cursor and picks [decided 2026-12-27] |
| UI-11 MUST | Multi-select on Disk usage, Disk map, Logs, Docker and Projects: Space picks, `a` picks all, `c` clears, one key acts on all picked (Disk: `x` delete; Logs: `A` clean picked, `r` picks all rotated logs; Docker: `A` remove picked; Projects: `A` cleans build output of picked). Every bulk action confirms with the full list and total. Deleting picked files or folders in Disk usage or Disk map is RISKY: red box, typed `delete` (or the count); refused for the scanned folder itself or outside it, system and top-level folders, never-listed and never-touch paths, symlinks, other filesystems and mount points, and folders holding a file open; every check repeated at deletion; audited; never automatic [decided 2026-12-27] |
| UI-12 MUST | No blocking rescans: after an action the numbers update at once (bytes subtracted up the tree, removed entries dropped), only the affected folders are walked again in the background, Docker is collected again in the background; no action is ever blocked by a scan; the header shows "updating…". `R` forces a full rescan, also in the background [decided 2026-12-27] |
| UI-9 MUST | Free space now: when a disk is 90 % full or more, a banner names it and the SAFE space Cleanup can free; F (or a click) opens Cleanup with every SAFE item picked; applying still asks [decided 2026-12-27] |

### 4.4 Cleanup (manual)

| ID | Requirement |
| --- | --- |
| CLN-1 MUST | Suggestions are rated SAFE (nothing of value lost), CAUTION (recoverable), RISKY (can lose data) |
| CLN-2 MUST | Log sources analysed everywhere: system, journal, Docker container logs, pm2, .NET, web servers, databases, app logs; offer "truncate all possible" with the list shown and the user asked [decided] |
| CLN-3 MUST | Build and tool caches: node_modules, target/, Go build and module cache, Rust/cargo caches, pip, npm, .cache, tied to the projects that use them [decided] |
| CLN-4 MUST | Docker: unused volumes and images not related to any container, offered for cleanup; volumes are RISKY |
| CLN-5 MUST | Truncating a log keeps its last part aside (owner and mode preserved) and empties it in place, never deletes it |
| CLN-6 MUST | Undo (UNDO-1..6): CAUTION and RISKY file and folder deletes, duplicates and anything picked by hand are moved (same filesystem, rename) to `<mount>/.dux-quarantine/<id>/` with a manifest and kept `[quarantine] days` (7); SAFE items, commands, truncation and log maintenance are not. `dux undo ID` and History `u` restore, never over an existing path, after the same safety checks; restore and purge are audited and purge obeys the kill switch. On a disk at or above the critical level confirmations warn that quarantine frees nothing until purged and offer delete-now (TUI `p`/`P` or typing `purge`, CLI `--no-quarantine`). A move that is impossible: the TUI refuses with the reason, the CLI warns then deletes, automatic cleanup deletes and logs. The installer creates each local disk's quarantine folder (empty, mode 700) and a service drop-in that lets the sandboxed sentinel write those folders and nothing else (`dux undo --prepare-service`); the sentinel expires entries hourly; automatic cleanup purges the oldest quarantine first on a disk past its start level. Quarantine folders are never suggested or cleanup targets [decided 2026-12-27, 1.4.0] |
| CLN-7 MUST | Rotation check: every active text log of 100 MiB or more, or growing, is checked against `/etc/logrotate.conf` and its includes: "no rule", "rule broken" (`logrotate -d`, never `-f`, with the error line), "no compress", "no size limit". For a log with no rule dux offers (CAUTION) `/etc/logrotate.d/dux-<name>` (daily, rotate 7, compress, delaycompress, missingok, notifempty, maxsize 100M; copytruncate only when the writer keeps it open; `su` when the folder is not root's alone; dated "written by dux" header), shown in full first, never over an existing file, never with a script, checked with `logrotate -d` and removed again if that fails. `dux logs --remove-rule NAME` removes only rules dux wrote [decided 2026-12-27, 1.4.0] |
| CLN-8 MUST | Compress rotated logs: rotated, uncompressed text logs older than a day, 64 KiB or more, open in no process, with one link, are offered as SAFE gzip ("frees about"), keeping owner, mode and times; the original is removed only while unchanged and after `gzip -t`. Copies offered for removal are not also offered for compressing. Logs view `z` [decided 2026-12-27, 1.4.0] |
| CLN-DUP MUST | `dux dupes [PATH]` and Usage by group `f` Duplicates: same-content files of 1 MiB+ (size, then first and last 64 KiB, then SHA-256), hard links once, one filesystem, biggest waste first. For /, Docker volumes and container layers are searched by name and always kept; images under several tags are listed (untag = `docker image rm <repo:tag>`, never forced). Package, system, never-touch, database, open and hard-linked files are shown as kept. Removal is RISKY, picked by hand, never automatic, quarantined; at the moment of removal the copy must be unchanged and the copy that stays must still hash the same, so the last copy is never removed [decided 2026-12-27, 1.4.0] |
| CLN-9 MUST | More cleaners (CLEANER_SPEC C08/C09): containerd `crictl rmi --prune`, logs of dead Kubernetes pods (SAFE) and orphaned emptyDir volumes (CAUTION, `crictl pods` is the only authority); APT autoremove, paccache, zypper clean, DNF obsolete, yum clean, unused Flatpak runtimes, old RPM kernels (running kernel always kept, installonly_limit honoured); browser disk caches under `~/.cache` and old VS Code/Cursor server versions; `git gc` for bloated repos as the repo owner; database logs: MySQL binlog purge older than 7 days (never the current log, refused with lagging replicas) and dropping an inactive PostgreSQL replication slot by typed name, both RISKY and never automatic; WAL files are never deleted directly. RISKY cleaner rules refuse `--yes` [decided 2026-12-27, 1.4.0] |

### 4.5 Automatic cleanup [decided]

| ID | Requirement |
| --- | --- |
| AUTO-1 MUST | Off by default. Never enabled by an install, upgrade or any default |
| AUTO-2 MUST | Enabled only by the user, through `dux setup` or the config file |
| AUTO-3 MUST | When enabling, the user approves the folders it may touch: dux offers suggestions (found logs, caches, projects) and the user adds custom folders |
| AUTO-4 MUST | Allowed actions, each approved separately: remove rotated logs, shrink the journal, truncate big active logs, remove build caches; compress rotated logs (`compress_logs`, done before any are removed; 1.4.0). Automatic deletes follow CLN-6 (quarantine) and the oldest quarantine is purged first |
| AUTO-5 MUST | Docker unused images and unused volumes: suggested only, unless the user explicitly approved automatic removal of each kind in setup |
| AUTO-6 MUST | Trigger level set by the user, default start at 90 % used. No stop level by default: once triggered it frees as much as the approved safe actions allow; the user may set a stop level [decided] |
| AUTO-7 MUST | Every automatic action is logged and alerted (what, where, how much freed) |
| AUTO-8 MUST | Never runs in `--dry-run`; never touches never-touch paths or anything outside approved folders |
| AUTO-10 MUST | Project build caches: an alert lists what will be deleted 24 h before; the user can keep or never-touch them [decided] |
| AUTO-9 MUST | Logs it truncated or whose copies it removed stay watched: if one grows back fast, dux alerts and names the writer [decided] |

### 4.6 Web dashboard and API [decided]

| ID | Requirement |
| --- | --- |
| API-1 MUST | Read-only: no endpoint changes anything on the server |
| API-2 MUST | Listens on 127.0.0.1 by default; another address only by config; every request needs a token |
| API-3 MUST | Versioned JSON endpoints `/api/v1/...`: disks, folders, biggest, logs, docker, projects, fixes (as data), history, health |
| API-4 MUST | The JSON of each endpoint equals the matching CLI `--json` output |
| API-5 MUST | `/metrics` in Prometheus text format: per-mount used/free/inodes, growth rate, active alerts, sentinel health |
| API-6 MUST | The dashboard shows the same views as the terminal UI, read-only |
| API-7 SHOULD | Documented in an OpenAPI file shipped with the package |
| API-8 MUST | Folder history over time from the snapshots: `/api/v1/history/folders` (sizes per top folder per snapshot) and per-folder growth gauges in `/metrics` [decided] |

### 4.7 Setup and configuration [decided: both]

| ID | Requirement |
| --- | --- |
| CFG-1 MUST | `dux setup` asks for: alert channels (with a test), thresholds, never-touch folders, automatic cleanup (section 4.5); writes the config; can be re-run |
| CFG-2 MUST | One TOML file `/etc/dux/dux.toml`, every setting documented; works without the wizard (Ansible etc.); old `notify.conf` still read; changes apply without restart [decided] |
| CFG-3 MUST | Invalid config is reported with the line and the reason; the service keeps running with the last good config |

### 4.8 Faster detection and the snapshot as cache (1.1) [decided: owner 2026-11-29]

Why: in 1.0 a disk can fill, or spike and recover, between two 60 s checks; a
writer that exits is never named; and every report walks the disk again.

| ID | Requirement |
| --- | --- |
| RT-1 MUST | Free space and inodes are sampled every 2 s internally (statvfs, about 1 µs per mount). Alerting rules (MON-1, MON-2, MON-10) are unchanged; the 60 s / 5 s cadence now only sets when a level is judged. Replaces A1.1 for sampling |
| RT-2 MUST | Fast-growth check: when a disk would be full within 10 minutes at its current rate, it is judged every sample (2 s) until it is not |
| RT-3 MUST | The peak used % (space and inodes) of each mount between two judgements is kept; a level crossed by a spike that already went back is alerted once as a spike ("reached 98 % for 6 s"), with the writer if known |
| RT-4 MUST | The system journal is followed for "No space left on device" (ENOSPC), "Disk quota exceeded" (EDQUOT) and filesystem errors; each is alerted with the process and unit that logged it, at most once per unit per 10 minutes. Without journald, kernel messages only |
| RT-5 MUST | Writes per systemd unit are read from cgroup v2 `io.stat`: every 60 s, and every 2 s while a disk is past its warning level or filling fast. What each unit wrote is kept for 10 minutes, so a cron job or script that already exited is still named ("(exited or idle)") if it ran during a sample |
| RT-6 MUST | When a disk alert names no folder or the walk total is well below used space, deleted-but-open files (as `dux leaks`) are included in the alert |
| RT-7 MUST | Rescan where it grows: while a disk grows fast, the folders holding the files being written are re-walked alone (seconds) and patched into the snapshot, at most once per minute per folder |
| CACHE-1 MUST | Snapshot format v2 adds bytes and files per owner (uid), project markers per folder, and the log files found; v1 snapshots are still read |
| CACHE-2 MUST | `dux analyze [PATH] --json` returns one versioned document (`"schema": "dux.analyze/1"`, see docs/INTEGRATION.md) from the snapshot without walking: disks, the N biggest folders at any depth, the N folders with most files, biggest files, owners, deleted-open files, known space users, the Cleanup list. Fields are only added under that schema, never renamed or removed |
| CACHE-3 MUST | Reports and the web dashboard read the snapshot when it is younger than a max age (75 min: the 1 h walk interval plus the walk) and say its age; `--fresh` walks now. Items a report offers for cleanup are re-checked at their real paths before being listed or applied (SAFE-5) |
| CACHE-4 MUST | `--json` works on every read command, including `where`, `doctor` (the analyze document), `actions`, `auto` and `never-touch list` (OUT-5) |
| CACHE-5 SHOULD | `dux web` no longer walks on its own timer when the sentinel's snapshot is fresh |

Integration requirements from xgenstack (owner approved 2026-11-29, in the xgenstack session):

| ID | Requirement |
| --- | --- |
| INT-1 MUST | Memory: `dux analyze` and the sentinel each stay under 96 MB peak on 3.7 M files, or the measured figure is published in docs/INTEGRATION.md |
| INT-2 MUST | `dux analyze --json` carries `"schema": "dux.analyze/1"`; fields are only added, never renamed or removed; every answer carries `snapshot_age_seconds` |
| INT-3 MUST | Per-owner totals carry the numeric uid as well as the name |
| INT-4 MUST | When the rescan where it grows (RT-7) finds a fast-growing folder, the webhook alert names that folder and its writer, with a stable key `growing:<folder>` |
| INT-5 MUST | `attribution.every` (the walk interval) is settable in dux.toml (it is: section 8) |
| INT-6 MUST | `[auto]` stays off by default; a platform may write dux.toml with auto off and only a webhook channel. Nothing in dux assumes it performs cleanup on such a server |

Option B (continuous fanotify tracking) is **not approved** [decided: owner 2026-11-29].

Proposed, not decided (owner to choose later): naming the walk-to-df gap (hidden under a
mount, filesystem snapshots, reserved blocks, btrfs metadata); quota alerts;
log content analysis (DEBUG share, repeated errors, config evidence).

## 5. Safety requirements (never broken)

| ID | Requirement |
| --- | --- |
| SAFE-1 | Never-touch list: nothing listed, nothing inside it, nothing containing it is changed |
| SAFE-2 | Fail closed: an unreadable never-touch list blocks every change |
| SAFE-3 | Paths are judged at their real location; a symlinked parent or `..` cannot route around a check |
| SAFE-4 | Never deleted: `/`, top-level folders, system folders, container runtime and database data folders, security logs |
| SAFE-5 | Every check is repeated at the moment of the action, not only when it was planned |
| SAFE-6 | A tree delete never crosses into another filesystem or follows a symlink |
| SAFE-7 | A file held open by a process is not removed |
| SAFE-8 | Every change is written to the audit log (time, action, target, result, space); an intent record is written first and the change is refused (exit 3) if it cannot be; a result record with completed/failed/skipped counts follows every attempt, also a batch stopped part way; kept 90 days by default, configurable; shown in the History view |
| SAFE-11 | A confirmed cleaner run executes only what was previewed: the fresh plan may be a subset of the previewed files (path, device, inode, mtime, size) or packages (name, version); anything new, replaced or a changed policy is refused as `scope_changed`. Cleaner scans never cross into another filesystem. A process scan that cannot read `/proc/<pid>/fd` refuses the change. Migrated cleaner batches are never SAFE and are picked by number only [1.2.3] |
| SAFE-9 | Kill switch (`dux actions off`, or the file /etc/dux/disable-actions) disables all changes immediately |
| SAFE-10 | Non-root users can read reports; every change says it needs root |

## 6. CLI and output rules

| ID | Rule |
| --- | --- |
| OUT-1 MUST | Short by default: one screen; more only by switch (`-n`, `--all`, `-l`) [decided] |
| OUT-2 MUST | No fix list or prompt unless asked (`--fix`, `--select`, `--apply-*`); one hint line otherwise [decided] |
| OUT-3 MUST | Long paths shortened to the terminal width; readable names for known files |
| OUT-4 MUST | `dux help` lists only working commands, one line each |
| OUT-5 MUST | Every report has `--json`, stable and documented |
| OUT-6 SHOULD | Colour only on a terminal; `NO_COLOR` respected |
| OUT-7 MUST | Exit codes: 0 ok, 1 error (also when the walk of a report failed, even though `--json` still prints the document; Docker errors are advisory and listed in `errors`/`warnings`), 2 usage error, 3 refused for safety. Report paths are resolved to their real folder first (`/var/`, `.`, symlinked roots) |

## 7. Non-functional requirements

| ID | Requirement |
| --- | --- |
| NFR-1 MUST | Walk 20 million files in under 90 s using under 128 MB memory |
| NFR-2 MUST | Sentinel idle CPU under 0.2 % of one core; memory under 200 MB | (owner 2026-11-28: on filesystems with tens of millions of files the walk may use more; accepted)
| NFR-3 MUST | Filesystems: ext4, xfs, btrfs (incl. subvolumes), vfat, tmpfs, overlayfs, NFS, bind mounts; sizes equal `du` |
| NFR-4 MUST | No hang on a dead network mount (any command) |
| NFR-5 MUST | Background work at lowest CPU and I/O priority |
| NFR-6 MUST | No crash on malformed input (mountinfo, Docker/Podman JSON, configs, manifests); fuzzed |

## 8. Quality gate for 1.0 [decided]

1. Every MUST requirement has a passing automated or scripted test.
2. 72-hour soak: no memory growth, no restarts, no alert storms.
3. Distro and architecture matrix: install, upgrade, downgrade, remove, purge pass on every supported target.
4. Independent code review (OpenCodeReview or CodeRabbit) with no open critical or high findings.

## 9. Test plan (maps to the gate)

| Area | Covers |
| --- | --- |
| Unit and property tests | Parsers, safety rules, ratings, rendering |
| Destructive-path audit | SAFE-1 to SAFE-10 |
| Failure injection | Full disk, read-only fs, dead NFS, Docker down, unreadable folders |
| Filesystem matrix | NFR-3, NFR-4 |
| Scale | NFR-1, UI-4 |
| Distro matrix | PKG-1 to PKG-7 |
| Alert delivery | MON-5, MON-9 |
| Soak | Gate 2 |
| Coverage report | Safety and cleanup code fully exercised |

## 10. Current state against this spec

Dead code from the 0.6 design is removed (staged, not committed): 10 modules,
16 commands, old packaging, 58 scripts, 0.6 docs. Everything else in this spec
is to be built or checked against its ID; Appendix A records every decision.

## 11. Open questions for the owner

None. Every item in this spec and in Appendix A has an owner decision.

---

## Appendix A — Feature inventory with decisions (2026-11-28)

Every feature, setting and default dux had on 2026-11-27, with the owner's
decision. The old 0.6 index code (watch, scan, query, store, guard, tunnel,
containers, emit, classify, fault) is **deleted** [decided, done].

### A1. Disk monitoring (sentinel)
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A1.1 | Check interval | 2 s | adaptive: every 60 s while healthy, every 5 s on a disk past its warning level |
| A1.2 | Space warning / critical | 85 % / 95 % | keep |
| A1.3 | Inode warning / critical | 85 % / 95 % | keep |
| A1.4 | Recovery hysteresis | 3 points | keep |
| A1.5 | Repeat while above a level | warn 60 min, crit 15 min | never repeat: alert on crossing, on getting worse, on recovery |
| A1.6 | "Got worse" re-alert | +2 points, ≤ every 5 min | +5 points, at most once an hour |
| A1.7 | Hold before recovery | 120 s | keep |
| A1.8 | Ignore filesystems smaller than | 1 GiB | keep |
| A1.9 | Which mounts | all real ones | all real ones by default; user may list exact mounts |
| A1.10 | Fill-time projection alert | off | off by default |
| A1.11 | Burst alert (5 GiB in 10 min) | off | off by default |
| A1.12 | Read-only remount alert | on | keep |
| A1.13 | Mount not responding alert (3 s) | on | keep |
| A1.14 | Max alerts per hour | 30 | keep |
| A1.15 | Same remote share reported once | on | keep |

### A2. Folder attribution and snapshots
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A2.1 | Background walk | hourly, min gap 10 min, 2 threads, lowest priority | keep |
| A2.2 | Extra walk after growth | 1 GiB | keep |
| A2.3 | Snapshots | latest + previous | keep |
| A2.4 | Top-folder history | no limit | 30 days, older lines removed |
| A2.5 | "Who is writing" per service | every 10 s | keep, every 60 s |
| A2.6 | Culprit catalog | 16 entries + per-user caches | keep all; add language caches (Go, cargo, npm/yarn/pnpm, pip, Maven/Gradle), pm2/.NET/app logs, Kubernetes/k3s, database logs (MySQL binlogs, PostgreSQL WAL/pg_log, MongoDB; named, never auto-cleaned) |

### A3. Health probes
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A3.1 | ext4 error counters | 60 s | keep |
| A3.2 | RAID degraded / rebuilding | 60 s | keep |
| A3.3 | Disk latency | 50 / 250 ms | keep |
| A3.4 | I/O pressure | 30 % / 60 % | keep |
| A3.5 | Memory pressure | 20 % / 50 % | keep |
| A3.6 | SMART | hourly | keep |

### A4. Alert channels and routing
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A4.1–A4.5 | System log, ntfy, Slack, webhook, email (TLS) | yes | keep |
| A4.6 | Terminal broadcast | ≥ 97 %, min gap 30 min, max 4/hour | keep |
| A4.7 | Severity to push / email | warning+ / warning+ | keep |
| A4.8 | Recovery messages | everywhere | keep: everywhere the alert went |
| A4.9 | Delivery timeout | 10 s | keep |
| A4.10 | More channels (Telegram, Discord, Teams, PagerDuty) | none | none for 1.0 |

### A5. Automatic cleanup
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A5.1 | Emergency cleanup | level setting, off | replaced by section 4.5 (AUTO-1..10) |

### A6. Cleanup catalog
| ID | Item | Was | Rating | Decision |
| --- | --- | --- | --- | --- |
| A6.1 | Shrink journal | 1 GiB / 30 days | SAFE | keep |
| A6.2 | Rotated logs | keep newest 3 | SAFE | keep |
| A6.3 | Truncate big active log | ≥ 50 MiB, disk ≥ 80 %, keep last 10 MiB | CAUTION | keep |
| A6.4 | Force logrotate | security-log configs excluded | CAUTION | keep |
| A6.5 | apt / dnf cache | ≥ 16 MiB | SAFE | keep |
| A6.6 | systemd-tmpfiles | | SAFE | keep |
| A6.7 | Crash / core dumps | keep 5, older than 14 days | SAFE | keep |
| A6.8 | Docker build cache | unused 7 days | SAFE | keep |
| A6.9 | Dangling images | | SAFE | keep |
| A6.10 | Unused images | older than 30 days | CAUTION | keep |
| A6.11 | Stopped containers | 7 days | RISKY | keep |
| A6.12 | Unused volumes | | RISKY | keep (typed confirmation) |
| A6.13 | Container log truncate | > 10 MiB | CAUTION | keep |
| A6.14 | Project build output | idle 30 days | CAUTION | idle 10 days; in automatic mode an alert 24 h before deletion |
| A6.15 | Delete a biggest file | | RISKY | keep (typed confirmation) |
| A6.16 | Deleted-but-open files | explained | RISKY | keep (explained only) |
| A6.17 | Go/cargo/npm/pip caches, pm2 and .NET logs | — | — | add |

**A6 revision (owner decisions, 2026-11-28, after testing on vps1).** Cleanup lists only data a rule identifies as deletable; size alone never qualifies:

| ID | Rule | Decision |
| --- | --- | --- |
| A6.15 | Delete a biggest file | **removed**: big files are information only (Disk usage, `dux biggest`) |
| A6.18 | Never listed | databases (*.sqlite*, *.db, *.mdb, database folders), program binaries, /usr /bin /lib /boot, Docker/containerd internals, swap, git object stores, app state (~/.local/share, ~/.claude, ~/.codex and similar) |
| A6.19 | Project leftovers | full research catalog per ecosystem, each folder only next to its marker file, as the exact folder with its kind; never source or .git; only when the project is not in use: no running process uses it (cwd, exe, open files), no systemd unit, pm2 app or Docker bind mount points into it, no web root points into it, and nothing changed in 10 days |
| A6.20 | Tool caches | pip, npm, yarn, go-build, cargo registry, Gradle, composer, Cypress, Puppeteer/Playwright old browser versions (newest kept), node-gyp, electron: SAFE, through each tool's own command where it has one; Hugging Face, Maven repo, Go modules: CAUTION; never under ~/.local/share |
| A6.21 | Leftovers | SAFE, older than 7 days: *~, *.orig, *.rej, core dumps, hs_err_pid*.log, .DS_Store, Thumbs.db. CAUTION, older than 30 days, never the newest of a series, never under /etc, never open: *.bak, *.old, *.tmp, *.swp |
| A6.22 | CMS and dumps | SAFE: WordPress cache and upgrade folders, Laravel/Symfony/Magento/Drupal caches (never sessions), Duplicator installer leftovers. CAUTION, older than 30 days, only when a newer one of the same site/database exists (the newest is never offered): .wpress, UpdraftPlus, BackWPup, Duplicator, Akeeba .jpa, *.sql(.gz), *.dump. Dumps inside a web root are flagged as a security risk |
| A6.23 | Server level | SAFE: apt/dnf cache, journal over 1 GiB, old snap revisions, crash/core dumps, Docker build cache, rotated logs. CAUTION: old kernels (running + one fallback kept), /tmp > 10 d and /var/tmp > 30 d (never sockets or open files), CI runner work dirs (GitLab, GitHub Actions, Jenkins) idle 7+ days; each through its own tool |
| A6.24 | Docker volumes | one group row; only anonymous volumes unused for 30+ days are offered (RISKY, typed); named volumes are information only |
| A6.25 | Layout | categories folded with totals; Enter opens a category; items under 10 MiB are counted but not listed one by one |
| A6.26 | `.pulumi` folders | offered only in idle Pulumi projects, RISKY with typed confirmation, showing the full warning that the folder may be the only copy of the stack state and how to check (`pulumi whoami -v`, never delete with a file:// backend) |
| A6.27 | RISKY confirmations | the confirmation shows each RISKY item's full warning and undo before the typed answer, in the UI and in `dux fix` |

### A7. Logs
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A7.1 | What counts as a log | name/folder rules, ≥ 1 MiB | keep rules; only logs ≥ 10 MiB |
| A7.2 | Groups | OS, journal, web, DB, container, app | add pm2, .NET; app logs grouped under the systemd service that writes them |
| A7.3 | Protected logs | auth, secure, wtmp, btmp, lastlog, faillog, audit | protect these plus database, mail and kernel logs. Only when a disk is ≥ 97 % does dux ASK (never automatic) to rotate/truncate protected logs over 250 MB, shown as a list with sizes |
| A7.4 | Binary logs | never by path | keep |
| A7.5 | Growth sampling | on request | keep |
| A7.6 | Writer of each log | yes | keep |

### A8. Projects
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A8.1 | Types | Node, Rust, Go, Python, PHP, Ruby, Java, .NET, C/C++, Compose, git | keep; add Flutter/Dart, Elixir, Swift, Terraform/Pulumi |
| A8.2 | Build/cache folders | 18 names | keep; add build/_build/.build, vendor (PHP always; Go only when not tracked by git), bin+obj (.NET), .terraform, .pulumi |
| A8.3 | Never a project | /, top-level, temp, system | keep; a folder with a real git repository (a `.git` folder with HEAD, or a `.git` file) is ONE project even when it is a home folder, its marker sub-folders are its components; without git, the top-most marker folder; never a project root: fixtures, testdata, test-data, examples, example, samples, `__fixtures__`, node_modules, vendor, third_party and anything inside them [decided 2026-12-27] |
| A8.4 | Idle threshold | 30 days | 10 days |
| A8.5 | Details | name, description, branch, remote | keep |
| A8.6 | Grouping | by place | by folder: the nearest folder holding two or more projects, else the parent, labelled "folder"; same-named projects show their folder [decided 2026-12-27] |

### A9. Docker and Podman
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A9.1–A9.5 | Views, stack source, links, inside a layer, Podman | built | keep all |
| A9.6 | Kubernetes / k3s | none | not for 1.0 |

### A10. Live I/O
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A10.1–A10.5 | Disk speed, per process, files written, writer details, recent growth | built | keep all |

### A11. Terminal UI
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A11.1 | Views | 8 views, Browse first | 1 Disk usage · 2 Disk map · 3 Activity · 4 Usage by group · 5 Cleanup · 6 History (UI-1) |
| A11.2 | Keys | single letters | key bar of letters with names, mouse-clickable; no F-keys (UI-2) |
| A11.3 | Confirmation | typed D for RISKY | keep for Cleanup actions |
| A11.4 | Sorting | s/n/C/M | biggest first only |
| A11.5 | Long lists | scroll | each list fits one screen, with pages |
| A11.6 | Mouse | no | add mouse support |
| A11.7 | Never-touch | add only (BUG: no undo) | add and remove everywhere |

### A12. Web dashboard and API
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A12.1 | Views | 8 views | same 5 views as the terminal UI, read-only |
| A12.2 | Actions | --allow-actions | removed |
| A12.3 | Refresh | 15 min | 5 min, or on Refresh |
| A12.4 | Listen / token | 127.0.0.1, token | keep |
| A12.5 | API | none | /api/v1, /metrics, folder history |

### A13. Safety
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A13.1 | Never-touch list | file + add | keep; add removal (undo) everywhere |
| A13.2 | Deleting from the folder browser | allowed with refuse list | no deleting in the browser; changes only in the Cleanup view; refuse list still guards every change |
| A13.3 | Kill switch | file | keep; add `dux actions off` / `dux actions on` |
| A13.4 | Audit log | no rotation | user-configurable; default keep 90 days |

### A14. Commands
| ID | Command | Decision |
| --- | --- | --- |
| A14.1 | walk | remove (merged into biggest) |
| A14.2 | doctor | keep |
| A14.3 | where | keep (any folder) |
| A14.4 | cleanup | remove (levels become `fix --level`) |
| A14.5 | docker | keep |
| A14.6 | biggest | keep (short by default, switches) |
| A14.7 | logs | keep |
| A14.8 | pp | rename to `projects` |
| A14.9 | fix | keep |
| A14.10 | io | keep |
| A14.11 | leaks, never-touch, notify-test, sentinel, ui, web | keep; add `setup`, `actions on/off` |

### A15. Configuration
| ID | Feature | Was | Decision |
| --- | --- | --- | --- |
| A15.1 | Config file | /etc/dux/notify.conf, KEY=VALUE | one TOML file /etc/dux/dux.toml; old file still read |
| A15.2 | Settings shown | 71 keys | all settings in the file, each documented |
| A15.3 | Applying changes | restart | applied on change, no restart |
