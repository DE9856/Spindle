# Plan: Phase 1 — core + CLI (detection, images, audio, remux-only video, archives + safety)
Created 2026-11-21 · Updated 2026-11-21

## Steps
- [x] 1. Cargo workspace + licences + `deny.toml` (`Cargo.toml`, `crates/*`)
- [x] 2. `core`: protocol, detection, matrix, path rules, archive safety, unit tests (`crates/core/src/`)
- [x] 3. CLI skeleton in `crates/khepri`: `convert|extract|compress|targets|info` (clap), detection wired, `.part` + rename, mtime copy
- [x] 4. Images engine (rs-vips; ICO/BMP via `image`); EXIF orientation; 100 MP cap. Left: image->PDF (with PDF engine), HEIC decode untested (need real iPhone file)
- [ ] 5. Archives engine (libarchive via callbacks) + `ExtractGuard`/`Budget`; extract + create zip/7z/tar.gz/tar.zst
- [ ] 6. Audio engine (FFmpeg libs via AVIOContext): probe, remux when codec fits, encode LAME/AAC/Opus/Vorbis/FLAC/WAV
- [ ] 7. Video remux-only (stream copy when target container accepts codecs, else unsupported for now)
- [ ] 8. `scripts/make-fixtures` + `tests/conversions/` + `tests/safety/` (malicious fixtures)
- [ ] 9. Free-space pre-flight estimates in `core`; CI workflow (fmt, clippy, test, audit, deny)

## Constraints and decisions
- Hard rules in `CLAUDE.md`; no worker sandbox yet (phase 4), but engines must already take Rust-opened handles.

- Ctrl+C during a CLI job doesn't delete `.part` yet (Drop doesn't run on SIGINT); handle with cancel support.
- Compress `in_bytes` counts top-level files only; walk folders when the engine lands.

## Open questions
- (resolved 2026-11-21: 1 GB ratio floor kept)
- FFmpeg/libvips binding crates: pick by licence + maintenance at steps 4/6.
