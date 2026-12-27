# dux 1.1: integration specification for xgenstack

This document describes what dux **1.1.0** provides (released 2026-11-29;
snapshot as cache, `dux analyze`, faster detection), so that xgenstack (or any other
platform) can use it as a disk-analysis backend. Every command, field and
figure below was checked by running it on 2026-11-29
(vps1, Ubuntu 24.04, 185 GiB root, 3.7 M files, 12 CPUs).

Labels used:

- **BUILT**: built and checked by running it (1.0.0 release, or 1.1 on the branch where marked).
- **GAP**: missing or wrong in 1.0.0; do not rely on it.
- **PROPOSED**: designed, not built, waiting for the owner's approval.

The full product specification is [SPEC.md](SPEC.md). This file covers only
what an integrating platform needs.

---

## 1. Release and supply chain (BUILT)

| Item | Value |
| --- | --- |
| Version | 1.0.0, tag `v1.0.0`, commit `9e1bc3b` |
| Release page | https://github.com/ftahirops/dux/releases/tag/v1.0.0 |
| Stable URL | `https://github.com/ftahirops/dux/releases/latest/download/<file>` |
| CPU | x86_64 only. arm64 is not in this release |
| License | PolyForm Noncommercial 1.0.0 (v0.8.4 and earlier: MIT) |

Release files and their SHA-256 (also in `SHA256SUMS` on the release):

| File | SHA-256 |
| --- | --- |
| `dux-1.0.0-x86_64-linux-musl` (static binary) | `4022b3bb1d45d76fa296d4c1cf48ee823f3468208f34ae7e4e73dfccbf0149c6` |
| `dux_1.0.0-1_amd64.deb` = `dux-latest.deb` | `27db55c529456ce1ad1226c403ed4893d402c21970d4a4bb91a78630210e2abd` |
| `dux-1.0.0-1.x86_64.rpm` | `aea11ac1d94be1d5c8ccd7e37a218870dffc346ab1105c82ed0edc6b1741a696` |
| `install.sh` | checks a package against `SHA256SUMS`, then installs it |

**Pinning:** `/usr/bin/dux` inside the .deb and the .rpm is byte-identical to
the static binary. One pin (`4022b3bb…`) therefore covers a mirrored raw
binary and a binary extracted from the package.

**Checksums are not signed** (GAP): `SHA256SUMS` has no signature yet. A
platform must pin the hash itself, never trust "latest".

**`latest` moves:** `releases/latest/download/dux-latest.deb` now serves
1.0.0. A platform pinned to an older hash will (correctly) refuse it.

**Version string:** `dux --version` prints
`dux 1.0.0 (9e1bc3bc1849) [production] source-sha256=<hash>`. Parse the
second word for the version and the bracketed id for the commit.

### Package contents

```
/usr/bin/dux                               the single binary
/lib/systemd/system/dux-sentinel.service   the watcher (enabled and started on install)
/usr/share/dux/dux.toml.example            every setting, documented
/usr/share/doc/dux/openapi.yaml            web API description
/usr/share/doc/dux/README.md, copyright
```

Upgrade restarts `dux-sentinel`. Removal prints a warning first. `apt purge`
or `rpm -e` removes `/etc/dux` and `/var/lib/dux` entirely.

### Files dux reads and writes

| Path | What |
| --- | --- |
| `/etc/dux/dux.toml` | settings (mode 600), applied live, no restart |
| `/etc/dux/notify.conf` | old 0.x alert settings, still read; `dux.toml` wins |
| `/etc/dux/never-touch` | paths dux never changes, one per line |
| `/etc/dux/cleaners.d/*.toml` | local cleaner rules, read-only by `dux cleaners` (root-owned, non-writable, `O_NOFOLLOW` trust checks; entire local set ignored if any file fails trust/validation) |
| `/etc/dux/cleaner-protect-packages` | optional extra package names excluded from APT autoremove preview |
| `/etc/dux/disable-actions` | present = every change refused (`dux actions off`) |
| `/var/lib/dux/sentinel/<mount>.snap`, `.prev.snap` | the last two folder-size snapshots of each disk |
| `/var/lib/dux/sentinel/history.jsonl` | one line per snapshot: total, entries, top folders |
| `/var/lib/dux/sentinel/status.json` | sentinel health, the same as `/api/v1/health` |
| `/var/lib/dux/ui-cache.json` | last full scan result (instant start of the UI) |
| `/var/log/dux/actions.log` | one JSON line per cleanup action dux performed |

