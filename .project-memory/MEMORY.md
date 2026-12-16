# Project memory
Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Spindle: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `spindle` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (authoritative day-to-day) + `docs/Spindle — Design Doc.pdf` (full design, 35 pp).
Status: Phases 1-5 done (5: Fedora close-out left); Phase 6 (docs) in progress. Build/test: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check`. Git repo (private); before going public see `design.md` Release checklist.

## Current work
- Goal: Phase 6: documents (built-in, then Office tier).
- Plan: `PLAN.md` (Phase 6). Steps 0a, 1-6 done on Windows; left: 0b + 7 (Fedora), 8 (both).
- Done: full Windows suite green 2026-12-16 (incl. `tests/office`, real MS Office).
- In progress: nothing running. User committing + pushing steps 4-6 + memory (2026-12-16 evening).
- Next:
  1. Check CI for that push: all 3 jobs (Fedora = first Linux build of the Office code; cargo deny).
  2. On Fedora: `PLAN.md` "Fedora checklist" (suite, menu tests, step 0b, step 7 LibreOffice).
  3. Step 8 close-out on both (About check, CLAUDE.md: SPINDLE_OFFICE, office_idle_s, Office host, menu refresh). Optional items: `PLAN.md` Open questions.
- Blockers / open questions: AVI rotation, NVENC short-clip start-up (`design.md`). Tracked `.pyc`: user runs `git rm -r --cached integrations/nautilus/__pycache__ tests/menu/__pycache__`.
- Updated: 2026-12-16 by Claude (handoff, Windows).

## Rules & gotchas
- Licensing (libimagequant, Fedora vips): `design.md`. Linux C-lib locale gotcha: `fedora.md`.
- `CLAUDE.md` Hard rules apply always: no shelling out to CLI tools, no GPL/nonfree deps, parsing only in sandboxed worker, never touch the source file.
- Dev boxes: Fedora 44 (`source ~/.cargo/env`), Windows 11 laptop (user `!` commands run in Git Bash). `cargo-deny`/`cargo-audit` not installed.
- User does all git commits/GitHub work; Claude drafts one-line commit messages only.
- After every user push: check CI (`gh run list`, `gh run view <id> --log-failed`) before the next step. Fedora clippy failing hides the Fedora tests (missed for steps 5-8 on 2026-11-30).
- Minimal LGPL FFmpeg: `scripts/build-ffmpeg` -> `third_party/ffmpeg/install` (picked up via `.cargo/config.toml` PKG_CONFIG_PATH + rpath; else system FFmpeg).
- Restart the test app after rebuilding (else it runs a deleted binary).
- Any `spindle` run (tests AND manual checks) must set SPINDLE_SOCKET + SPINDLE_STATE_DIR, else it uses the user's real socket/history; debug + SPINDLE_STATE_DIR also isolates config, Downloads, notifications.
- Regenerate fixtures: `scripts/make-fixtures` (needs dev FFmpeg encoders); suites read whatever is in `tests/fixtures/`.
- FFmpeg: bindings vendored in `third_party/ffmpeg/` (see README there); dev FFmpeg is GPL+nonfree, so always pick encoders by name.
- GPUs: Win = Intel Arc iGPU (QSV), Fedora = RTX 3050 Laptop (NVENC, no AV1 encode). Office COM available on Windows.

## Topics
- `PLAN.md`: the Phase 6 build plan (documents); read before starting or finishing a step.
- `windows.md`: Windows laptop setup, next-session checklist, manual checks. Read first on Windows.
- `fedora.md`: Fedora laptop setup + notes. Read first on Fedora.
- `perf.md`: Phase 1 speed measurements + bottlenecks. Read before perf work.
- `design.md`: design-doc rationale, rejected alternatives, licensing notes, open questions. Read before tech-stack/licensing decisions or going public.
- `history/`: what happened and why, one file per day; `history/SUMMARY.md` is one line per month. Search it, don't read it all (see RULES.md).
