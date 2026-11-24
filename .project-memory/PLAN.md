# Plan: Phase 3 — video encoding: OpenH264/SVT-AV1 CPU, GPU probe + encoders, pools, GIF both ways
Created 2026-11-24 · Updated 2026-11-24 · Status: approach agreed with user 2026-11-24

## Steps
- [ ] 0. Fedora pre-step (whenever on the Fedora box): rerun `scripts/build-ffmpeg` (old builds linked system GPL avfilter/swscale), full `cargo test --workspace`, check `ldd` shows only `third_party/ffmpeg/install` libs.
- [ ] 1. (2026-11-24: Windows done: FFmpeg built, all encoders enabled, cargo build + tests green; left: Fedora/CI build after push; `engines::built` lists encoders in step 2) FFmpeg build: add encoders `libopenh264 libsvtav1 gif` + `h264/hevc/av1_{nvenc,qsv,vaapi,amf}`, decoders `gif webp` (animated input), demuxers/muxers `gif webp`, filters `scale fps format split palettegen paletteuse hwupload hwdownload scale_cuda/scale_qsv/scale_vaapi null aresample`, hwaccels (cuda/d3d11va/qsv/vaapi). Deps: OpenH264 + SVT-AV1 built from source (BSD), nv-codec-headers (MIT), libvpl (MIT, both OSes), libva (MIT, Linux), AMF headers (MIT, Windows). Windows via vcpkg where available; update CI caches; regenerate MSVC binding if the header set changed. Done when both OSes build, `cargo deny` passes and `engines::built` lists the new encoders.
- [ ] 2. CPU encode pipeline in `crates/engines/src/video.rs`: probe -> decide per stream (copy / re-encode) -> decode -> filter graph -> encode -> mux. Video: OpenH264 (yuv420p, even dims, bitrate from source res). Audio: copy if the container accepts it, else AAC (MP4/MOV/M4V), Opus (WebM), MP3 (AVI) via the existing audio encoders. Progress from pts/duration, cancel checks, `.part` + rename as remux does. `done.method` = `encode (openh264)` etc. Done when every video -> MP4/MKV/MOV/AVI pair that can't remux passes `tests/conversions` on CI (no GPU).
- [ ] 3. WebM: SVT-AV1 preset 8 + Opus audio (remux still first when VP8/VP9/AV1 + Opus/Vorbis). Done when all video -> WebM pairs pass.
- [ ] 4. GIF both ways. Video -> GIF: `fps=12,scale=480:-1:flags=lanczos,split[a][b];[a]palettegen[p];[b][p]paletteuse` (one decode pass; frames buffered until palette, bounded by 480w x 12 fps x duration), warning detail when > 30 s, GIF size estimate w*h*frames*0.5. Animated GIF/WebP -> MP4/MKV/MOV/WebM: H.264 yuv420p even dims (AV1 for WebM). Still image GIF/WebP stays in the image engine. Done when GIF fixtures convert both ways and re-probe matches (dims, ~fps, duration ±0.1 s).
- [ ] 5. GPU probe: helper asks a worker to test-encode 1 frame (e.g. 256x256) per candidate encoder (nvenc/qsv/vaapi/amf x h264/hevc/av1); result cached in `<state>/gpu.json` keyed by driver/adapter id (Windows: DXGI adapter + driver version; Linux: `/sys/class/drm/*/device` ids + nvidia version), re-probe when it changes. `khepri info` shows encoders + health. Probe failures never fail jobs. Done when both laptops report the right set (Win: QSV h264/hevc/av1; Fedora: NVENC h264/hevc, no AV1).
- [ ] 6. GPU encode path: helper puts chosen encoder in job options; worker uses hw decode when possible (frames stay on GPU when filters allow), else sw decode + hwupload. HEVC target only when a GPU HEVC encoder is healthy (`targets` filters it). GPU encoder error -> retry once on CPU (OpenH264/SVT-AV1), mark encoder unhealthy until next probe. Done when encode tests pass with a GPU (manual on both laptops) and a forced-failure test (debug env var) shows the CPU retry.
- [ ] 7. Pools + scheduling: new `Pool::VideoGpu` (2-3, by vendor), `VideoCpu` 1, `Remux` 2. Worker probes first (state `probing`) and reports `needs{encode|remux}`; helper moves the job to the right pool before `running` (protocol: additive event worker->helper only). Batches: shortest video first (duration from that probe). Encode space estimate = bitrate*duration+10%, replaces the input-size guess once known. Timeouts unchanged (video 10 min + 2 min/GB). Done when `tests/helper` covers pool switching + ordering.
- [ ] 8. Tests + bench: matrix pairs in `tests/conversions` (re-probe: codec, dims even, duration ±0.1 s, audio present/absent), fixtures in `scripts/make-fixtures` (animated GIF/WebP, 10-bit, odd-dims, VFR, rotated phone clip), engine unit tests for stream decisions, bench 1080p H.264 (>= 4x realtime GPU, >= 1x CPU) in `bench/`. Done when CI green on all 3 jobs and bench numbers recorded in `perf.md`.
- [ ] 9. Close-out: manual check on both laptops (QSV, NVENC, CPU fallback, menus offer new pairs), update CLAUDE.md Current -> phase 4, archive this plan.

## Constraints and decisions
- No CLI tools, no GPL/nonfree: no x264/x265/fdk-aac; encoders picked by name (dev FFmpeg on Fedora is GPL).
- Remux always first; encode only streams the target can't hold (CLAUDE.md Video).
- CPU path before GPU (2-4 before 5-6): CI has no GPU, so the CPU path is the tested baseline everywhere.
- Pool choice: worker probes, helper re-queues (helper still never parses user files). Rejected: guessing remux vs encode from the extension.
- OpenH264: link a source build for dev/CI; shipping Cisco's prebuilt binary (patent cover) is phase 7 packaging. FFmpeg loads it by the same name.
- GPU drivers load at runtime (nvenc/amf dlopen); no driver -> encoder simply absent from the probe.
- Animated WebP input decoded by libvips (FFmpeg 8.1 webp decoder: no animation), frames fed to the encoder.
- OpenH264/SVT-AV1: vcpkg (source build) on Windows, Fedora packages (openh264 via fedora-cisco repo) on Linux.
- Start on Windows (this laptop, QSV) for steps 1-4 + 6; Fedora (NVENC) for step 0 and GPU checks.

## Open questions
- GPU pool size: 2 or 3 per vendor (decide from bench in step 8; NVENC consumer cards allow 8 sessions, QSV ~ unlimited).
- AVI target audio: MP3 (libmp3lame) assumed.
