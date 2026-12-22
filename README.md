# dux: disk-full alerts that say where, who and what to do

dux watches every disk on a Linux server, alerts you when one is filling, and
tells you which folder grew, which process or service is writing it, and the
cleanup that frees the space, rated SAFE, CAUTION or RISKY.

```
dux                 terminal UI: Disk usage, Activity, Usage by group, Cleanup, History
dux setup           guided setup: alerts (with a test), thresholds, never-touch, automatic cleanup
dux doctor /        health report: usage, top folders, known space users, what dux fix frees
dux where /var      where the space is under any folder, and what grew
dux biggest         biggest files and folders (-n 30, --files, --folders, -l)
dux logs            every log by owner, size, growth and writer
dux docker          Docker and Podman: stacks, images, containers, volumes, inside a container
dux projects        projects and apps: source, build output, caches, git
dux fix             every cleanup suggestion, rated; pick and apply (--dry-run, --details)
dux leaks           deleted files still held open: space you cannot see
dux io              live disk I/O: who writes and reads which files
dux analyze --json  one versioned document (dux.analyze/1) for platforms and scripts
dux web             read-only web dashboard, JSON API and Prometheus metrics
dux sentinel        the watcher (installed as the dux-sentinel service)
dux auto            automatic cleanup: what is approved, announced and watched
dux actions off     emergency brake: dux refuses every change until `dux actions on`
dux never-touch     paths dux must never change: add, remove, list
```

Reports are short by default; switches show more. Every walk shows live
progress. Nothing changes on disk unless you ask (`--fix`, `dux fix`, the
Cleanup view) or approve automatic cleanup. Every read command takes `--json`.
Reports read the sentinel's last snapshot when it is under 75 minutes old;
`--fresh` walks the disk now.

> **Release 1.1.1**, built to the approved specification
> [docs/SPEC.md](docs/SPEC.md). This release ships for x86_64 (`.deb`, `.rpm`,
> static binary); arm64 packages follow in a later release. Platforms that
> embed dux: see [docs/INTEGRATION.md](docs/INTEGRATION.md).

## What is new in 1.1

- **Faster alerts:** free space is sampled every 2 seconds; a disk that would
  be full within 10 minutes is judged at once (a test fill alerted within 1
  second), and a level reached and left between checks is alerted as a spike.
- **The journal is watched** for "No space left on device", quota and
  filesystem errors, each named by its service.
- **Who wrote it, even after it exited:** writers per service are remembered
  for 10 minutes; deleted files still held open are named in alerts.
- **Rescan where it grows:** while a disk grows fast, the folder being written
  is walked on its own and patched into the snapshot; 1 GiB of growth since
  the last full walk alerts with the folder and the writer.
- **Reports in seconds:** `doctor`, `fix`, `biggest`, `logs`, `projects`,
  `analyze`, the UI and `dux web` read the sentinel's snapshot instead of
  walking (`dux fix` 58 s -> 7 s on 3.6 M files). Each says how old its data
  is; `--fresh` walks now; vanished targets are dropped before they are shown.
- **`dux analyze --json`:** one versioned document for platforms; `--json` now
  also works for `where`, `doctor`, `actions`, `auto` and `never-touch list`.
- **Lighter:** less memory for the folder tree; the sentinel no longer reads
  every process's open files while a disk grows.
- **Fixed:** the sentinel's sandbox hid `/tmp`, `/var/tmp` and
  `/usr/lib/modules` from its walks.
- **1.1.1:** `/dev/shm`, `/run` and other tmpfs are named as memory in
  alerts ("/dev/shm (shared memory, tmpfs in RAM) is 97% full"), with the 5
  biggest entries and the processes holding deleted files there.

## What is new in 1.0

- **Instant start:** `dux` opens at once from the last scan (marked read-only
  with its age) while a fresh scan runs; disk usage, Activity, Docker and
  History work straight away.
- **Live progress** on every command that walks the disk (`doctor`,
  `biggest`, `logs`, `projects`, `fix`, `docker`, `auto`).
- **A clear doctor:** a usage bar, the 5 biggest folders, the 10 biggest known
  space users, and for each one what `dux fix` can free there. Inodes, deleted
  files still open, and writers appear only when there is a problem.
- **One Cleanup list** shared by the UI, the web dashboard, `dux fix`,
  `dux doctor` and `/api/v1/fixes`, grouped by category (tool caches, project
  build output, logs, leftover files, Docker...).
