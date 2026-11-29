# dux 1.0.0: integration specification for xgenstack

This document describes what dux **1.0.0** provides today, so that xgenstack
(or any other platform) can use it as a disk-analysis backend. Every command,
field and figure below was checked against the released binary on 2026-11-29
(vps1, Ubuntu 24.04, 185 GiB root, 3.7 M files, 12 CPUs).

Labels used:

- **BUILT**: in the 1.0.0 release, checked by running it.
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

| 0.6 call | 1.0 replacement | Notes |
| --- | --- | --- |
| `dux status` (df, inodes, last scan) | `dux sentinel --once --json`, or `/api/v1/disks` | per mount: size, used, avail, %, inodes. Last snapshot time: `/api/v1/health` or `history/folders` |
| `dux scan / --one-file-system --quiet` | none needed | no index to build. The sentinel snapshots each disk every hour (`attribution.every`) and on growth |
| `dux top / --dirs --limit N` | `dux biggest --json -n N --folders` | **GAP:** only folders one and two levels down, not N at any depth |
| `dux top PATH --dirs` (children of PATH) | `/api/v1/folders?path=PATH&n=N` (needs `dux web`) | children with bytes and entries. **GAP:** no CLI JSON (`where --json` prints text) |
| `dux top / --files --limit N` | `dux biggest --json -n N --files --min 1M` | size, apparent size, mtime, owner, what it is |
| `dux top / --inodes` | `/api/v1/folders` `entries` per child | **GAP:** no "folders with most files" list |
| `dux by-owner` | none | **GAP:** no per-owner totals in 1.0 |
| `dux deleted-open` | `dux leaks --json` | field `size` (bytes), not `bytes` |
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

**Times below** were measured on vps1 (3.7 M files on `/`, warm cache). The
cost of a walk grows with the number of files, not with their size.

| Command | Purpose | `--json` | Time / peak memory |
| --- | --- | --- | --- |
| `dux` / `dux ui [PATH]` | terminal UI | no | n/a |
| `dux sentinel --once` | df-style check of every disk; alerts on thresholds | **yes** | < 1 s |
| `dux where [PATH] [--top N]` | folders and growth from the last snapshot (instant) | **GAP: prints text** | 0.15 s / 147 MB |
| `dux biggest [-n N] [--files\|--folders] [--min SIZE] [-l]` | biggest files and folders (walks) | yes | 12 s / 81 MB |
| `dux logs [-n N] [--min SIZE] [--sample S] [-l]` | every log: size, growth/min, writer, service, container | yes | 16 s / 81 MB |
| `dux docker [--top N] [--big-log SIZE]` | Docker/Podman: stacks, images, containers, volumes, build cache | yes | 2 s / 44 MB |
| `dux projects [-n N] [--stale-days D]` | projects and apps: source, build output, git | yes | ~15 s |
| `dux leaks` | deleted files still held open | yes | 0.02 s |
| `dux io [--interval S] [--count N] [--top N]` | live I/O per disk, process and file | yes | interval × count |
| `dux fix [--level 1-3] [--stale-days D] [--quick]` | the checked Cleanup list | yes | 58 s / 116 MB |
| `dux doctor [PATH]` | health report: usage, top folders, space users, fixes | **GAP: prints text** | ~55 s |
| `dux never-touch add\|remove\|list` | manage the never-touch list | **GAP: list prints text** | instant |
| `dux actions on\|off` | emergency brake for every change | **GAP: prints text** | instant |
| `dux auto` | automatic-cleanup state | **GAP: prints text** | instant |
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
         container: str|null, owner: str|null}]}
```

- `group` names who owns the log, for example Journal, Operating system, App,
  web server, database, container, pm2 or .NET.
- `protected: true` means security, database, mail or kernel logs, which dux
  never cleans.
- `bytes_per_min` is measured over `--sample` seconds (default 3).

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

`dux-sentinel.service` checks each disk every 60 s, and every 5 s once a
disk is past its warning level. It runs at the lowest CPU and I/O priority.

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
  `readonly:<mount>`, `unresponsive:<mount>`, `auto:readonly`.
- **Lowest severity sent:** set by `min_push` (default `warning`).
- **Rate limit:** `max_per_hour` (30); extra alerts are summarised.

**Folder snapshots:** each disk is walked hourly, and also when it grew by
1 GiB, but never more often than every 10 minutes. The last two snapshots are
kept. `dux where` and `/api/v1/history/folders` read them; `/api/v1/health`
says whether the sentinel is alive.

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
| `[auto]` | `enabled` false, `start_pct` 90, `stop_pct` 0, `folders` [], `journal`, `rotated_logs`, `truncate_logs`, `build_caches`, `docker_images`, `docker_volumes` (all false) |
| `[ui]` | `refresh` 5s |
| `[programs]` | `curl`, `wall` |

A mistake in the file is reported in the system log with its line, and the
last good settings stay in force.

---

## 9. Known gaps in 1.0.0

1. **`--json` ignored:** `where`, `doctor`, `never-touch list`, `actions` and
   `auto` print text even with `--json`.
2. **No single-walk analysis:** `biggest`, `logs`, `projects` and `fix` each
   walk the disk separately (12–58 s each on 3.7 M files). A platform that
   needs all of them pays for several walks.
3. **No deep folder list from the CLI:** there is no list of the N biggest
   folders at any depth, and no list of the folders with the most files.
   `/api/v1/folders` gives the children of one path, from the web scan.
4. **No per-owner (uid) totals.**
5. **No log content analysis:** dux shows which log grows, how fast and who
   writes it, but does not read what the lines say.
6. **No arm64 packages, and no signature on `SHA256SUMS`.**
7. **72-hour soak not repeated** on the final 1.0.0 build.

---

## 10. Proposed (not built; needs the owner's approval)

### 10.1 `dux analyze [PATH] --json`: one walk, one versioned document

This would close gaps 1–4 for platforms.

```
{schema: "dux.analyze/1", version, path, started_at, seconds,
 disks: [... as /api/v1/disks],
 walk: {entries, files, folders, unreadable, hardlinks_counted_once},
 folders: [{path, bytes, apparent, entries, newest_change}],     # N biggest at any depth (default 8000)
 inode_folders: [{path, entries, bytes}],                         # N folders with most files
 files: [{path, bytes, apparent, mtime, uid, owner, what}],
 owners: [{uid, owner, bytes, files}],
 deleted_open: [... as leaks],
 space_users: [{path, bytes, what, hint}],                        # doctor's known space users
 cleanup: [... as fix --json]}
```

- **Contract:** fields are only ever added under `dux.analyze/1`, never
  renamed or removed.
- **Cost:** expected about the same as `dux fix --json` (one walk: ~55 s and
  ~120 MB on 3.7 M files). A platform would run it in the background and
  serve the last result with its age.
- **Related fixes:** `where --json` and `doctor --json` would output JSON.

### 10.2 Log content analysis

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