`/var/lib/dux/dux.db*` are leftovers of the 0.6 index. 1.0 does not use them
and prints a note on upgrade.

### Privileges

Run as root. As a normal user, dux reads only what that user can read, and
every change is refused because the never-touch list cannot be read.

---

## 2. Breaking changes from 0.6 (BUILT)

1.0 has **no index and no index daemon**. Each command that needs folder
sizes walks the disk itself, except `where`, which reads the sentinel's last
snapshot. The 0.6 commands are gone, and running them fails with exit code 1
and `dux: <word> is not a folder or a dux command`.

What a 0.6 integration ran, and the 1.0 replacement:

What a 0.6 integration ran, and the replacement. Everything in the 0.6 list
is covered by **one** call since the snapshot-cache work (section 10):
`dux analyze / --json`.

| 0.6 call | Replacement | Notes |
| --- | --- | --- |
| `dux status` (df, inodes, last scan) | `analyze` `disks`, `snapshot_at`; or `dux sentinel --once --json` | per mount: size, used, avail, %, inodes |
| `dux scan / --one-file-system --quiet` | none needed | no index. The sentinel walks each disk hourly (`attribution.every`), on growth, and rescans growing folders |
| `dux top / --dirs --limit N` | `analyze --folders N` → `folders` | the N biggest folders at **any depth** (default 8000) |
| `dux top PATH --dirs` (children of PATH) | `dux where PATH --json` or `dux analyze PATH` | from the snapshot, no walk |
| `dux top / --files --limit N` | `analyze --files N` → `files` | files of 50 MiB and more, with uid and owner |
| `dux top / --inodes` | `analyze --inode-folders N` → `inode_folders` | `entries` (cumulative) and `own_files` (directly inside) |
| `dux by-owner` | `analyze` → `owners` | `uid` (numeric) and `owner` (name or null), bytes, files; whole disk only |
| `dux deleted-open` | `analyze` → `deleted_open`, or `dux leaks --json` | field `size` (bytes) |
| `dux daemon --alert-exec …` | `dux-sentinel` + `[alerts] webhook_url` | JSON webhook, see section 6 |

---

## 3. Command line (BUILT)

Global: `--json` (machine output), `-h`, `-V`. Sizes accept `50M`, `1G`
and similar.

**Exit codes:**

| Code | Meaning |
| --- | --- |
| 0 | ok |
| 1 | error, message on stderr as `dux: …` |
| 2 | wrong usage |
| 3 | refused for safety (never-touch, actions off, failed check) |

**Output streams:** progress (a spinner on stderr) appears only when stderr is
a terminal, so captured output has no spinner. Colours are off when output is
not a terminal or `NO_COLOR` is set.

**Times below** were measured on vps1 (3.3–3.7 M files on `/`, warm cache).
Since 1.1, reports use the sentinel's snapshot when it is younger than 75
minutes and say so ("from the snapshot of 12m ago"); `--fresh` (any command)
walks now. Every file a report lists is re-checked on disk first. The cost of
a walk grows with the number of files, not with their size.

| Command | Purpose | `--json` | Time / peak memory |
| --- | --- | --- | --- |
| `dux` / `dux ui [PATH]` | terminal UI | no | n/a |
| `dux sentinel --once` | df-style check of every disk; alerts on thresholds | **yes** | < 1 s |
| `dux analyze [PATH] [--folders N] [--inode-folders N] [--files N]` | the `dux.analyze/1` document (section 4) | always JSON | 6.6 s / 66 MB (snapshot) |
| `dux where [PATH] [--top N]` | folders and growth from the last snapshot (instant) | yes | 0.2 s / 60 MB |
| `dux biggest [-n N] [--files\|--folders] [--min SIZE] [-l]` | biggest files and folders | yes | 0.1 s / 57 MB (snapshot); 12 s walking |
| `dux logs [-n N] [--min SIZE] [--sample S] [-l]` | every log: size, growth/min, writer, service, container | yes | 3.2 s (3 s is the growth sample) / 79 MB |
| `dux docker [--top N] [--big-log SIZE]` | Docker/Podman: stacks, images, containers, volumes, build cache | yes | 2 s / 44 MB |
| `dux projects [-n N] [--stale-days D]` | projects and apps: source, build output, git | yes | 2.9 s (snapshot) |
| `dux leaks` | deleted files still held open | yes | 0.02 s |
| `dux io [--interval S] [--count N] [--top N]` | live I/O per disk, process and file | yes | interval × count |
| `dux fix [--level 1-3] [--stale-days D] [--quick]` | the checked Cleanup list | yes | 5.0 s / 62 MB (snapshot); 58 s walking |
| `dux doctor [PATH]` | health report: usage, top folders, space users, fixes | yes (= `analyze`) | 5.4 s / 65 MB JSON, 6.5 s / 106 MB text (snapshot) |
| `dux never-touch add\|remove\|list` | manage the never-touch list | `list`: `{file, paths}` | instant |
| `dux actions on\|off` | emergency brake for every change | status: `{actions_allowed, kill_switch}` | instant |
| `dux auto` | automatic-cleanup state | `{enabled, start_pct, stop_pct, approved, folders, announced, kept, watched}` | instant |
| `dux setup [--print-example]` | guided setup / print the example config | no | n/a |
| `dux notify-test [--severity S]` | test alert on every channel | no | n/a |
| `dux web [--listen A] [--token T] [--refresh S]` | read-only dashboard, API, metrics | n/a | one walk per refresh |

