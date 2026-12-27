# Dux 1.2.2 cleanup review — 2026-12-22

**Hold production rollout.** Reviewed the working tree at 347794d including uncommitted changes against /home/dux.md (Draft 1). The repository's revised spec differs on local confirmation. Record the exact release commit and rerun checks before promotion.

## 1. Confirmed scope can expand (release blocker, C02/C04)

In src/cleaners/apply.rs lines 159–231, run_cleaner_apply matches rule ID, owner, directory and definition fingerprint. It executes the refreshed file list. The definition fingerprint in schema.rs does not bind that list. APT rechecks the refreshed package list in main.rs, so the original selection can also be lost there.

Reproduced in an isolated copy using the existing edited_rule_fingerprint_revokes_pending_selection fixture. Redirect the test lock away from the host. Preview one eligible old file, clone the plan, add a second eligible old file with its own inode only to the refreshed plan, keep the same rule and target, confirm the original path and count calls to a no-op apply callback. Observed Completed with two calls. Expected scope_changed and zero calls. No live cleanup was performed.

Bind consent to native paths, file identities and metadata, mount, policy, rating, action and exact package/version set. Reject broader or replaced selections before invoking any callback. Validate the original identities again at the descriptor-relative operation. Test new arrivals, same-name replacements, policy edits, changed package versions and unchanged plans.

## 2. Migrated Cargo loses safeguards (high, C03/C04)

src/cleaners/migrate.rs lines 121–134 reduces selected files to paths. src/cleanup.rs lines 902–910 and 1315–1341 check current file state without the original identity or retention evidence. An inactive old archive replaced with a fresh closed file at the same path can still be removed. The early error return also bypasses the common audit call after partial mutation. Keep migration disabled until the checked executor covers this route. Test a replacement and a mid-batch failure with accurate partial audit counts.

## 3. Local confirmation differs from the requested baseline (C04/C07)

**Resolved 2026-12-27:** the owner approved the revised contract: non-interactive `--confirm <exact target path>` stays allowed (docs/CLEANER_SPEC.md). Items 1 and 2 were fixed in 1.2.3.

src/main.rs lines 666–685 allow a noninteractive --confirm path. The revised repository specification permits this. Draft 1 requires interactive confirmation. Enforce a terminal for local execution or explicitly approve the revised contract. Ensure RISKY always requires warning and typed confirmation.

## 4. Release evidence (C11)

docs/CLEANER_IMPLEMENTATION_PLAN.md lines 159–161 record two noisy benchmark samples and a comparison with a bare walker. Repeat on the same host and snapshot against the actual legacy baseline with five valid warm runs. Record median latency, peak RSS and scan counts. Exercise disposable package, filesystem and container integrations on the final build. An automated checklist cannot substitute for these results.

## Verification results

cargo fmt --check, cargo clippy --locked --all-targets and git diff --check passed. cargo test --locked ran in 270.98 seconds with 249 passed, five failed and four ignored. All five failures passed on a serial rerun outside sandbox restrictions. The four ignored cases cover the million-path benchmark, live Docker actions, target filesystem operations and long fuzzing. The additional simulated deletion regression failed separately. No production deployment or application source edits were made.
