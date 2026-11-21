# Project memory
Shared memory for this folder. Before editing anything in `.project-memory/`, read `.project-memory/RULES.md`.
Asked about the project's past? If the answer isn't below or in a topic file, search `.project-memory/history/` for the key words before saying it isn't recorded.

## Overview
Khepri: local, self-contained file converter + archive tool (replaces CloudConvert). Rust workspace, one binary `khepri` (CLI | `--helper` | `--worker`), Slint app, right-click menus for Explorer + GNOME Files. Targets Windows 11 + Fedora.
Spec: `CLAUDE.md` (working summary, authoritative for day-to-day) + `docs/Khepri — Design Doc.pdf` (full design, 35 pp, dated 2026-11-20; online copy linked in `CLAUDE.md`).
Status: design only, no code yet. Git repo (local, private); `.project-memory/` is committed now and goes into `.gitignore` before the repo is made public.

## Current work
- Goal: start Phase 1: core + CLI (detection, images, audio, remux-only video, archives + safety).
- Plan: none yet (phases 1-11 listed in `CLAUDE.md`).
- Done: design doc + `CLAUDE.md` written; memory initialised; open questions on GPU/Office/release/licence answered; git repo created, memory committed (73de839) (2026-11-21).
- In progress: nothing.
- Next:
  1. Create Cargo workspace with crates from `CLAUDE.md` Layout (`crates/core` first).
  2. In `core`: job model + serde protocol types, magic-byte detection, target matrix, path normalization, archive safety checks, with unit tests.
  3. CLI `khepri convert/extract/compress` wired to engines (libvips, FFmpeg libs, libarchive).
- Blockers / open questions: most-used conversions; GitHub repo name + domain (see `design.md`).
- Updated: 2026-11-21 by Claude.

## Rules & gotchas
- `CLAUDE.md` Hard rules apply always: no shelling out to CLI tools, no GPL/nonfree deps, parsing only in sandboxed worker, never touch the source file.
- Dev happens on Fedora; this folder is currently on Windows under OneDrive (`C:\Users\...\OneDrive\Desktop\Khepri`): watch for OneDrive sync locking `target/`.
- No PDF renderer on this Windows box for the Read tool; use `pdftotext -layout` (mingw64) to read `docs/*.pdf`.
- libimagequant is GPLv3: use an MIT quantizer for lossy PNG.
- Public release, own code `MIT OR Apache-2.0`: set `license` in every crate, add LICENSE-MIT + LICENSE-APACHE.
- GPUs: Win = Intel Arc iGPU (QSV), Fedora = RTX 3050 Laptop (NVENC, no AV1 encode). Office COM available on Windows.
- Before making the repo public: add `.project-memory/` to `.gitignore` and `git rm -r --cached` it.

## Topics
- `design.md`: design-doc rationale, rejected alternatives, licensing notes, open questions. Read before tech-stack/licensing decisions.
- `history/`: what happened and why, one file per day; `history/SUMMARY.md` is one line per month. Search it, don't read it all (see RULES.md).
