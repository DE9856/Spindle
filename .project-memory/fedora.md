# Fedora laptop (updated 2026-11-24)
RTX 3050 Laptop (NVENC H.264/HEVC, no AV1 encode), Fedora 44, 16 threads. Always `source ~/.cargo/env` first.

## Phase 3 runbook (picks up after 1efccb4, written on Windows). Steps 1-8 done 2026-11-24; results in `perf.md` + history.
1. `git pull`; `sudo dnf install libdav1d-devel` (new: AV1 software decode). Also needed (already there unless reinstalled): vips-devel libarchive-devel nasm lame-devel opus-devel libvorbis-devel openh264-devel svt-av1-devel libvpl-devel libva-devel nautilus-python.
2. Step 0: `scripts/build-ffmpeg` (rebuilds from scratch; `JOBS=8 scripts/build-ffmpeg` if memory is short). It fails loudly if libdav1d or any encoder didn't enable. Takes ~2 min here (1 min 55 s, 16 threads, 2026-11-24).
3. `ldd target/debug/khepri | grep -E 'av|sw'`: every FFmpeg lib must resolve to `third_party/ffmpeg/install/lib` (never `/usr/lib64`, which is RPM Fusion GPL).
4. `cargo test --workspace`, clippy, fmt (commands in MEMORY Overview). Tests here run with the GPU on (helper probes NVENC once per test helper).
5. `scripts/make-fixtures` (uses the system RPM Fusion FFmpeg, needs libx265 + libvpx there). New in `tests/fixtures/video/`: `av1.mkv`, `hevc-10bit.mp4`, `rotated.mov` (-90), `odd-dims.webm` (161x121), `vfr.mkv`. Check each < 1 MB, then commit `tests/fixtures/` (whole dir regenerates; check `git diff --stat` that only expected files changed).
6. `cargo test -p khepri --test conversions` with the new fixtures. Never run before, so expect findings; likely ones:
   - rotation lost in MKV/WebM copy (matroska muxer may not write the display matrix) -> matrix says `video ... rotation`; decide: accept (exempt like AVI) or fix.
   - `odd-dims.webm` -> encode targets: check even dims (161x121 -> 160x120).
   - `vfr.mkv` duration ±0.1 s; `hevc-10bit.mp4` -> OpenH264 needs 8-bit (swscale converts; check colours/size only).
7. GPU: `KHEPRI_STATE_DIR=/tmp/kst KHEPRI_SOCKET=/tmp/kst/sock target/debug/khepri info` -> expect h264_nvenc + hevc_nvenc ok, av1_nvenc unavailable; vaapi entries unavailable (no VAAPI on NVIDIA) unless nvidia-vaapi-driver.
   Convert (same env vars) `clip.webm` -> mov: expect `video: h264_nvenc` in the method; `clip.mp4` -> webm: expect `libsvtav1` (no AV1 on this GPU).
8. Bench: `cargo test --release -p khepri --test perf -- --ignored --nocapture phase3`; record in `perf.md` next to the Windows numbers; check pool size 2 still right for NVENC (consumer limit 8 sessions).
9. Then PLAN step 9 (close-out, both laptops) -> CLAUDE.md Current = phase 4, archive PLAN.md.

## Gotchas
- Any manual `khepri` run: set KHEPRI_SOCKET + KHEPRI_STATE_DIR (else the real helper/history).
- Fixtures generator wipes and rewrites all of `tests/fixtures/` (deterministic except encoders' versions): unrelated binary diffs are possible after a Fedora FFmpeg update.
- Dev FFmpeg (RPM Fusion) is GPL+nonfree: only `scripts/make-fixtures` may use it; encoders picked by name.
