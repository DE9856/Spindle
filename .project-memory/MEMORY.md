# Project memory
Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Khepri: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `khepri` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (authoritative day-to-day) + `docs/Khepri — Design Doc.pdf` (full design, 35 pp).
Status: Phase 1 + 2 done (2026-11-23). Phase 3 current. App crate still a stub. Build/test: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`. Git repo (private); before going public see `design.md` Release checklist.

## Current work
- Goal: Phase 3: video encoding (CPU done; next GPU probe + NVENC/QSV/VAAPI/AMF, pools).
- Plan: `PLAN.md` Phase 3, steps 1-5 done (5 = bbf07a4), step 6 of 9 code done (+ step 0 on Fedora).
- Done: steps 1-5 committed; fe90275 (ci.yml) pushed, CI run 45393971825 running; bbf07a4 not pushed (would cancel it).
- In progress (uncommitted, green on Windows): step 6 GPU encode (`crates/engines/src/video.rs`, `jobs.rs` CPU retry, helper `gpu_encoder_for`, protocol `done.gpu_failed`, `tests/worker` test).
- Next:
  1. When run 45393971825 finishes: user commits step 6, pushes both; check windows-full.
  2. Fedora: step 0; `khepri info` = h264/hevc_nvenc ok; convert clip.mp4 -> webm/mkv shows nvenc/openh264 as expected.
  3. Step 7 pools (GPU encodes still run in the Remux pool).
- Blockers / open questions: PLAN.md open questions; windows-full `continue-on-error` (make blocking?); `__pycache__` .pyc to drop; minor items in `design.md` Open questions.
- Updated: 2026-11-24 by Claude.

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
- `perf.md`: Phase 1 speed measurements + bottlenecks. Read before perf work.
- `design.md`: design-doc rationale, rejected alternatives, licensing notes, open questions. Read before tech-stack/licensing decisions or going public.
- `history/`: what happened and why, one file per day; `history/SUMMARY.md` is one line per month. Search it, don't read it all (see RULES.md).
