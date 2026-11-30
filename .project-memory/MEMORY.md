# Project memory
Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Khepri: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `khepri` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (authoritative day-to-day) + `docs/Khepri — Design Doc.pdf` (full design, 35 pp).
Status: Phases 1-4 done; Phase 5 (Slint app) in progress. Build/test: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`. Git repo (private); before going public see `design.md` Release checklist.

## Current work
- Goal: Phase 5: Slint desktop app (CLAUDE.md "Desktop app (Slint)").
- Plan: `PLAN.md`, step 8 of 10 (1-3 done both laptops; 4 done on Windows, Fedora check batched).
- Done: Phase 5 steps 1-3 (Windows checks of 2 + 3 passed 2026-11-30; kit `~\.khepri-menu-test\run-app.cmd` / `run-cli.cmd`, `step3\`).
- In progress: CI fix for Fedora clippy (`zbus::zvariant::Value` deprecated, `notify.rs`) uncommitted; steps 1-8 built (8 pushed 1b0eec3). Windows step 7 Settings manual check still not done. Ask user: delete 4 test rows a test leaked into the real %LOCALAPPDATA%\Khepri\history.db.
- Next (order agreed 2026-11-30: Windows steps 5-8, then one Fedora visit):
  1. User commits + pushes the CI fix; watch the Fedora job (first Linux test run since step 5); fix what it finds. Windows step 7 Settings check.
  2. One Fedora visit: pull, full suite, run PLAN.md "Fedora checklist" (steps 4-8, NVENC bench).
  3. Steps 9-10 (tests + polish, close-out) on both laptops.
  Optional: OneDrive placeholder at low IL (ask user); `phase4` perf on AC; Win menu still installed from `.khepri-menu-test\bin` (`menu uninstall` later).
- Blockers / open questions: AVI rotation, NVENC short-clip start-up (`design.md`). Tracked `.pyc`: user runs `git rm -r --cached integrations/nautilus/__pycache__ tests/menu/__pycache__`.
- Updated: 2026-11-30 by Claude (Windows, step 8 pushed; CI red found).

## Rules & gotchas
- `CLAUDE.md` Hard rules apply always: no shelling out to CLI tools, no GPL/nonfree deps, parsing only in sandboxed worker, never touch the source file.
- Dev boxes: Fedora 44 (`source ~/.cargo/env`), Windows 11 laptop (user `!` commands run in Git Bash). `cargo-deny`/`cargo-audit` not installed.
- User does all git commits/GitHub work; Claude drafts one-line commit messages only.
- After every user push: check CI (`gh run list`, `gh run view <id> --log-failed`) before the next step. Fedora clippy failing hides the Fedora tests (missed for steps 5-8 on 2026-11-30).
- Minimal LGPL FFmpeg: `scripts/build-ffmpeg` -> `third_party/ffmpeg/install` (picked up via `.cargo/config.toml` PKG_CONFIG_PATH + rpath; else system FFmpeg).
- Any `khepri` run (tests AND manual checks) must set KHEPRI_SOCKET + KHEPRI_STATE_DIR, else it uses the user's real socket/history; debug + KHEPRI_STATE_DIR also isolates config, Downloads, notifications.
- Regenerate fixtures: `scripts/make-fixtures` (needs dev FFmpeg encoders); suites read whatever is in `tests/fixtures/`.
- FFmpeg: bindings vendored in `third_party/ffmpeg/` (see README there); dev FFmpeg is GPL+nonfree, so always pick encoders by name.
- C libs + Rust's "C" locale: non-ASCII names break libarchive; archive threads use `uselocale(C.UTF-8)` (`crates/engines/src/archive/handle.rs`).
- libimagequant is GPLv3: use an MIT quantizer for lossy PNG. Fedora's libvips links it (GIF save): AppImage vips must avoid it; Windows vips 8.18.7 uses the BSD-2 v2.4.1 fork (OK).
- GPUs: Win = Intel Arc iGPU (QSV), Fedora = RTX 3050 Laptop (NVENC, no AV1 encode). Office COM available on Windows.

## Topics
- `PLAN.md`: the Phase 5 build plan; read before starting or finishing a step.
- `windows.md`: Windows laptop setup, next-session checklist, manual checks. Read first on Windows.
- `fedora.md`: Fedora laptop setup + notes. Read first on Fedora.
- `perf.md`: Phase 1 speed measurements + bottlenecks. Read before perf work.
- `design.md`: design-doc rationale, rejected alternatives, licensing notes, open questions. Read before tech-stack/licensing decisions or going public.
- `history/`: what happened and why, one file per day; `history/SUMMARY.md` is one line per month. Search it, don't read it all (see RULES.md).
