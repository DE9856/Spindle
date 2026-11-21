# Plan: Phase 2 — helper + IPC + GNOME menu (Windows in 2b)
Created 2026-11-21 · Updated 2026-11-21 · Status: confirmed by user 2026-11-21

## Steps (2a: Linux / GNOME)
- [x] 1. Worker mode `khepri --worker`: one `JobSpec` JSON on stdin -> NDJSON `progress`/`done`/`failed` on stdout, heartbeat <= 10 s, exit 0 = ok; reuses `jobs.rs`. Test env var to force a panic/hang. Done when CLI-free tests drive a worker end to end. (Done: `tests/worker`, 7 tests; new `partial{path}` event; hooks panic|abort|hang|exit3|slow + `KHEPRI_HEARTBEAT_MS`, debug only.)
- [x] 2. Helper core (`crates/helper`, tokio): queue + pools (images/audio = cores, remux 2, video CPU 1, archives 2; memory cap from perf pass), FIFO + shortest-video-first in a batch, space reservations (moved from CLI), spawn workers, timeouts (video 10 min + 2 min/GB, others 2 min, 60 s silence = worker_crash), retry once on crash, cancel (SIGTERM, kill after 3 s, delete `.part`/staging). (Done: `crates/helper/src/lib.rs`, per-pool FIFO dispatchers; `tests/helper` 9 tests. Gaps: cancelled extraction deletes everything (spec: keep finished files, "N of M"); archive timeout 2 min + 1 min/GB confirmed by user.)
- [x] 3. IPC (`interprocess`, `$XDG_RUNTIME_DIR/khepri.sock`): `hello` + proto check, many clients, `enqueue/cancel/subscribe/status/targets`, event broadcast. Single helper per session (socket bind = lock). Clients start it on demand (detached `khepri --helper`, wait <= 300 ms). Idle exit after 5 min with no jobs and no subscribers. (Done: `crates/helper/src/{server,client,shared}.rs`, `khepri --helper [--socket PATH]`, new `cancelled{count}` reply; `tests/ipc` 5 tests; cold start 35 ms, warm connect 0.06 ms in debug.)
- [x] 4. History DB (`rusqlite` bundled, `~/.local/state/khepri/history.db`): one row per job (inputs, target, state, output, `.part`/staging paths, timings, error). Helper startup: mark running jobs failed, delete their leftovers. `khepri history`. Also: cancelled extraction keeps fully written files, deletes the partial one, history says "N of M" (deferred here from step 2). (Done: `crates/helper/src/history.rs`, `khepri history [--limit] [--json]`; cancel keeps finished files, detail "kept N finished files in <dir>" (total M unknown for streaming formats).)
- [x] 5. CLI through the helper: `convert/extract/compress` enqueue, stream events, wait (exit code as now); `enqueue` returns at `accepted` (menus); new `status`, `cancel <id>|--all`. Ctrl+C cancels the CLI's jobs. (Done: `crates/khepri/src/remote.rs`; `enqueue` tag in protocol; `-j` removed (helper pools); `tests/cli` 5 tests; release: cold convert 111 ms, warm 72 ms, enqueue 25 ms, idle helper 29.6 MB RSS (5 MB private).)
- [ ] 6. Notifications (`notify-rust`, D-Bus): one per finished batch ("12 files converted" + Open folder), one per failed file (fixed sentence). Silent for CLI jobs.
- [ ] 7. GNOME Files extension `integrations/nautilus/khepri_menu.py` (no logic): `Convert to >` by MIME, `Extract here` / `Extract to "name/"`, `Compress to >`, folders `Convert contents >`; hidden for non-local URIs; reads cached `khepri targets --dump` (refreshed when the binary changes); runs `khepri enqueue` without blocking. `khepri menu install|uninstall`.
- [ ] 8. Folder jobs: Convert contents (top level unless recursive setting; skip hidden/already-target/unsupported; output `Name (FMT)/` mirroring structure; > 500 files -> refuse with notification until the app exists in phase 5).
- [ ] 9. Settings (`~/.config/khepri/settings.json`, serde defaults): idle timeout, caps, jobs, recursive folders, menu on/off. Unwritable source folder -> `~/Downloads/Khepri/` + say so.
- [ ] 10. Tests + perf: multi-client, cancel, idle exit, startup cleanup, worker crash/hang retry, timeouts, protocol garbage. Targets: menu < 100 ms, queued < 50 ms warm / < 300 ms cold, first progress < 1 s, idle helper < 30 MB.

## Steps (2b: Windows)
- [ ] 11. Platform split behind one trait (`platform/{linux,windows}.rs`): IPC endpoint, spawn detached, notify, free space/memory, Downloads, Mark of the Web on extracted files.
- [ ] 12. Windows builds of libvips/libarchive/minimal FFmpeg (vcpkg or prebuilt), CI `windows-latest` job.
- [ ] 13. Explorer menu via HKCU registry (`khepri menu install`), named pipe `\\\\.\\pipe\\khepri-<user>`, reserved-name / long-path checks on real Windows. Tested on the Windows laptop.

## Constraints and decisions (user-confirmed 2026-11-21)
- Hard rule kept: the helper never parses user files; workers do (sandbox in phase 4).
- Protocol types already in `core::protocol` (proto 1); extend only additively.
- Workers are separate `khepri --worker` processes from now on (unsandboxed until phase 4).
- CLI `convert/extract/compress` go through the helper (one path: queue, pools, history, sandbox later).
- Windows is 2b, after the GNOME menu works on Fedora.
- GNOME menu reads a cached `khepri targets --dump` (refreshed per Khepri version), no process per right-click.

## Open questions
- None.