- **Every suggestion is checked:** `dux fix --dry-run` runs all safety checks
  and the tool's own dry run where it has one (`go clean -n`), and says what
  would run or be refused, with the size counted like `du`. Advice printed by
  `doctor`, alerts and `where` only names commands that do what they say.
- **Short fix list:** one line per fix; `--details` adds why and undo for each
  item, plus items under 1 MiB.
- **Safer detection:** generic build names (`dist`, `build`, `bin`, `out`...)
  count only next to their project file and only when git does not track
  them; home folders, tool caches and app folders in a home (`~/.opencode`...)
  are never projects; old Playwright/Puppeteer browser builds are offered, the
  newest kept.
- **Docker:** unused images are judged by when they arrived on this host;
  only anonymous volumes 30+ days old are offered; images and volumes are
  grouped in use / unused.
- **Full warnings:** RISKY items (such as a `.pulumi` state folder) print the
  full warning and need a typed confirmation; removing the package warns
  first.

## Install

```
curl -fsSL https://github.com/ftahirops/dux/releases/latest/download/install.sh | sudo sh
```

The script picks the package for your system and CPU (x86_64 or arm64),
checks its SHA-256 against the release's `SHA256SUMS`, and installs it:

| System | Package |
| --- | --- |
| Ubuntu 24.04+, Debian 12+ | `.deb` |
| RHEL, Rocky, Alma 9+, Fedora | `.rpm` |
| anything else (older releases, other distros, any libc) | static binary in `/usr/local/bin` |

Packages need nothing beyond the base system; `curl` is recommended for
network alerts. Install, upgrade, downgrade and remove all work; `apt purge`
(or `rpm -e`) leaves nothing in `/etc/dux` or `/var/lib/dux`.

## Set up

```
sudo dux setup
```

It asks for alert channels and sends a test, then thresholds, never-touch
folders and automatic cleanup. It writes `/etc/dux/dux.toml` (mode 600).
Re-run it any time: every answer defaults to the current value.

Or edit `/etc/dux/dux.toml` yourself (Ansible and the like): every setting is
documented in `/usr/share/dux/dux.toml.example` (`dux setup --print-example`).
Changes apply within seconds, with no restart. A mistake is reported in the
system log with its line and reason, and dux keeps the last good settings. An
old `/etc/dux/notify.conf` is still read; `dux.toml` wins.

## Alerts

The sentinel checks each disk every minute, and every 5 seconds once a disk is
past its warning level (85 % by default; critical at 95 %; inodes too). It
alerts:

- when a disk crosses a level,
- when it is clearly worse (5 more points, at most hourly),
- when it recovers, everywhere the alert went.

There are no reminders unless you set them. Channels: system log, ntfy, Slack,
a webhook (JSON) and email (TLS). At 97 % a broadcast to every logged-in
terminal (`wall`) can be turned on. Alerts include where the space is, what
grew and who writes it. Health checks cover filesystem errors, RAID, disk
latency and SMART.

## Cleanup

`dux fix`, `--fix` on any report, and view 4 of the UI list what can be
cleaned:

| Rating | Meaning | Examples |
| --- | --- | --- |
| SAFE | nothing of value is lost | journal over 1 GiB, rotated logs (newest 3 kept), package caches, old crash dumps, Docker build cache |
| CAUTION | recoverable | big active logs emptied in place (last 10 MiB kept aside), unused images, idle projects' build output |
| RISKY | can lose data; needs a typed confirmation | unused volumes, stopped containers, a biggest file |

Check before changing anything:

```
sudo dux fix --dry-run         # every check runs, nothing changes
dux fix --details              # why and undo for each item
dux fix --level 2              # only journal and logs
dux fix --stale-days 30        # only projects idle 30+ days
```

Security, database, mail and kernel logs are protected. dux never touches a
never-touch path, never crosses into another filesystem, and never follows a
symlink while deleting.

### Cleaner registry, explanations and local rules (preview-first)

```
dux cleaners list [--json]                        # 35 built-ins + local rules, status/reasons, auto=false
dux cleaners validate [--json]                    # strict schema and trust checks, non-zero on error
dux fix --explain builtin.cargo-downloads [--details] [--offset N] [--limit M] [--json]
dux cleaners apply ID                             # preview only; never mutates
dux cleaners apply builtin.cargo-downloads --yes  # built-ins only: fresh /proc + lock + identity checks
dux cleaners apply local.app-cache --confirm "/var/cache/myapp/sub"   # local: typed exact target path
```