### Cleanup switches

These work on `fix`, `doctor`, `logs`, `docker`, `projects` and `biggest`:

| Switch | What it does |
| --- | --- |
| `--fix` | list and pick interactively |
| `--select 1,3,5-7` | apply those numbers without asking |
| `--apply-safe` | apply every SAFE item |
| `--apply-all` | apply every SAFE and CAUTION item; RISKY is never included |
| `--dry-run` | run every safety check and the tool's own dry run (`go clean -n`); change nothing |
| `--details` | why and undo for each item, plus items under 1 MiB |

The numbers are positions in the list as printed in that run. A platform
should not store them across runs.

---

### Cleaner registry commands (BUILT, read-only by default)

- `dux cleaners list [--json]`: definition/instance status and reasons (`dux.cleaners/1` in JSON). 35 built-in definitions cover Cargo/npm/pip/Yarn/pnpm(report-only)/Bun/Next-SWC/Poetry/uv/Conda/Gradle/Maven caches, Cargo sources (report-only), Go build cache native preview, APT autoclean/autoremove/lists, Pacman (`paccache -d -k 2` verified grammar, report-only), DNF cache/obsolete (report-only), Zypper archive-only (report-only), Composer, GitHub Actions/GitLab Runner/Jenkins workspaces (credential, lease and 7-day idle checks), Nginx/Apache configured proxy caches, Docker/Podman/BuildKit/containerd runtime API summaries (report-only), Terraform plugin cache (report-only), Ansible tmp, Pulumi plugins and Hugging Face unreferenced blobs/stale incomplete downloads. New cleaners are never emitted by `auto` (`auto_eligible` is always `false`) and only enter legacy `dux fix` if explicitly opted in via `[cleaners] migrate` (reviewed allowlist: `builtin.cargo-downloads`, replacing legacy suggestion via `Action::RemoveFiles`, never both).
- TUI: in view 4 (Cleanup) press `e` for the read-only cleaner explanation view (background load, Esc back; never picks or applies).
- Prometheus `/metrics`: adds `dux_cleaner_plans`, `dux_cleaner_eligible_bytes`, `dux_cleaner_blocked_files` with only `category` and `reason` labels (closed domains).
- `dux fix --explain ID --json` adds `fingerprint`, `observed_at`, `coverage` (and `uid` per detail row) to explain rows; summary rows keep the exact 13 C10 fields.
- `dux cleaners validate [--json]`: validates built-ins, `[cleaners] roots` and local rule trust/schema; exits `1` on any error (text prints file/field errors; `--json` returns `{ok, builtins_count, local_count, errors}`).
- `dux fix --explain ID [--details] [--offset N] [--limit M] [--json]`: read-only per-instance plan; rejects `--fix`, `--select`, `--apply-*`, `--dry-run` (exit `2`) and unknown IDs (exit `1`); `--limit` range `1..=1000` (default 100). With `--details`, `files` rows are sorted by allocated bytes descending then native path bytes, with `files_total` and `files_omitted`. Report-only APT autoremove includes `packages` (`[{name, version}]`) only in local explain output, and screens out essential/required, protected and all kernel packages.
- `dux cleaners apply ID [--owner-uid U] [--path P] [--yes | --confirm TARGET | --interactive] [--json]`: without those flags always previews only (built-in and local rules; exit 0). `--yes` applies one explicit eligible built-in non-report-only plan only (local rules refused). Local rules require exact target-path typed confirmation (`--confirm TARGET` or `--interactive` on a TTY), never run in bulk, and always require a fresh snapshot fingerprint/revision match (`scope_changed` refusal if edited/removed since preview). Execution re-checks `/proc` and locks every ≤64 files and `(dev, ino, mtime, size)`/`nlink == 1` per file; native APT autoclean runs `apt-get -o Debug::NoLocking=0 -y autoclean` only after fresh simulation package-set parity. Report-only previews are always refused for execution (`policy_denied`). Cross-process `flock` on `/run/lock/dux-cleaner.lock` (never unlinked) plus an in-process mutex serialize cleaner runs. Action brake (`/etc/dux/disable-actions`) marks previews `disabled`/`policy_denied` and stops batches. Every attempt/refusal/revocation writes a summary `cleaner_apply` audit record to `/var/log/dux/actions.log` (no file contents/paths).

