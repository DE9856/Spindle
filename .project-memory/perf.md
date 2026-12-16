# Performance (updated 2026-11-26)
Benches: `cargo test --release -p spindle --test perf -- --ignored --nocapture phase2|phase3|phase4`. Laptop on battery (`powersave`): warm up first.

## Targets status (CLAUDE.md "Performance targets"; release builds)
| Target | Fedora (2026-11-24) | Windows | Status |
|---|---|---|---|
| Menu < 100 ms | startup 20 ms, menu build 0.1 ms warm / 26 ms cache rebuild | - | met |
| Queued < 50 warm / < 300 cold | 26.5 / 64.3 ms | debug: 75 / 177-255 ms | met |
| First progress < 1 s | 24.7 ms | - | met |
| 2 GB remux <= 1.2x file copy | 1 GB: 1.27 s vs ffmpeg 0.52 s (fsync ~0.5 s/GB) | - | open (fsync is a user choice) |
| 1080p H.264 >= 4x GPU, >= 1x CPU | NVENC 11.55x, OpenH264 7.92x | QSV 8.8x, OpenH264 1.58x | met |
| 12 MP JPEG -> WebP < 1 s | 0.60 s | - | met |
| 100 photos < 20 s on 8 cores | 100 noisy 12 MP JPEG->WebP, sandboxed: 16.1 s release (2026-11-26, battery) | - | met |
| 1 GB ZIP extract <= 1.5x 7-Zip | 0.24 vs 0.68 s (382 MB) | - | met |
| DOCX -> PDF < 1.5 s warm / < 6 s cold | - | debug: warm 0.4-0.5 s; cold 5.7 s (disk cached), 15.4 s first after a while | warm met; cold met only with Office in the disk cache |
| Idle helper < 30 MB | RSS 32.5 MB, PSS 16.7 MB (126 libs, Fedora libvips) | - | PSS met; RSS open (minimal libvips in packaging) |

## Phase 1 review (2026-11-21)
Measured on the Fedora laptop (16 threads, on battery, `powersave`), release build. Options below were offered; 1A-7A applied (see "After the perf pass").

## Startup (every CLI run, incl. menu `spindle targets`)
- 90 ms, 59 MB RSS for `--version`; 291 shared libs. Plain Rust binary: ~0 ms, 2 MB.
- dlopen cost: libavfilter 68 ms (267 libs), libavformat 47 ms (231), libvips 16 ms, libavcodec 13 ms, libarchive 1 ms.
- System FFmpeg is fat (network protocols, Vulkan, every codec). libavfilter only used for audio `aformat`.

## Images (12 MP photo)
- WebP effort 3: 936 ms / 1022 KB; effort 2: 457 ms / 1043 KB (+2%); effort 1: 328 ms (+8%).
- AVIF effort 3: 353 ms; effort 2: 283 ms (+4% size); effort 4: 1367 ms.
- PNG compression 1/2/6 all ~550-600 ms (time is filtering, not deflate). JPEG q90: 80 ms.
- Batch: CLI is sequential. 16 photos: 25.6 s sequential vs 4.0 s with 8 processes (6.4x). libwebp encodes single-threaded.
- Sequential batch RSS grows 271 -> 421 MB over 16 (allocator fragmentation; per-job worker ends it).

## Audio (5-min stereo WAV, ffmpeg CLI yardstick)
- AAC twoloop 3.75 s vs `aac_coder=fast` 1.81 s (same size).
- LAME V2 1.86 s vs compression_level 7: 1.18 s. Opus cl10 1.87 s vs cl5 1.23 s. Vorbis q5 2.82 s (no knob). FLAC 0.34 s.

## Archives (create)
- 229 MB logs: zip 0.52 s, tar.zst 0.23 s, 7z 1.38 s.
- 153 MB random (no magic -> not marked compressed): zip 2.62 s, tar.zst 0.42 s, **7z 47.7 s** (LZMA2 solid on incompressible).
- zstd `threads=0`: no gain (0.28 vs 0.23 s). Extraction already beats 7-Zip (0.24 vs 0.68 s / 382 MB).

## Disk flush
- 1 GB random write: 107 ms; + fsync at end 550 ms; progressive `sync_file_range` every 16 MB: 410 ms total.
- btrfs here mounts `compress=zstd:1`: constant-byte benchmarks lie; use random data.
- Remux 1 GB: spindle 1.27 s (0.71 s without fsync) vs ffmpeg -c copy 0.40-0.52 s (ffmpeg overlaps demux/mux threads).

