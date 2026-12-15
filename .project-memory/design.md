# Design rationale (updated 2026-11-24)
Source: `docs/Spindle — Design Doc.pdf` (2026-11-20). Only what `CLAUDE.md` doesn't already say.

## Goals / non-goals (v1)
- Goals: 2 frontends 1 engine; self-contained (no "install FFmpeg first"); one Rust codebase (~90% shared); fastest path (remux > GPU > fast settings); safe by default; nothing resident (helper on demand).
- Non-goals: Win11 top-level menu, web UI, macOS, file managers other than Nautilus, full editor / multi-step recipes, local AI, PDF -> editable DOCX (deferred, not ruled out).
- Name: Spindle = Egyptian scarab god of transformation.

## Stack choices + why
- Rust: single fast binary, memory-safe parsing of untrusted files, good C bindings.
- Slint: native (not web view), same UI both OSes, small runtime; royalty-free licence needs attribution (About screen + public download page).
  - Rejected: iced (less polished widgets), gtk4-rs+libadwaita (poor on Windows), Tauri (web view).
- tokio (jobs), interprocess (named pipes / Unix sockets), notify-rust (toasts / libnotify), serde JSON, compress-tools or own FFI for libarchive, ffmpeg-next + libvips crates.
- Nautilus extension is Python only because nautilus-python is the only option.

## Licensing notes (planning, not legal advice)
- FFmpeg/libvips/libheif LGPL: ship shared libs, licence text + link to exact source; build without `--enable-gpl/--enable-nonfree`.
- x264/x265/fdk-aac not used (would force GPL / forbid distribution). HEIC output impossible without x265 -> HEIC input-only.
- OpenH264 BSD-2; H.264 patent royalties only covered if users download Cisco's prebuilt binary (matters only for public distribution).
- Tool engines (PDFium, qpdf, oxipng, checksum/notify/clipboard crates) permissive. Office/LibreOffice not shipped.
- For personal use on own two laptops none of this is restrictive; matters once installers are published.

## Decisions (2026-11-21, answers to design-doc open questions)
- Hardware: Windows laptop = Intel Arc integrated GPU -> QSV (H.264/HEVC/AV1 hw encode). Fedora laptop = RTX 3050 Laptop (Ampere) -> NVENC H.264/HEVC; NO AV1 encode, so WebM on Fedora uses SVT-AV1 CPU. Needs NVIDIA proprietary driver (RPM Fusion akmod-nvidia) for NVENC.
- Office: MS Office is on the Windows laptop -> Office COM is the Windows Office engine (LibreOffice only as fallback).
- Release: public. So licensing matters now: LGPL shared libs + source links, Slint attribution on download page, OpenH264 via Cisco's prebuilt binary download for patent cover, `cargo deny` licence gate from day 1.
- Own-code licence: dual `MIT OR Apache-2.0` (Rust ecosystem norm; MIT-compatible for users, Apache adds an explicit patent grant, useful for a public codec-heavy tool). GPLv3 rejected: no benefit, Slint royalty-free licence already permits it.

## Open questions (still unresolved)
- Most-used conversions? They go first in submenus and get tested first.
- Confirm GitHub org/repo name and a domain are free.

## Stretch goals
- Local AI (whisper.cpp subtitles, bg removal, upscale, OCR); AppContainer for Windows workers; Win11 top-level menu via signed IExplorerCommand package.

## Release checklist (moved from MEMORY.md 2026-11-24)
- Own code `MIT OR Apache-2.0`: set `license` in every crate, add LICENSE-MIT + LICENSE-APACHE.
- Before making the repo public: add `.project-memory/` to `.gitignore` and `git rm -r --cached` it.
- Minor open items (moved from MEMORY.md 2026-11-24): idle RSS 31 MB vs 30 target; real `.heic` fixture; repo name; rare `.part` leak in cancel tests under load; Defender exclusion for `.spindle-target`?
- Read `docs/*.pdf` with `pdftotext -layout` (moved from MEMORY.md 2026-11-24).
- Open (2026-11-24): AVI target loses phone rotation (no flag in AVI); bake it in with a transpose re-encode? Rare; deferred.
- AVI encodes use no B-frames (AVI has no pts; reorder delay became empty audio chunks + longer length with NVENC). (2026-11-24)
- Open (2026-11-24): NVENC ~0.25 s CUDA start-up per job: CPU may beat GPU for clips of a few seconds; consider a duration threshold. Deferred.
- GPU pool = 2 (QSV and NVENC both measured; 3rd job adds 2-3%). (2026-11-24)

- libimagequant is GPLv3: use an MIT quantizer for lossy PNG. Fedora's libvips links it (GIF save): AppImage vips must avoid it; Windows vips 8.18.7 uses the BSD-2 v2.4.1 fork (OK).