## 4. JSON documents (BUILT)

General rules:

- Sizes are bytes. `bytes` means allocated on disk (what `du` counts);
  `apparent` is `st_size`.
- Times are Unix seconds.
- A hard-linked file is counted once.
- Nullable fields are marked `|null`.

### `dux sentinel --once --json` and `/api/v1/disks`

```
[{path, fstype, total, used, avail, pct: float, inodes_total, inodes_used, inode_pct: float}]
```

### `dux biggest --json` and `/api/v1/biggest?n=N`

```
{files: [{path, bytes, apparent, mtime, owner: str|null, what: str|null}],
 folders: [{path, bytes}],            # one and two levels below the root
 entries, file_count, folder_count, unreadable, hardlinks_counted_once, seconds: float}
```

### `dux logs --json` and `/api/v1/logs`

```
{journal_bytes: int|null,
 logs: [{path, bytes, mtime, kind: "system"|"app", group: str, rotated: bool, protected: bool,
         bytes_per_min: float|null, writer: str|null, service: str|null,
         container: str|null, owner: str|null}],
 rotation: {configured: bool, checked: bool, rules: int, host_wide: bool,
   logs: [{path, bytes, growing: bool, rule: "file:line"|null, copytruncate: bool,
           issues: ["no rule"|"rule broken"|"no compress"|"no size limit"], error: str|null}],
   broken: [{file, line, error}], other_errors: [str], dux_rules: [path],
   uncompressed: [{path, bytes, frees_about}]}}
```

- `group` names who owns the log, for example Journal, Operating system, App,
  web server, database, container, pm2 or .NET.
- `protected: true` means security, database, mail or kernel logs, which dux
  never cleans.
- `bytes_per_min` is measured over `--sample` seconds (default 3).
- `rotation` covers active text logs of 100 MiB or more, or growing: the
  logrotate rule that rotates each (`file:line`), and what is wrong with it.
  `checked` is false when `logrotate -d` could not run (not root);
  `broken` lists config places it reports. `uncompressed` are rotated logs
  older than a day, open nowhere, that gzip would shrink by `frees_about`
  bytes (an estimate). `dux_rules` are rules dux wrote.

### `dux docker --json` and `/api/v1/docker`

```
{root, build_cache, build_cache_reclaimable,
 projects:   [{project, images, volumes, writable, logs}],
 containers: [{name, image, project, state, status, writable, log_bytes}],
 images:     [{id, name, created, size, shared, unique, containers}],
 volumes:    [{name, project, size, links}],
 on_disk:    [{path, bytes}]}
```

### `dux projects --json` and `/api/v1/projects`

```
{projects: [{name, path, type, kinds: [str], description, branch, remote,
             source, build_output, git, total, last_activity,
             build_output_dirs: [[path, bytes]]}],
 apps: [{app, path, bytes, newest_change}]}
```

### `dux leaks --json`

```
[{path, pid, process, uid, size}]
```

### `dux io --json`

```
{disks: [{disk, read_bps, write_bps}],
 processes: [{pid, name, unit, read_bps, write_bps}],
 writing: [{path, pid, process, unit, size, write_bps, growth_bps}],
 reading: [...]}
```

### `dux fix --json` and `/api/v1/fixes`: the Cleanup list

```
[{title, group, safety: "SAFE"|"CAUTION"|"RISKY", frees, why, undo,
  applicable: bool, never_touch: bool, manual: str|null}]
```

