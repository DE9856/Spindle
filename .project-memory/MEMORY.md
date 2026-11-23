# Project memory
Shared memory for this folder. Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Khepri: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `khepri` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (authoritative day-to-day) + `docs/Khepri — Design Doc.pdf` (full design, 35 pp).
Status: Phase 1 started; `crates/core` done, other crates are stubs. Build/test: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`. Git repo (local, private); `.project-memory/` is committed now and goes into `.gitignore` before the repo is made public.

## Current work
- Goal: Phase 2b on the Windows laptop (2a Linux done).
- Plan: `PLAN.md` phase 2, steps 1-10 done; 11-13 written, never compiled for Windows.
- Done: Phase 1 + perf (`perf.md`); 2a incl. folder jobs, settings, Downloads fallback, `tests/perf`. All committed 2026-11-21.
- In progress: step 13 menu test: menu INSTALLED in real HKCU (staged exe `C:\Users\Deepesh\.khepri-menu-test\bin`), manual checklist PASSED by user (menus, one notification/archive per batch, no console flash via `khepriw.exe`, Open folder highlights). Final fmt/clippy/test run going; then commit, uninstall (`khepri menu uninstall`). Uncommitted: menu.rs verbatim-path fix, `crates/khepriw`, menu install -> khepriw; run clippy/tests before commit.
- Next (read `windows.md` first):
  1. Full Windows build with C libs (vcpkg, libvips 8.18.7, MSVC FFmpeg); then menu checklist (`windows.md`, incl. toast Open folder click).
  2. First CI run (VIPS pinned in `ci.yml`).
- Blockers / open questions: committed `__pycache__` .pyc files to drop; idle RSS 31 MB vs 30 (PSS 14); console flash on menu click; real `.heic`; repo name; Fedora: rusty_ffmpeg probably probes system (GPL) avdevice/avfilter/swscale, check `ldd`.
- Updated: 2026-11-23 by Claude.

## Rules & gotchas
- `CLAUDE.md` Hard rules apply always: no shelling out to CLI tools, no GPL/nonfree deps, parsing only in sandboxed worker, never touch the source file.
- Dev boxes: Fedora 44 (`source ~/.cargo/env`), Windows 11 laptop (phase 2b; user `!` commands run in Git Bash). `cargo-deny`/`cargo-audit` not installed.
- Read `docs/*.pdf` with `pdftotext -layout`.
- User does all git commits/GitHub work; Claude drafts one-line commit messages only.
- Minimal LGPL FFmpeg: `scripts/build-ffmpeg` -> `third_party/ffmpeg/install` (picked up via `.cargo/config.toml` PKG_CONFIG_PATH + rpath; else system FFmpeg).
- Any `khepri` run (tests AND manual checks) must set KHEPRI_SOCKET + KHEPRI_STATE_DIR, else it uses the user's real socket/history; debug + KHEPRI_STATE_DIR also isolates config, Downloads, notifications.
- Regenerate fixtures: `scripts/make-fixtures` (needs dev FFmpeg encoders); suites read whatever is in `tests/fixtures/`.
- FFmpeg: bindings vendored in `third_party/ffmpeg/` (see README there); dev FFmpeg is GPL+nonfree, so always pick encoders by name.
- C libs + Rust's "C" locale: non-ASCII names break libarchive; archive threads use `uselocale(C.UTF-8)` (`archive/handle.rs`).
- libimagequant is GPLv3: use an MIT quantizer for lossy PNG. Fedora's libvips links it (GIF save): AppImage vips must avoid it; Windows vips 8.18.7 uses the BSD-2 v2.4.1 fork (OK).
- Public release, own code `MIT OR Apache-2.0`: set `license` in every crate, add LICENSE-MIT + LICENSE-APACHE.
- GPUs: Win = Intel Arc iGPU (QSV), Fedora = RTX 3050 Laptop (NVENC, no AV1 encode). Office COM available on Windows.
- Before making the repo public: add `.project-memory/` to `.gitignore` and `git rm -r --cached` it.

## Topics
- `PLAN.md`: the current build plan; read before starting or finishing a step.
- `windows.md`: Windows setup, what's unverified, laptop checklist. Read first on Windows.
- `perf.md`: Phase 1 speed measurements + bottlenecks. Read before perf work.
- `design.md`: design-doc rationale, rejected alternatives, licensing notes, open questions. Read before tech-stack/licensing decisions.
- `history/`: what happened and why, one file per day; `history/SUMMARY.md` is one line per month. Search it, don't read it all (see RULES.md).
