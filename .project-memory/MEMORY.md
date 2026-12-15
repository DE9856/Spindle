# Project memory
Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Spindle: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `spindle` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (authoritative day-to-day) + `docs/Spindle — Design Doc.pdf` (full design, 35 pp).
Status: Phases 1-4 done; Phase 5 (Slint app) in progress. Build/test: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`. Git repo (private); before going public see `design.md` Release checklist.

## Current work
- Goal: Phase 5: Slint desktop app (CLAUDE.md "Desktop app (Slint)").
- Plan: `PLAN.md`, step 10 of 10 (steps 1-9 done both laptops, 2026-12-15).
- Done: Fedora checklist 4-8 + step 9 on Fedora (polish, tooltips, keyboard, screen tests `crates/app/src/lib.rs` `mod screens`): `history/2026-12-09.md`.
- In progress: nothing running. Uncommitted: Windows delay-load (`crates/spindle/build.rs`, start 145 -> ~35 ms), CLAUDE.md Dev line, memory; full suite 252/252 + fmt + clippy green on Windows. User commits + pushes, then check CI.
- Next:
  1. After push: CI green (windows-full builds the delay-load).
  2. Rest of step 10 on Fedora: manual checks + perf, CLAUDE.md update (Current -> phase 6), archive PLAN.md.
  Optional: OneDrive placeholder at low IL (ask user); `phase4` perf on AC; Windows 7z 7x slower (`perf.md`; now also makes 7z Smallest time out on ~270 MB); Ask user: delete 4 test rows leaked into the real %LOCALAPPDATA%\Khepri\history.db (old name).
- Blockers / open questions: AVI rotation, NVENC short-clip start-up (`design.md`). Tracked `.pyc`: user runs `git rm -r --cached integrations/nautilus/__pycache__ tests/menu/__pycache__`.
- Updated: 2026-12-15 by Claude (Windows: step 10 Windows half done, delay-load fix).

## Rules & gotchas
- `CLAUDE.md` Hard rules apply always: no shelling out to CLI tools, no GPL/nonfree deps, parsing only in sandboxed worker, never touch the source file.
- Dev boxes: Fedora 44 (`source ~/.cargo/env`), Windows 11 laptop (user `!` commands run in Git Bash). `cargo-deny`/`cargo-audit` not installed.
- User does all git commits/GitHub work; Claude drafts one-line commit messages only.
- After every user push: check CI (`gh run list`, `gh run view <id> --log-failed`) before the next step. Fedora clippy failing hides the Fedora tests (missed for steps 5-8 on 2026-11-30).
- Minimal LGPL FFmpeg: `scripts/build-ffmpeg` -> `third_party/ffmpeg/install` (picked up via `.cargo/config.toml` PKG_CONFIG_PATH + rpath; else system FFmpeg).
- Restart the test app after rebuilding (else it runs a deleted binary).
- Any `spindle` run (tests AND manual checks) must set SPINDLE_SOCKET + SPINDLE_STATE_DIR, else it uses the user's real socket/history; debug + SPINDLE_STATE_DIR also isolates config, Downloads, notifications.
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