**`group` values:** Tool caches, Project build output, Logs, Journal,
Docker, Packages, System, Leftover files, Old backups, Web app caches, CI work
folders, Projects, Big files, Explained only. Treat it as an open set: new
groups may appear. The UI, the web dashboard, `dux fix` and `dux doctor` all
use this one list.

**`applicable: false`** means advice only, done by hand (see `manual`).

**How to read the ratings:**

| Rating | Meaning |
| --- | --- |
| SAFE | nothing of value is lost |
| CAUTION | recoverable (rebuild or download again) |
| RISKY | data can be lost; dux needs a typed confirmation |

**Tested:** every item passes `dux fix --dry-run` on vps1 (22 would run, 0
refused).

### Web-only documents

| Endpoint | Shape |
| --- | --- |
| `/api/v1/folders?path=P&n=N` | `{path, bytes, folders: [{path, bytes, entries}]}` |
| `/api/v1/health` | `{host, version, pid, running, started, t, age_seconds, alerts: [...], automatic_cleanup, check_every, check_every_when_warning, growth_bytes_per_second: {mount: float}}` |
| `/api/v1/history` | `{file, rows: [{t, what, bytes, ok, note}]}` (actions dux took) |
| `/api/v1/history/folders?days=D` | `[{mount, t, bytes, entries, walk_s, top: [[path, bytes]]}]` (snapshot history, 1–365 days) |
| `/api/v1/activity` | the same as `dux io --json` |
| `/api/v1/cleaners` | `dux.cleaners/1` cleaner summary (`schema`, `observed_at`, `items` with id/revision/origin/owner_uid/status/reason/safety/bytes/files/estimate/`auto_eligible: false`); token required; summary only — never target paths, usernames or package lists; cached up to 30 s |

---

## 5. Web API (BUILT)

```
dux web --listen 127.0.0.1:8099 [--token T] [--refresh 300]
```

- **Read-only:** every POST gets `405`. No action can be started over HTTP.
- **Token:** every request needs it, as `Authorization: Bearer T` or
  `X-Dux-Token: T`. Without it: `401`. With no `--token`, a random token is
  printed at start.
- **Data:** served from one background scan, refreshed every `--refresh`
  seconds (60 at least). While the first scan runs, `folders`, `biggest`,
  `logs`, `docker`, `projects` and `fixes` answer `503
  {"error":"the first scan is still running"}`. `disks`, `health`, `history`,
  `history/folders` and `activity` answer at once.
- **Errors:** unknown endpoint `404 {"error":"no such endpoint or no data"}`.
- **Prometheus `/metrics`:**
  - per mount: `dux_disk_size_bytes`, `dux_disk_used_bytes`,
    `dux_disk_free_bytes`, `dux_disk_used_ratio`, `dux_disk_inodes_total`,
    `dux_disk_inodes_used`, `dux_disk_growth_bytes_per_second`;
  - per folder: `dux_folder_bytes`, `dux_folder_growth_bytes_per_second`;
  - sentinel: `dux_sentinel_up`, `dux_sentinel_last_report_age_seconds`.
- **No service unit for `dux web`** is shipped. A platform that wants it
  runs it under its own unit and token.

---

## 6. Sentinel and alerts (BUILT)

`dux-sentinel.service` judges each disk every 60 s, and every 5 s once a
disk is past its warning level. Since 1.1 it also samples free space every
2 s (about 1 µs per disk), judges a disk at once when it would be full
within 10 minutes, and remembers the peak between two judgements. It runs at
the lowest CPU and I/O priority.

**Faster detection (1.1):**
- **Fast fill:** measured on a test disk, a fill to 96 % was alerted within
  1 s (1.0: up to 60 s later).
- **Spike:** a level reached and left between two judgements is alerted once
  as a spike (`spike:<mount>`), with how much was written and freed.
- **Write failures from the journal:** "No space left on device", "Disk
  quota exceeded" and filesystem errors (EXT4, XFS, BTRFS, remount
  read-only), named by systemd unit or program, at most once per unit per
  10 minutes with a repeat count. dux ignores its own log lines. Without
  journald, kernel messages from /dev/kmsg.
- **Writers per unit** from cgroup `io.stat`: every 60 s, every 2 s while a
  disk is hot; each unit's writes are remembered for 10 minutes, so a cron
  job that already exited is still named ("(exited or idle)").
- **Deleted-but-open files** are named in the alert (each file once, with
  the processes holding it) when no folder explains the growth or the walk
  total is well below used space.
