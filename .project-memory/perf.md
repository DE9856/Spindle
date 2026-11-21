# Performance review of Phase 1 (2026-11-21)
Measured on the Fedora laptop (16 threads, on battery, `powersave`), release build. Options offered to user; none applied yet.

## Startup (every CLI run, incl. menu `khepri targets`)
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
- Remux 1 GB: khepri 1.27 s (0.71 s without fsync) vs ffmpeg -c copy 0.40-0.52 s (ffmpeg overlaps demux/mux threads).

## After the perf pass (2026-11-21, options 1A 2A 3A 4A 5A 6A 7A applied; 4B scripted, not built yet)
- Startup 90 -> 70 ms, 291 -> 266 libs (libavfilter gone). `targets --dump` 70 ms.
- 12 MP photo -> WebP 0.96 -> 0.60 s. 16 noisy photos: -j1 25.6 s/421 MB -> 16.0 s/224 MB; default -j 1.89 s (peak 1.85 GB -> default jobs now capped at MemAvailable/512 MB).
- 5-min AAC 3.75 -> 1.83 s; 4 files in parallel 1.94 s.
- Random 153 MB: zip 2.62 -> 0.42 s, 7z 47.7 -> 0.48 s. Mixed 191 MB (42% random) 7z 24.5 -> ~11 s (LZMA2 level 1; libarchive can't store single files in a 7z).
- 1 GB remux: 1.21 -> 1.27 s cold-cache (read-ahead saves 0.04-0.15 s cold; no gain warm). Rest is the user-chosen fsync (~0.5 s/GB).
- Minimal LGPL FFmpeg (4B, `scripts/build-ffmpeg`): startup 70 -> 20 ms, RSS 52 -> 28 MB, 266 -> 118 libs (rest is Fedora's libvips: FITS, HDF5, OpenEXR, curl, X11...). AAC 1.66 s, Vorbis 2.32 s, remux 1.2 s (same or faster).
- Next startup lever: minimal libvips for packaging. Menu target (<100 ms) already met.
