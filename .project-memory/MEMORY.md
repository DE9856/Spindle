# Project memory
Shared memory for this folder. Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Khepri: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `khepri` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (authoritative day-to-day) + `docs/Khepri — Design Doc.pdf` (full design, 35 pp).
Status: Phase 1 + 2a done (Fedora); 2b (Windows build, Explorer menu, `khepriw.exe`) done on the laptop, CI being made green. App crate still a stub. Build/test: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`. Git repo (local, private); `.project-memory/` is committed now and goes into `.gitignore` before the repo is made public.

## Current work
- Goal: Phase 2b on the Windows laptop (2a Linux done).
- Plan: `PLAN.md` phase 2, steps 1-11 + 13 done; 12 done locally, CI pending.
- Done: Phase 1 + perf; 2a; 2b on the laptop: full Windows build green (06e7e9c), Explorer menu checklist passed + `khepriw.exe` launcher (1385467, pushed 2026-11-23). Test menu uninstalled.
- In progress: first CI run 45192322178: windows-core green; windows-full built all C libs, 1 CLI timing test failed; fedora failed (no libavdevice). Fixes pushed (d915981); second run 45204182011: fedora only cargo deny (0BSD), windows-full 1 race in `status`; both fixed locally, awaiting push.
- Next (read `windows.md` first):
  1. Second CI run green -> tick step 12, close phase 2.
  2. Fedora: rerun `scripts/build-ffmpeg`, then the full test suite after today's changes.
- Blockers / open questions: committed `__pycache__` .pyc files to drop; idle RSS 31 MB vs 30 (PSS 14); real `.heic`; repo name; rare `.part` leak in cancel tests under load (unconfirmed fixed); optional Defender exclusion for `.khepri-target`; Fedora: rerun `scripts/build-ffmpeg` (now builds avdevice/avfilter/swscale; old builds linked the system GPL ones).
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