- **Rescan where it grows:** while a disk grows 1 MiB/s or faster (or would
  be full within 10 minutes), the folder of the fastest-growing open file is
  walked on its own (at most once a minute per folder, one rescan per 30 s, only for a file growing 1 MiB/s or more; open files are checked every 15 s) and patched into the
  snapshot. If it grew by 1 GiB or more since the snapshot, an alert names
  the folder and its writer: key `growing:<folder>`.

**Levels:**
- **Space:** warning 85 %, critical 95 %.
- **Inodes:** the same (85 %, 95 %).
- **Fill forecast (off by default):** warning when the disk will be full
  within 24 h, critical within 2 h.
- **Write burst (off by default):** 5 GiB written within 10 minutes.
- **Read-only disk.**
- **Unresponsive mount:** a dead network mount never hangs dux.

**When it alerts:**
- when a disk crosses a level;
- when it is clearly worse (+5 points, at most hourly);
- when it recovers.

There are no reminders unless they are configured. Alerts include where the
space went, what grew and who writes it.

**Channels:** system log, ntfy, Slack, email (TLS) and a generic webhook.

**Webhook:** set `[alerts] webhook_url` (optionally `webhook_token`, sent as
`Authorization: Bearer`). dux POSTs:

```json
{"source":"dux","severity":"warning","title":"...","body":"...",
 "key":"space:/var","host":"vps1","timestamp":1795941241}
```

- **`severity`:** `info`, `warning`, `critical` or `recovered`.
- **`key`:** stays the same for one condition, so a platform can group alerts
  by it: `space:<mount>`, `inodes:<mount>`, `fill:<mount>`, `burst:<mount>`,
  `readonly:<mount>`, `unresponsive:<mount>`, `auto:readonly`,
  `where:<mount>` (folder attribution); health probes: `fserrors:<device>`
  (kernel filesystem error count), `raid:<md>`, `latency:<disk>`,
  `pressure:<io|memory>`, `smart:<disk>`; automatic cleanup: `auto:<mount>`,
  `auto-notice:<mount>` (build output announced 24 h ahead),
  `regrow:<path>` (a cleaned folder grew back); and since 1.1
  `spike:<mount>`, `growing:<folder>`, `enospc:<unit>`, `quota:<unit>`,
  `fserror:<unit>` (a filesystem error in the journal, by unit; not the same
  as `fserrors:<device>`).
- **Lowest severity sent:** set by `min_push` (default `warning`).
- **Rate limit:** `max_per_hour` (30); extra alerts are summarised.

**Folder snapshots:** each disk is walked hourly (`attribution.every`), and
also when it grew by 1 GiB, but never more often than every 10 minutes. The
last two snapshots are kept. Since 1.1 a snapshot (format v2) also holds the
owners, project markers and the files reports need, and reports read it
instead of walking (section 10). `/api/v1/health` says whether the sentinel
is alive.

**Sandbox note (fixed in 1.1):** the 1.0 unit had `PrivateTmp` and
`ProtectKernelModules`, which mount empty folders over `/tmp`, `/var/tmp`
and `/usr/lib/modules` inside the service, so its walks missed them (about
15 GB on vps1). Both are removed; the sentinel logs a warning at start if any
folder is hidden from it.

---

## 7. Cleanup and safety model (BUILT)

**What dux never touches:**
- a never-touch path;
- databases, Docker/containerd internals (except container `-json.log`
  files), swap, `.git`, system binaries and folders;
- security, database, mail and kernel logs.

**How it deletes:** it never crosses into another filesystem and never
follows a symlink. Every file operation re-checks the path against a swapped
symlink or hard link.

**Emergency brake:** `dux actions off` (the file `/etc/dux/disable-actions`)
makes every change exit with code 3.

**Action log:** every action is appended to `/var/log/dux/actions.log` as
`{t, what, action, level, frees, ok, error}`. `/api/v1/history` serves it.

**Automatic cleanup** (`[auto]`):
- off by default, and never turned on by an install or upgrade;
- runs only on a disk past `start_pct` (90 %), within the approved folders;
- each action is approved on its own: journal, rotated logs, big active logs,
  build output, Docker images, Docker volumes;
- build output is announced 24 h before it is removed.

**Recommendation for a platform that runs its own cleanup:** read the
Cleanup list (`fix --json`) as advice. Do not call `--select` with stored
numbers.

---

## 8. Configuration reference (BUILT)

