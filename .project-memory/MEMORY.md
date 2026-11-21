# Project memory
Shared memory for this folder. Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Khepri: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `khepri` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (authoritative day-to-day) + `docs/Khepri — Design Doc.pdf` (full design, 35 pp).
Status: Phase 1 started; `crates/core` done, other crates are stubs. Build/test: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`. Git repo (local, private); `.project-memory/` is committed now and goes into `.gitignore` before the repo is made public.

## Current work
- Goal: Phase 2: helper + IPC + GNOME menu, then Windows menu + CI Windows build.
- Plan: `PLAN.md` phase 2 (confirmed), step 6 of 13. Finished: `history/plan-2026-11-21-phase1.md`, `history/plan-2026-11-21-perf.md`.
- Done: Phase 1 + perf pass (2026-11-21; results in `perf.md`).
- In progress: nothing; step 5 not yet committed (user commits); CI not yet run.
- Next:
  1. Step 6: notifications (`notify-rust`): one per finished batch + Open folder, one per failed file; silent for CLI.
  2. Step 7: GNOME Files extension (cached `targets --dump`, `khepri enqueue`), `khepri menu install`.
  3. Step 8: folder jobs.
- Blockers / open questions: first CI run; real `.heic`; report rs-vips/rsmpeg NULL-slice bugs?; repo name (see `design.md`).
- Updated: 2026-11-21 by Claude.

## Rules & gotchas
- `CLAUDE.md` Hard rules apply always: no shelling out to CLI tools, no GPL/nonfree deps, parsing only in sandboxed worker, never touch the source file.
- Dev box: Fedora 44, Rust via rustup (`source ~/.cargo/env`). `cargo-deny`/`cargo-audit` not installed yet.
- Read `docs/*.pdf` with `pdftotext -layout`.
- User does all git commits/GitHub work; Claude drafts one-line commit messages only.
- Minimal LGPL FFmpeg: `scripts/build-ffmpeg` -> `third_party/ffmpeg/install` (picked up via `.cargo/config.toml` PKG_CONFIG_PATH + rpath; else system FFmpeg).
- Tests: any `khepri` CLI run must set KHEPRI_SOCKET + KHEPRI_STATE_DIR (use `tests/common` `khepri()`), else it starts a helper on the user's real socket/history.
- Regenerate fixtures: `scripts/make-fixtures` (needs dev FFmpeg encoders); suites read whatever is in `tests/fixtures/`.
- FFmpeg: bindings vendored in `third_party/ffmpeg/` (see README there); dev FFmpeg is GPL+nonfree, so always pick encoders by name.
- C libs + Rust's "C" locale: non-ASCII names break libarchive; archive threads use `uselocale(C.UTF-8)` (`archive/handle.rs`).
- libimagequant is GPLv3: use an MIT quantizer for lossy PNG. Fedora's libvips links it (GIF save): bundled vips (AppImage/Windows) must be built without it.
- Public release, own code `MIT OR Apache-2.0`: set `license` in every crate, add LICENSE-MIT + LICENSE-APACHE.
- GPUs: Win = Intel Arc iGPU (QSV), Fedora = RTX 3050 Laptop (NVENC, no AV1 encode). Office COM available on Windows.
- Before making the repo public: add `.project-memory/` to `.gitignore` and `git rm -r --cached` it.

## Topics
- `PLAN.md`: the current build plan; read before starting or finishing a step.
- `perf.md`: Phase 1 speed measurements + bottlenecks (startup, encoders, 7z, fsync). Read before perf work.
- `design.md`: design-doc rationale, rejected alternatives, licensing notes, open questions. Read before tech-stack/licensing decisions.
- `history/`: what happened and why, one file per day; `history/SUMMARY.md` is one line per month. Search it, don't read it all (see RULES.md).