## After the perf pass (2026-11-21, options 1A 2A 3A 4A 5A 6A 7A applied; 4B scripted, not built yet)
- Startup 90 -> 70 ms, 291 -> 266 libs (libavfilter gone). `targets --dump` 70 ms.
- 12 MP photo -> WebP 0.96 -> 0.60 s. 16 noisy photos: -j1 25.6 s/421 MB -> 16.0 s/224 MB; default -j 1.89 s (peak 1.85 GB -> default jobs now capped at MemAvailable/512 MB).
- 5-min AAC 3.75 -> 1.83 s; 4 files in parallel 1.94 s.
- Random 153 MB: zip 2.62 -> 0.42 s, 7z 47.7 -> 0.48 s. Mixed 191 MB (42% random) 7z 24.5 -> ~11 s (LZMA2 level 1; libarchive can't store single files in a 7z).
- 1 GB remux: 1.21 -> 1.27 s cold-cache (read-ahead saves 0.04-0.15 s cold; no gain warm). Rest is the user-chosen fsync (~0.5 s/GB).
- Minimal LGPL FFmpeg (4B, `scripts/build-ffmpeg`): startup 70 -> 20 ms, RSS 52 -> 28 MB, 266 -> 118 libs (rest is Fedora's libvips: FITS, HDF5, OpenEXR, curl, X11...). AAC 1.66 s, Vorbis 2.32 s, remux 1.2 s (same or faster).
- Next startup lever: minimal libvips for packaging. Menu target (<100 ms) already met.

## Phase 3 video encode (2026-11-24, Windows laptop, Intel Arc iGPU, 18 threads, release)
Bench: `cargo test --release -p spindle --test perf -- --ignored --nocapture phase3` (30 s 1080p30 H.264 source, synthetic detail ~8 Mbps, `reencode` -> MP4 via `spindle --worker`).
- CPU OpenH264: 0.37x realtime with FFmpeg defaults (1 slice = 1 thread) -> 1.12x (10 s clip) / 1.58x (30 s) with `slices` = threads (min 4 MB rows each). Target >= 1x met.
- GPU h264_qsv: 8.8x (30 s clip; 10 s clip only 3.4-4.1x: ~1.5-2 s fixed start-up per job = worker + QSV/D3D11 init). Target >= 4x met.
- GPU parallel (pool size): 1 = 7.4x, 2 = 10.6x total, 3 = 11.0x total -> QSV pool stays 2 (3rd adds 3%). NVENC: see Fedora section.
- Threaded swscale tried: no gain for 1 job (4.04 -> 4.15x), 3 parallel collapsed 10.8 -> 5.3x (oversubscription): reverted. Bottleneck is per-job start-up, not conversion.
- Hardware decode not needed for the targets (decision in `history/plan-2026-11-24-phase3.md` step 6); revisit only if NVENC misses.

## Phase 3 video encode, Fedora (2026-11-24, RTX 3050 Laptop, 16 threads, release, same bench)
- CPU OpenH264: 7.92x realtime (30 s 1080p; Windows 1.58x). GPU h264_nvenc: 11.55x. Targets met; no hw decode needed.
- GPU parallel: 1 = 12.1x, 2 = 12.9x, 3 = 13.1x total (one NVENC engine on this chip) -> pool stays 2.
- NVENC fixed start-up ~0.25 s/job (CUDA init): 2 s fixtures 246-317 ms vs OpenH264 28 ms; GPU matrix 42 s vs 7.6 s CPU. Open: CPU for very short clips?
- `scripts/build-ffmpeg`: 1 min 55 s (16 threads).
- Phase 2 targets rerun after Phase 3: cold 64 ms, warm 26.5 ms, first progress 25 ms; idle helper RSS 31 -> 32.5 MB, PSS 14 -> 16.7 MB, libs 118 -> 126 (OpenH264/SVT-AV1/dav1d/libvpl/libva).

## Phase 4 sandbox (2026-11-26, Fedora, battery, `powersave`)
- `phase4_sandboxed_photo_batch`: 100 x 12 MP noisy JPEG -> WebP via helper, release sandboxed 16.09 s (16 threads).
- Debug on/off (`SPINDLE_SANDBOX_FORCE_MISSING=all`, debug-only): on 15.80 / 16.49 / 14.43 s vs off 14.31 / 14.46 / 14.35 s. 0-14%, noisy (sandboxed run always first). Rerun on AC.
- Per worker: Landlock+seccomp setup within noise (40 small jobs ~70-100 ms each either way); `--sandbox-check` 88 ms; cold enqueue incl. systemd scope 0.14 s debug.


## Phase 5 step 6: quality presets (2026-11-30, Windows laptop, Arc iGPU, 18 threads, release, on AC)
Bench: `cargo test --release -p spindle --test perf -- --ignored --nocapture phase6` (`SPINDLE_BENCH_ONLY=avif,zst` filters cases). Through `spindle --worker`, sandboxed (own Spec: inputs, `.part`, scratch `TMPDIR`). Inputs: 12 MP grainy photo (fixture upscaled + noise), 5 min synthetic stereo WAV, 10 s synthetic 1080p30, 8 x 10 MB log-like text.
Final values (user-approved 2026-11-30), time / size:
| Case | Fast | Balanced | Smallest |
|---|---|---|---|
| PNG -> JPG (q90; +optimize; +optimize+trellis) | 0.65 s / 1.70 MB | 0.73 s / 1.47 MB | 2.29 s / 1.23 MB |
| JPG -> PNG (compression 2/6/9) | 1.15 s / 13.49 MB | 1.32 s / 11.73 MB | 2.12 s / 10.28 MB |
| JPG -> WebP (q85, effort 2/4/6) | 1.08 s / 0.28 MB | 2.52 s / 0.27 MB | 3.58 s / 0.25 MB |
| JPG -> AVIF (effort 3/4/5) | 1.21 s / 114.4 KB | 3.66 s / 76.2 KB | 4.65 s / 75.9 KB |
| WAV -> FLAC (level 5/5/8) | 2.04 s / 22.55 MB | 1.99 s / 22.55 MB | 3.72 s / 22.14 MB |
| 1080p -> WebM SVT-AV1 (preset 8/6/4, crf 35) | 16.66 s / 35.88 MB | 26.27 s / 34.62 MB | 48.21 s / 32.08 MB |
| 1080p -> MP4 h264_qsv (medium/slow/veryslow) | 3.77 s / 6.10 MB | 3.69 s / 6.10 MB | 3.74 s / 6.08 MB |
| logs -> ZIP (deflate 5/6/9) | 4.63 s / 21.40 MB | 7.24 s / 20.77 MB | 13.92 s / 20.32 MB |
| logs -> 7z (LZMA2 3/5/9) | 92.11 s / 19.44 MB | 160.06 s / 16.28 MB | 224.90 s / 15.60 MB |
| logs -> tar.zst (3/9/19, threads from 10) | 1.62 s / 20.49 MB | 6.30 s / 18.95 MB | 81.47 s / 15.81 MB |
- Rejected: JPEG q85+trellis for Smallest (0.63 MB, -63%, but softer: user wants presets to keep visual quality). AVIF effort 6 (7.87 s / 75.9 KB) and 7 (15.9 s / 77.1 KB, bigger than 5). zstd 19 single-threaded 180 s (threads: 81 s); zstd 15 threaded 15.1 s / 17.75 MB (user chose 19).
- GPU presets in bitrate mode don't change size or time (QSV): they buy visual quality at the same size, for free. NVENC to measure on Fedora.
- Open (not presets): 7z is slow even on Fast: 80 MB of log text 92 s (0.9 MB/s; phase 1's 229 MB of repetitive logs took 1.4 s). libarchive's 7zip writer is single-threaded LZMA2. Look at it before release (phase 7 bench).
- SVT-AV1 preset 8 = 0.6x realtime on this synthetic, noisy clip (CPU only; GPU AV1 on Arc is the fast path).

## Phase 5 step 6 on Fedora (2026-12-09, RTX 3050 Laptop, driver 620.73, release, on AC)
Same bench, same values. Worker sandboxed like a helper job (bench now passes a scratch dir as `TMPDIR`: Landlock refused libarchive's 7z temp file in `/tmp`).
| Case | Fast | Balanced | Smallest |
|---|---|---|---|
| PNG -> JPG | 0.21 s / 1.70 MB | 0.24 s / 1.47 MB | 0.26 s / 1.47 MB |
| JPG -> PNG | 0.32 s / 13.31 MB | 0.42 s / 11.69 MB | 0.59 s / 10.27 MB |
| JPG -> WebP | 0.33 s / 281.8 KB | 0.77 s / 275.8 KB | 1.06 s / 254.3 KB |
| JPG -> AVIF | 0.44 s / 114.2 KB | 1.11 s / 75.7 KB | 1.32 s / 75.7 KB |
| WAV -> FLAC | 0.39 s / 22.55 MB | 0.36 s / 22.55 MB | 0.73 s / 22.14 MB |
| 1080p -> WebM SVT-AV1 | 4.33 s / 35.85 MB | 7.22 s / 34.46 MB | 17.52 s / 31.77 MB |
| 1080p -> MP4 h264_nvenc (p4/p5/p7) | 1.32 s / 6.58 MB | 1.46 s / 6.58 MB | 2.15 s / 6.63 MB |
| logs -> ZIP | 0.86 s / 20.78 MB | 1.43 s / 20.17 MB | 1.59 s / 21.05 MB |
| logs -> 7z | 13.23 s / 19.44 MB | 30.24 s / 16.28 MB | 45.11 s / 15.60 MB |
| logs -> tar.zst | 0.40 s / 20.49 MB | 1.47 s / 18.95 MB | 21.16 s / 15.81 MB |
- JPEG Smallest = Balanced: Fedora's libvips/libjpeg-turbo ignores trellis (Windows: 1.23 MB).
- ZIP Smallest bigger than Balanced: Fedora zlib is zlib-ng 2.3.3 (`zlib-ng-compat`); its level 9 loses to 6 on log text (Python zlib check: 5/6/9 = 2.59/2.47/2.51 MB). Level 5 also smaller than stock zlib's. Decided (user 2026-12-09): Smallest deflate capped at 6 when libarchive reports zlib-ng (`quality::deflate_level`); rerun: Smallest 1.42 s / 20.17 MB.
- NVENC presets: size fixed by bitrate (as QSV); p7 costs +0.8 s for 10 s of 1080p.
- 7z 7x faster than on Windows (13 s vs 92 s, same sizes): Fedora libarchive vs vcpkg build; check the Windows build before release.

## Windows start-up (release, 2026-12-15, step 10)
- Idle helper 18.9 MB working set / 12.1 MB private (target <30 MB met).
- Every `spindle.exe` start costs ~145 ms (`--help`, `status`, `targets --dump` alike) vs ~25 ms for a bare process: ~115 ms loading ~100 DLLs (vips/glib, FFmpeg, libarchive...), maybe also Defender. Menu click = spindlew + spindle ~250 ms. Menus themselves are static registry entries (no start-up cost to show).
- Fixed same day: `/DELAYLOAD` for engine DLLs (libarchive, vips/glib/gobject, 7 FFmpeg) + Slint's system DLLs (opengl32, dwrite, uiautomationcore, dwmapi, uxtheme, imm32) in `crates/spindle/build.rs`. Engines only: ~100 ms (idle helper 100 -> 33 modules); + UI DLLs: `--help` / `targets --dump` / warm `status` 30-40 ms (target <100 met). No data imports (link would fail LNK1194).
- Found while checking: 274 MB log text -> 7z Smallest hits the archive timeout (2 min + 1 min/GB) on Windows; Fast 12 s. Same root cause as the 7x slower Windows 7z above.

## Phase 6 step 3: Typst PDF (Windows release, 2026-12-15)
- spindle.exe 23.7 MB -> 65.4 MB (Typst + its data; bundled Noto fonts 2.9 MB). `--help` still ~40 ms (delay-load unaffected).
- notes.md 1 page 27 ms · long.txt 4 pages 52 ms · report.md (image + emoji: system font scan) 157 ms · long-table.md 58 pages 1.27 s (debug build: 16.8 s). Target 10-page MD < 1 s: met.

## Phase 6 step 6: Office COM (Windows debug build, 2026-12-16, Office 16 C2R)
- Cold Word = host start + Word start ~4.2 s (DOCX -> ODT); first PDF export adds ~1.3 s (PDF exporter loads once); warm DOCX/ODT/RTF -> PDF 0.4-0.5 s, between formats 0.2-0.35 s.
- Fully cold (first Office run in a while): DOCX -> PDF 15.4 s, XLSX -> PDF 7.9 s; PPTX -> PDF 1.9 s (PowerPoint was recent).
- Excel's first PDF of workbook.xlsx is 4.1 MB (Excel embeds fonts); fine, not ours to shrink.

## Phase 6 step 4: built-in documents (Windows release, 2026-12-16, `perf phase6_builtin_documents`)
- CSV 100k rows (5.0 MB) -> XLSX: 1155 ms, 3.0 MB. 10-section MD -> PDF (Typst, 8 pages): 270 ms (target < 1 s: met). Median of 3, worker at Medium (bench doesn't label its `.part`).
