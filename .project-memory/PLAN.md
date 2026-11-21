# Plan: Phase 1 — core + CLI (detection, images, audio, remux-only video, archives + safety)
Created 2026-11-21 · Updated 2026-11-21

## Steps
- [x] 1. Cargo workspace + licences + `deny.toml` (`Cargo.toml`, `crates/*`)
- [x] 2. `core`: protocol, detection, matrix, path rules, archive safety, unit tests (`crates/core/src/`)
- [x] 3. CLI skeleton in `crates/khepri`: `convert|extract|compress|targets|info` (clap), detection wired, `.part` + rename, mtime copy
- [x] 4. Images engine (rs-vips; ICO/BMP via `image`); EXIF orientation; 100 MP cap. Left: image->PDF (with PDF engine), HEIC decode untested (need real iPhone file)
- [x] 5. Archives engine (own libarchive FFI, callbacks) + `ExtractGuard`/`Budget`; extract + create zip/7z/tar.gz/tar.zst. Left: Mark of the Web (Windows), cancel keeps N of M, encrypted-ZIP test fixture
- [x] 6. Audio engine (rsmpeg, custom AVIOContext): probe, remux when codec fits, encode LAME/AAC/Opus/Vorbis/FLAC/WAV. Left: cover art (attached pictures) not copied; FFmpeg log -> own log
- [x] 7. Video remux-only (stream copy when target container accepts codecs, else engine_missing until phase 3). Left: chapters not copied; no MP4 faststart (custom IO); 1 GB remux 1.27 s vs ffmpeg 0.52 s (fsync + no read/write threads)
- [x] 8. `scripts/make-fixtures` + `tests/conversions/` + `tests/safety/` (malicious fixtures). Gaps: no HEIC/RAR/CAB/encrypted-ZIP/multi-sheet-XLSX fixtures (can't generate here); understated 7Z/RAR + lying-ZIP bombs only in engine tests
- [ ] 9. Free-space pre-flight estimates in `core`; CI workflow (fmt, clippy, test, audit, deny)

## Constraints and decisions
- Hard rules in `CLAUDE.md`; no worker sandbox yet (phase 4), but engines must already take Rust-opened handles.

- Ctrl+C during a CLI job doesn't delete `.part` yet (Drop doesn't run on SIGINT); handle with cancel support.
- Compress `in_bytes` counts top-level files only (engine walks folders; report could use its total).
- ZIP create deflates incompressible data not recognised by magic (random/encrypted blobs): could sample-test compressibility.

## Open questions
- (resolved 2026-11-21: 1 GB ratio floor kept)
- FFmpeg/libvips binding crates: pick by licence + maintenance at steps 4/6.
