# Project memory
Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Khepri: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `khepri` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (authoritative day-to-day) + `docs/Khepri — Design Doc.pdf` (full design, 35 pp).
Status: Phase 1 + 2 done (2026-11-23). Phase 3 current. App crate still a stub. Build/test: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`. Git repo (private); before going public see `design.md` Release checklist.

## Current work
- Goal: Phase 3 video encoding: finish on Fedora (NVENC, new fixtures), then close out.
- Plan: `PLAN.md` steps 1-7 done; 8 done on Windows (Fedora part left); then 9. Step 0 also on Fedora.
- Done: steps 1-8 (Windows) committed + pushed, last 1efccb4; CI run 45420635571 rebuilds FFmpeg with dav1d (check all 3 jobs: `gh run view 45420635571`).
- In progress: nothing uncommitted except this handoff (memory only).
- Next (on the Fedora laptop): follow `fedora.md` runbook top to bottom (dav1d pkg, build-ffmpeg, ldd, tests, make-fixtures + commit, matrix findings, NVENC info/convert, bench), then PLAN step 9.
- Blockers / open questions: GPU pool 2 to confirm with NVENC; AVI loses rotation (`design.md`); windows-full `continue-on-error` (make blocking?); `__pycache__` .pyc to drop.
- Updated: 2026-11-24 by Claude (handoff to Fedora).

## Rules & gotchas
- `CLAUDE.md` Hard rules apply always: no shelling out to CLI tools, no GPL/nonfree deps, parsing only in sandboxed worker, never touch the source file.
- Dev boxes: Fedora 44 (`source ~/.cargo/env`), Windows 11 laptop (user `!` commands run in Git Bash). `cargo-deny`/`cargo-audit` not installed.
- User does all git commits/GitHub work; Claude drafts one-line commit messages only.
- Minimal LGPL FFmpeg: `scripts/build-ffmpeg` -> `third_party/ffmpeg/install` (picked up via `.cargo/config.toml` PKG_CONFIG_PATH + rpath; else system FFmpeg).
- Any `khepri` run (tests AND manual checks) must set KHEPRI_SOCKET + KHEPRI_STATE_DIR, else it uses the user's real socket/history; debug + KHEPRI_STATE_DIR also isolates config, Downloads, notifications.
- Regenerate fixtures: `scripts/make-fixtures` (needs dev FFmpeg encoders); suites read whatever is in `tests/fixtures/`.
- FFmpeg: bindings vendored in `third_party/ffmpeg/` (see README there); dev FFmpeg is GPL+nonfree, so always pick encoders by name.
- C libs + Rust's "C" locale: non-ASCII names break libarchive; archive threads use `uselocale(C.UTF-8)` (`crates/engines/src/archive/handle.rs`).
- libimagequant is GPLv3: use an MIT quantizer for lossy PNG. Fedora's libvips links it (GIF save): AppImage vips must avoid it; Windows vips 8.18.7 uses the BSD-2 v2.4.1 fork (OK).
- GPUs: Win = Intel Arc iGPU (QSV), Fedora = RTX 3050 Laptop (NVENC, no AV1 encode). Office COM available on Windows.

## Topics
- `PLAN.md`: the current build plan; read before starting or finishing a step.
- `windows.md`: Windows setup, what's unverified, laptop checklist. Read first on Windows.
- `fedora.md`: Fedora laptop runbook (Phase 3 steps left there). Read first on Fedora.
- `perf.md`: Phase 1 speed measurements + bottlenecks. Read before perf work.
- `design.md`: design-doc rationale, rejected alternatives, licensing notes, open questions. Read before tech-stack/licensing decisions or going public.
- `history/`: what happened and why, one file per day; `history/SUMMARY.md` is one line per month. Search it, don't read it all (see RULES.md).