All new cleaner rules have `auto = false` and `auto_eligible = false` and are
never picked up by automatic cleanup. Local administrator rules live in
`/etc/dux/cleaners.d/*.toml` (root-owned, non-group/world-writable; any trust
or schema error rejects the whole local set closed). Their cache roots come
from `[cleaners] roots = ["id=/abs/path"]` in `dux.toml` and must be root-owned
non-writable directories. Local rules never run with `--yes` or bulk flags:
they require the exact target path typed via `--confirm` or `--interactive`
on a terminal, a fresh definition fingerprint match and fresh `/proc` and
lock probes. Set `[cleaners] enabled = false` to roll back to legacy rules
immediately, or `[cleaners] migrate = ["builtin.cargo-downloads"]` to opt that
single reviewed rule into legacy `dux fix` (it replaces, never duplicates, the
legacy cargo download rule). Report-only package/container previews (APT
autoremove, Pacman, DNF obsolete/archives, Zypper archives, APT lists,
container runtime summaries) never execute commands and print operator hints.

### Automatic cleanup

Automatic cleanup is off by default and never turned on by an install or
upgrade. If you turn it on, you approve:

- the folders it may touch,
- each action: journal, rotated logs, big active logs, project build output,
  unused Docker images, unused Docker volumes,
- the start level (90 % by default) and an optional stop level.

It runs only on a disk past its start level, does the safest actions first,
and alerts what it did and how much it freed. Project build output is
announced 24 hours before deletion: `dux auto keep PATH` keeps it. Logs it
emptied stay watched; if one grows back fast, dux alerts and names the writer.

## Terminal UI

`dux` opens five views, instantly from the last scan while a new one runs:

1. **Disk usage**: folder browser, biggest first, with a disk selector (`d`). Read-only.
2. **Activity**: disk I/O now and who writes (`f` freezes it).
3. **Usage by group**: an Overview of every group's size and what is biggest
   in it, then each group in detail: `o` Overview, `d` Docker, `p` Projects,
   `s` Services, `l` Logs. Places, projects and log groups start folded with
   their totals; items under 1 MiB sit behind one "+N small" row.
4. **Cleanup**: everything cleanable, folded by category (Enter opens one,
   Space picks, `A` applies after a confirmation that shows every warning).
   Press `e` for read-only cleaner explanations (Esc back; never applies).
5. **History**: every action dux took.

Keys are letters and numbers only, never F-keys (terminals and tmux take
many of those): `1`-`5` views, `?` help, `R` rescan, `q` quit, `n`
never-touch on and off wherever a path is shown. The key bar at the bottom
lists the keys of each screen and is clickable. Mouse works, and lists turn
pages.

## Web dashboard, API and metrics

```
dux web --listen 127.0.0.1:8099        # prints the URL with its access token
```

- **Dashboard:** the same five views, read-only, refreshed every 5 minutes.
- **API:** `/api/v1/disks`, `folders`, `biggest`, `logs`, `docker`,
  `projects`, `fixes`, `cleaners` (summary only), `activity`, `history`, `history/folders` and `health`.
  Each returns the same JSON as the matching CLI `--json`; see
  `/usr/share/doc/dux/openapi.yaml`.
- **Metrics:** `/metrics` in Prometheus format: per-mount size, used, free,
  inodes and growth, active alerts, sentinel health, and folder sizes and
  growth.
- **Access:** every request needs the token, as `X-Dux-Token` or
  `Authorization: Bearer`.

## Platforms

Linux on x86_64 (arm64 packages in a later release). Tested on ext4, xfs, btrfs, vfat, tmpfs,
overlayfs, NFS and bind mounts. A dead network mount never hangs dux. The
sentinel runs at the lowest CPU and I/O priority.

## License

dux 1.0 and later: [PolyForm Noncommercial 1.0.0](LICENSE). Free for any
noncommercial use; commercial use needs a license from the author. v0.8.4 and
earlier remain under the MIT license.

History: [CHANGELOG.md](CHANGELOG.md). Specification: [docs/SPEC.md](docs/SPEC.md).