`/etc/dux/dux.toml`; `dux setup --print-example` prints every key with its
default.

| Section | Keys |
| --- | --- |
| `[alerts]` | `ntfy_url`, `ntfy_token`, `slack_webhook`, `webhook_url`, `webhook_token`, `smtp_url`, `smtp_user`, `smtp_pass`, `mail_from`, `mail_to`, `min_push`, `min_email`, `timeout` (10), `max_per_hour` (30) |
| `[disk]` | `warn_pct` 85, `crit_pct` 95, `inode_warn_pct` 85, `inode_crit_pct` 95, `hysteresis_pct` 3, `check_every` 60s, `check_every_when_warning` 5s, `mounts` [], `repeat_warning` 0, `repeat_critical` 0, `worse_by_pct` 5, `worse_min_gap` 1h, `ease_after` 2m |
| `[growth]` | `fill_alerts` false, `fill_warn_hours` 24, `fill_crit_hours` 2, `fill_warn_history` 5m, `fill_crit_history` 3m, `burst_alerts` false, `burst_size` 5G, `burst_window` 10m |
| `[broadcast]` | `enabled` false, `at_pct` 97, `min_gap` 30m, `max_per_hour` 4 |
| `[attribution]` | `enabled` true, `every` 1h, `min_gap` 10m, `trigger` 1G, `threads` 2, `snapshot_dir` /var/lib/dux/sentinel |
| `[auto]` | `enabled` false, `start_pct` 90, `stop_pct` 0, `folders` [], `journal`, `compress_logs`, `rotated_logs`, `truncate_logs`, `build_caches`, `docker_images`, `docker_volumes` (all false) |
| `[ui]` | `refresh` 5s |
| `[cleaners]` | `roots` (`[]`, list of `"id=/abs/path"` approved cache roots for `local.` rules; parsed as TOML array strings, never split on commas), `enabled` (`true`, master switch; `false` disables new cleaner planning, migrations and local execution and restores legacy `dux fix` rules), `migrate` (`[]`, reviewed legacy IDs to migrate; only `builtin.cargo-downloads` on reviewed allowlist) |
| `[programs]` | `curl`, `wall` |

A mistake in the file is reported in the system log with its line, and the
last good settings stay in force.

---

## 9. Known gaps (1.1)

1. **Not released yet:** the 1.1 work is on branch `dev/spec-1.0`; the
   release (version, files, checksums) is waiting for the owner.
2. **No arm64 packages, and no signature on `SHA256SUMS`.**
3. **No log content analysis:** dux shows which log grows, how fast and who
   writes it, but does not read what the lines say (proposal in 10.3).
4. **Owners are known for a whole disk only**, not for a sub-folder.
5. **A snapshot is up to ~75 minutes old** between walks, except folders the
   rescan patched; every answer says its age, and `--fresh` walks now.
6. **72-hour soak not repeated** on the final build.

---

## 10. Built in 1.1: snapshot as cache, `dux analyze`

### 10.1 `dux analyze [PATH] --json` (BUILT)

One versioned document. From the sentinel's snapshot when it is younger than
75 minutes (no walk), otherwise one walk. `doctor --json` prints the same.

```
{schema: "dux.analyze/1", version, path, generated_at,
 source: "snapshot"|"walk", snapshot_at: int|null, snapshot_age_seconds,
 disks: [... as /api/v1/disks],
 walk: {entries, files, folders, unreadable, hardlinks_counted_once, seconds, started_at},
 total_bytes,
 folders:       [{path, bytes, apparent, entries, own_files, newest_change}],  # N biggest at any depth (--folders, 8000)
 inode_folders: [{path, bytes, apparent, entries, own_files, newest_change}],  # N with most entries (--inode-folders, 200)
 files:  [{path, bytes, apparent, mtime, uid, owner, what}],                   # 50 MiB and up (--files, 50)
 owners: [{uid, owner, bytes, files}],                                         # whole disk only
 deleted_open: [{path, pid, process, uid, size}],
 space_users:  [{path, bytes, what, hint, cleanup_frees, cleanup_items}],      # known space users of 100 MiB+
 cleanup: [... as fix --json],
 errors: [str]}
```

- **Contract:** fields are only ever added under `dux.analyze/1`, never
  renamed or removed. `entries` counts files and folders under a folder,
  itself included; `own_files` counts files directly inside it.
