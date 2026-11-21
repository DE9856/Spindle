# Project memory
Shared memory for this folder. Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Khepri: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `khepri` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (working summary, authoritative for day-to-day) + `docs/Khepri — Design Doc.pdf` (full design, 35 pp, dated 2026-11-20; online copy linked in `CLAUDE.md`).
Status: Phase 1 started; `crates/core` done, other crates are stubs. Build/test: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`. Git repo (local, private); `.project-memory/` is committed now and goes into `.gitignore` before the repo is made public.

## Current work
- Goal: Phase 1: core + CLI (detection, images, audio, remux-only video, archives + safety).
- Plan: `PLAN.md`, step 9 of 9.
- Done: workspace + `crates/core` (36 tests); CLI `crates/khepri` (9 tests); image engine (12 tests); archive engine own libarchive FFI (14 tests); audio engine via rsmpeg (8 tests); video remux (7 tests); fixtures + CLI suites `tests/{conversions,safety}` (341 pairs, 24 malicious) (2026-11-21).
- In progress: nothing; fixtures + suites not yet committed (user commits).
- Next:
  1. Step 9: free-space pre-flight estimates in `core` (CLAUDE.md "Paths + disk") + wire into jobs (out_of_space before starting).
  2. Step 9: GitHub Actions CI workflow (Fedora container; fmt, clippy, test, audit, deny) — user pushes; Windows job after phase 2.
  3. Then Phase 1 wrap-up: re-baseline perf, update CLAUDE.md `Current` phase; test HEIC with a real iPhone file (drop into `tests/fixtures/images/`).
- Blockers / open questions: most-used conversions; repo name + domain (see `design.md`).
- Updated: 2026-11-21 by Claude.

## Rules & gotchas
- `CLAUDE.md` Hard rules apply always: no shelling out to CLI tools, no GPL/nonfree deps, parsing only in sandboxed worker, never touch the source file.
- Dev box: Fedora 44, Rust via rustup (`source ~/.cargo/env`). `cargo-deny`/`cargo-audit` not installed yet.
- To read `docs/*.pdf` use `pdftotext -layout`.
- User does all git commits/GitHub work; Claude drafts one-line commit messages only.
- Regenerate fixtures: `scripts/make-fixtures` (needs dev FFmpeg encoders); suites read whatever is in `tests/fixtures/`.
- FFmpeg: bindings vendored in `third_party/ffmpeg/` (see README there); dev FFmpeg is GPL+nonfree, so always pick encoders by name.
- C libs + Rust's "C" locale: non-ASCII names break libarchive; archive threads use `uselocale(C.UTF-8)` (`archive/handle.rs`).
- libimagequant is GPLv3: use an MIT quantizer for lossy PNG. Fedora's libvips links it (GIF save): bundled vips (AppImage/Windows) must be built without it.
- Public release, own code `MIT OR Apache-2.0`: set `license` in every crate, add LICENSE-MIT + LICENSE-APACHE.
- GPUs: Win = Intel Arc iGPU (QSV), Fedora = RTX 3050 Laptop (NVENC, no AV1 encode). Office COM available on Windows.
- Before making the repo public: add `.project-memory/` to `.gitignore` and `git rm -r --cached` it.

## Topics
- `PLAN.md`: the build plan; read before starting or finishing a step.
- `design.md`: design-doc rationale, rejected alternatives, licensing notes, open questions. Read before tech-stack/licensing decisions.
- `history/`: what happened and why, one file per day; `history/SUMMARY.md` is one line per month. Search it, don't read it all (see RULES.md).