- **Measured on vps1** (3.6 M files, from the snapshot, static build): 6.6 s, 66 MB peak.
  Sizes match `du` (checked on `/etc` and `/usr`).

### 10.2 Snapshot as cache (BUILT)

- **Snapshot v2:** besides every folder, it stores per-owner totals, project
  markers, and the files reports need: logs of 10 MiB and up, files of
  50 MiB and up, and leftover files the catalog knows (dumps and backups of
  1 MiB and up, any size inside a web root). 7.9 MB for 3.3 M files.
- **Used by:** `analyze`, `doctor`, `fix`, `biggest` (with `--min` 50M or
  more), `logs` (`--min` 10M or more), `projects`, the terminal UI at start,
  and `dux web`. R (rescan) in the UI, the UI after a cleanup, and `--fresh` walk.
- **`where --json`:** `{path, filesystem, bytes, entries, snapshot_at,
  snapshot_age_seconds, folders: [{path, bytes}], previous_at,
  changes: [{path, before, after, delta}]}`.
- **Memory (peak, vps1, 3.6 M files, the released static build):**

| Process | 1.0 | 1.1 |
| --- | --- | --- |
| sentinel during a walk | 150 MB | 59 MB |
| sentinel idle | 75 MB | 7 MB |
| `dux analyze` | n/a | 66 MB |
| `dux fix --json` | 116 MB | 62 MB |
| `dux web` | 176 MB | 82 MB (not re-measured for 1.1.0) |
| `dux doctor` (text) | ~130 MB | 106 MB |
| `dux where --json` | 147 MB | 60 MB |

- **Sentinel CPU (vps1, 300 s, `/` growing 5.8 MB/s, one walk in the window):**
  0.11 % of one core. While a disk grows, open files are read only for
  processes writing 1 MiB/s or more.
- Memory grows with the number of folders (about 150 bytes each in the
  tree), not with file sizes.

### 10.3 Log content analysis (PROPOSED, not decided)

This would answer why a log grows (DEBUG noise, an error loop, statement
logging), not just which log grows.

- **Sampling:** only for logs that are big or growing fast, read at most the
  last 4–8 MiB, or only the bytes appended since the last look.
- **Levels** for known formats: Laravel/Monolog, PostgreSQL, MongoDB JSON,
  Docker JSON logs, pino/winston, Python, logback, nginx, and journald
  priority.
- **Repeated lines:** mask numbers, ids and quoted values, then count repeated
  line patterns. This finds "one exception repeated 40,000 times/min" or
  "92 % of bytes are DEBUG".
- **Config evidence:**
  - Laravel `.env`: `APP_DEBUG`, `LOG_LEVEL`;
  - PostgreSQL: `log_statement`, `log_min_duration_statement`;
  - MongoDB: `systemLog.verbosity`, profiler level.
- **Advice only:** dux never changes an application's config.
- **Expected cost:**
  - about 20–40 ms of CPU per log sampled, and a few MB of memory;
  - in the sentinel, it runs only when an alert fires, so there is no cost
    while disks are healthy;
  - optional continuous tracking would be below 0.5 % of one core.
- **Privacy:** shows only masked patterns and short samples, root only, and
  sends nothing off the server.
- **Limits:**
  - "bug" is a heuristic, reported as "likely" with the counts;
  - PostgreSQL disk growth is often WAL rather than logs, which needs a
    database query and is a separate feature.
- **Output:** `log_findings` in `dux analyze`, the `dux logs` detail, and
  alert text.
- **Estimated work:**
  - first version (on demand, plus at alert time): ~5–7 days;
  - continuous tracking: +2–3 days.

---

## 11. Guidance for an integrating platform

- **Parse JSON only.** Text output is for people and changes between releases.
- **Pin the binary hash.** Accept an existing `/usr/bin/dux` only if its hash
  matches. Check that `dux --version` starts with `dux 1.`.
- **Run walking commands in the background** and cache the result with its
  time. Do not block a request on a walk.
- **For instant answers, use the sentinel's data:** `sentinel --once --json`,
  `/api/v1/health` and `/api/v1/history/folders`. These need no walk.
- **Treat the Cleanup list as advice** if the platform runs its own audited
  cleanup. Ratings, sizes, `why` and `undo` are stable fields.
- **Respect never-touch.** `/etc/dux/never-touch` is the owner's list of
  protected paths. The `never_touch: true` items in the Cleanup list are
  already marked.
- **Watch for exit code 3.** It means dux refused for safety, not that it
  failed.
