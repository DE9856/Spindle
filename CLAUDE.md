# Spindle

Local, self-contained file converter + archive tool. Rust. Targets Windows 11 + Fedora (GNOME).
Frontends: right-click menu (Explorer, GNOME Files), Slint desktop app, CLI. Replaces web converters (CloudConvert).
Full design doc: https://claude.ai/artifact/EJcFQbDtzJU76ntWJKVeKC — this file is the working summary.

## Hard rules
- Never shell out to CLI tools (ffmpeg, 7z, unrar, soffice...). Engines are linked libraries. Only exception: MS Office COM / LibreOffice, used only if already installed.
- No GPL/nonfree deps in the shipped binary: no x264, x265, fdk-aac, `--enable-gpl`, `--enable-nonfree`. LGPL libs ship as shared libs.
- All parsing of user files happens in a sandboxed worker process (`spindle --worker`), never in helper/app/menu.
- Never overwrite or delete the source. Write `<out>.part`, fsync, rename on success (no-replace), fsync the folder.
- Keep every extracted file (no content filtering). Enforce archive safety rules below.
- `core` crate has zero OS-specific code. OS code only in `platform/{windows,linux}.rs` behind one trait.

## Layout
```
crates/core      job model, magic-byte detection, target matrix, safety checks, reports
crates/engines   adapters: FFmpeg libs, libvips, libarchive, PDFium, qpdf, image crate, oxipng, Typst, calamine/rust_xlsxwriter, pulldown-cmark, Office
crates/helper    queue, per-category pools, GPU probe, worker supervision, IPC server
crates/platform  trait: register_menu, ipc_listen, sandbox_worker, notify, detect_office
crates/app       Slint UI
crates/spindle   single binary: CLI | launcher | --helper | --worker
integrations/nautilus/spindle_menu.py   GNOME Files ext (nautilus-python), no logic: reads cached `spindle targets --dump`, calls `spindle enqueue`
packaging/{windows,fedora}             WiX MSI; RPM + AppImage
```

## Runtime model
- Frontend -> helper over IPC (`interprocess`): Windows `\\.\pipe\spindle-<user>`, Linux `$XDG_RUNTIME_DIR/spindle.sock`. JSON (serde) messages. Helper refuses connections from its own workers or their descendants (peer PID vs registered worker PIDs, parent chain, Linux worker cgroup): Landlock blocks the socket only from ABI 9.
- Helper: one per session, started on demand by any frontend, exits after 5 min idle (configurable), stays alive while app open. Emits progress events.
- Worker: one job per process (`spindle --worker`, sandboxed: see Worker sandbox). Crash = one failed job; helper retries once. CLI convert/extract/compress also go through the helper. Stop request = helper closes the worker's stdin (all OSes; `SPINDLE_STOP_ON_EOF`) + SIGTERM on Unix; kill after grace.
- Menu requests (`hello` menu) for the same action within 1 s share one batch/notification; menu compress requests for the same target+folder are gathered 400 ms into one archive (Explorer runs one process per selected file).
- Pools: images/audio = 1 per core; video GPU = 2 (measured QSV + NVENC); video CPU = 1; remux = 2; archives = 2; docs = 1 per warm Office instance. FIFO; shortest video first when batched.

## Protocol (types in `core`, serde)
NDJSON over IPC; first msg `hello{proto:1, client:menu|app|cli}`.
- In: `enqueue{jobs[{op:convert|extract|compress|tool, inputs[], target, options{}, tool?, params?}]}` · `cancel{job_id|all}` · `subscribe` · `targets{mime|path}` · `status` · `clear_history` (app History; helper stays the only DB writer) · `reload_settings` (app saved settings.json; new jobs use it, no restart) · `app_focus{focused}` (app jobs don't notify while its window has focus; cleared on disconnect)
- Out: `accepted{job_ids[]}` · `progress{job_id,state,percent,speed,eta_s}` · `done{job_id,output,duration_ms,in_bytes,out_bytes,method,gpu_failed?}` · `failed{job_id,code,message,detail}` · `password_needed{job_id,input}` · `history_cleared{count}` · `settings_reloaded{problem?}` · `error{message,tag?,reason?}` (`reason: too_many_files` -> app confirms, resends with `options.many_files`, app only, max 10,000)
- States: queued > probing > running > finalizing > done|failed|cancelled. IDs: ULID. History: SQLite (`rusqlite` bundled).
- Codes: unsupported_format corrupt_file no_stream engine_missing safety_refused password_required out_of_space timeout worker_crash cancelled io_error path_error (each -> one fixed user sentence).
- Worker: job JSON on stdin, same progress/done/failed lines on stdout, exit 0 = ok. Helper reserves the output name and creates an empty `.part` file / staging folder (`options.output`); worker writes only there, `done.output` points into it (staging, or the one item to hoist), helper commits (fsync, no-replace rename, mtime) or deletes it (`helper::output`). Other exit or 60 s silence = worker_crash. Video->video jobs are probed first (`options.probe_only` -> one `needs{job_id,encode,duration_s,out_bytes}` line); helper then queues them in VideoGpu/VideoCpu/Remux, shortest first (probe failure -> Remux, unprobed).

## Failure handling
- Outcome is always full output or nothing. Cancel running job: stop, kill after 3 s, delete `.part` + scratch. Cancelled extraction keeps fully written files, deletes partial one, History says "N of M".
- GPU encoder error -> retry once on CPU fallback, mark encoder unhealthy until next probe (helper picks `options.gpu_encoder` from the cached probe, `<state>/gpu.json`; `done.gpu_failed` names a failed one). Worker crash/hang -> retry once, then worker_crash.
- Timeouts: video 10 min + 2 min/GB; archives (extract/compress) 2 min + 1 min/GB; others 2 min. Helper crash -> running jobs marked failed, no auto-retry.
- Helper startup deletes leftover `.part`/scratch tracked in history DB. One failed file never stops a batch.

## Paths + disk
- Rust opens every file; engines use handles/IO callbacks (FFmpeg AVIOContext, libvips custom source/target, libarchive callbacks). Fixes long/Unicode paths and suits sandbox.
- Paths stay `OsString` end to end, never lossy. Windows manifest `longPathAware`. Reserved names/trailing dot/space -> safe rename (`CON_.mp4`). Collision check case-insensitive on Windows.
- Network paths OK: scratch local, output next to source, disk-limited pool. Hide GNOME menu for non-local URIs (MTP/sftp). OneDrive online-only: show "downloading".
- Unwritable source folder -> output to `Downloads/Spindle/`, say so in notification. Setting `output`: next to source (default) | always `Downloads/Spindle/` | a chosen folder (folder jobs' `Name (FMT)/` goes there too; no "unwritable" note then).
- Pre-flight free-space check (target + scratch) with estimate: archive = declared size; remux = input; encode = bitrate*duration+10%; GIF = w*h*frames*0.5; small files = 3x input; compress = sum of inputs. Keep 1 GB margin. Reserve per job in batches.

## Folders
Folder menu: Compress to (one archive) + Convert contents > All images/videos/audio to. Top level only unless recursive setting on. Output to sibling `Name (FMT)/` mirroring structure (new folder each time; empty ones removed at the end). Skip already-target, hidden, unsupported (by name; the worker still checks content). >500 files -> refused with a notification (menu/CLI); the app asks, then sends `options.many_files`. Helper expands folders (`convert` + `options.contents`), listing names only. Windows: `HKCU\Software\Classes\Directory\shell\Spindle` (static, shows all three).

## CLI
`spindle convert <files> --to <fmt> [--contents image|video|audio [--recursive]] [--quality fast|balanced|smallest]` · `spindle extract <archive> [--to dir] [--folder] [--password]` · `spindle compress <paths> --to zip|7z|tar.gz|tar.zst [--quality ..]` (all through the helper; `--no-wait` returns once queued; Ctrl+C cancels own jobs, exit 130)
`spindle enqueue --to <fmt> [--contents ..]|--extract [--folder]|--compress <kind> <paths>` (menus; hello as `menu`, so the helper notifies; errors become a notification) · `spindle status` · `spindle cancel <id>|--all` · `spindle history` · `spindle targets --mime <type>|--dump` · `spindle info` (no files: GPU encoders + worker sandbox layers, checked live via hidden `--sandbox-check`; `--json` = `{gpu, sandbox}`) · `spindle settings` · `spindle menu install|uninstall` · `--helper [--socket PATH]` · `--worker`

## Conversion matrix
- Images (libvips; ICO/BMP via `image`): in PNG JPG WebP BMP GIF TIFF ICO HEIC AVIF SVG -> out PNG JPG WebP AVIF TIFF GIF BMP ICO PDF. HEIC input-only. Apply EXIF orientation. Refuse >100 MP unless allowed.
  Fast defaults: PNG compression 2, JPG q90, WebP q85 effort 2, AVIF effort 3.
- Quality presets Fast (default) / Balanced / Smallest: `options.quality` per job (app dropdown, CLI `--quality`), else setting `quality` (menus). One table `engines::quality` (image effort, SVT/GPU preset, FLAC level, deflate/LZMA2/zstd); presets trade time for size at the same visual quality, bitrates never change. Values: `.project-memory/perf.md`.
- Audio (FFmpeg libs): in MP3 WAV FLAC OGG M4A AAC OPUS WMA AIFF -> out MP3(LAME VBR q2) M4A(AAC 192k, fast coder) OPUS(128k) OGG(vorbis q5) FLAC WAV. Copy metadata. Remux when codec already fits.
- Video (FFmpeg libs): in MP4 MKV MOV AVI WebM WMV FLV M4V TS 3GP + animated GIF/WebP -> out MP4 MKV MOV WebM AVI GIF + audio formats.
  ALWAYS probe first; remux (stream copy) if target container accepts codecs. Else encode H.264 on GPU, fallback OpenH264. WebM -> AV1 (GPU else SVT-AV1 preset 8). HEVC only if GPU encoder exists.
  GIF: scale 480w, 12 fps, palettegen+paletteuse single pass; warn >30 s. GIF->MP4: H.264 yuv420p even dims. AVI: no B-frames (no pts in AVI).
- Docs built-in: CSV->XLSX, XLSX/XLS/ODS->CSV (one per sheet), MD->HTML (pulldown-cmark), MD/TXT->PDF (Typst).
  Office tier (only if detected): DOCX/ODT/RTF, XLSX/ODS, PPTX/ODP -> PDF + between formats. Windows: Office COM, else LibreOffice. Fedora: LibreOffice. Keep warm while helper alive. Macros off.
- Archives (libarchive): extract ZIP(incl. AES) 7Z RAR4/5 TAR(.gz .bz2 .xz .zst) ISO CAB; create ZIP 7Z TAR.GZ TAR.ZST. No RAR create; no encrypted 7Z/RAR.
  Menu: Extract here (smart: single top folder kept, else new folder) · Extract to "name/" · Compress to.
  Defaults: deflate 5, LZMA2 3, zstd 3; store already-compressed files (by magic or entropy >= 7.8 bits/byte of the first 64 KB). 7z (one stream): >=90% incompressible -> store, >=10% -> LZMA2 1.

## Tools (one-shot jobs, `op:"tool"`; CLI `spindle tool <name> <files> [--opt v]`)
No presets/recipes, no multi-step chains, no editor. Each tool writes a new file; only batch rename touches originals (names only, undo log).
Menu: `Convert to >` + `Spindle tools >` (filtered by type). Tools needing input open the app panel.
- Media (FFmpeg): compress-to-size (10/25/50/100 MB/custom; vbitrate=(size*0.97-audio)/duration, audio 96-128k, downscale <1.5 Mbps->720p, <600k->480p; GPU capped; overshoot -> redo at -10%) · trim (fast=stream copy keyframe snap; precise=re-encode) · resize (2160..480p, no upscale) · rotate/flip (rotation flag if possible) · speed 0.25-4x (atempo keeps pitch) · remove audio (copy) · loudnorm 2-pass (-14 default/-16/-23 LUFS, video copied) · extract frames/contact sheet 4x4 (libvips) · extract text subs -> .srt · merge (concat copy if params match, else re-encode to first file).
- Image (libvips): strip metadata (own code drops JPEG APP segments / PNG+WebP chunks, no re-encode; apply orientation first, keep ICC; option GPS-only) · resize (50/25%, long edge 3840/2048/1080, exact fit/crop, no upscale) · compress same format (JPEG q80 optimized+trellis; PNG oxipng lossless + optional MIT quantizer, NEVER libimagequant/GPL) · icon pack (favicon.ico 16/32/48, 180, 192, 512, ICO 256, site.webmanifest) · rotate/flip (lossless JPEG via libjpeg-turbo transform) · crop to 1:1/4:5/16:9/9:16 centred or smart · watermark text/image.
- PDF (PDFium via `pdfium-render` + qpdf `libqpdf`): merge, split (each/ranges/every N), extract pages, rotate, reorder/delete (page grid), PDF->PNG/JPG 72/150/300 DPI, images->PDF (A4/Letter/native), compress light 150 DPI q80 / strong 100 DPI q65 (keep original if <5% saved), page numbers, add password AES-256, remove password only with correct password. Warn before modifying signed PDFs.
- Archive (libarchive, same safety caps): test integrity (CRC) · peek tree + extract selected · repack streaming via scratch · split into .001/.002 parts + Join · AES-256 ZIP (warn names visible; no encrypted 7Z) · nested extract opt-in, depth 2, shared caps.
- File: info (codecs/res/fps/bitrate/duration/tracks/EXIF + GPS warning/PDF/archive; `spindle info --json`) · checksums SHA-256/BLAKE3 (+MD5/SHA-1 labelled legacy), verify vs pasted/`.sha256`/clipboard · batch rename tokens `{name} {n:3} {date_taken:%Y-%m-%d} {width}x{height} {ext}`, preview, refuse collisions, undo.
- Watch folders: folder -> ONE action (conversion or single tool) + options; output `Converted/`, optional move originals to `Done/`; ignore own outputs; pick up when size stable 2 s and unlocked; `notify` crate. Any enabled -> helper resident + autostart (HKCU Run / `~/.config/autostart`); none -> normal idle exit.
- Clipboard (`arboard`): Ctrl+V image in app -> save as format; pasted files queued; Copy result button.

## GPU encoders (probe once by test-encoding 1 frame, cache, re-probe on driver change)
NVIDIA: NVENC (both OSes). Intel: QSV (Win), VAAPI/QSV (Linux). AMD: AMF (Win), VAAPI (Linux). Use hw decode when possible.

## Archive safety (every extraction)
1. Pre-check headers: refuse if declared total > 20 GB, entries > 100k, ratio > 200x once declared total > 1 GB (configurable).
2. Streaming byte counter on every write; abort past cap (catches 7Z/RAR bombs + lying headers).
3. Normalize paths; reject absolute, drive letters, `..` escapes, Windows reserved names (when extracting on Windows). Re-check before each write.
4. Skip links pointing outside target. 5. Propagate Mark of the Web on Windows. 6. Never execute anything.
Stream entries to disk in chunks; never read a whole file into RAM.

## Worker sandbox
- Windows: Job Object per worker (process memory limit, CPU user time, active-process limit 1, kill-on-close, die on unhandled exception, no breakaway; worker spawned `CREATE_SUSPENDED` + `DETACHED_PROCESS` (no conhost in the one-process job), `Confined::started` assigns + resumes; completion port tells memory/CPU-limit stops from crashes) + low integrity (worker lowers its own token to S-1-16-4096 in `sandbox_self`; helper labels `.part`/staging + scratch Low (`platform::label_for_worker`) and clears the label tree before commit (`unlabel_after_worker`)). Low IL stays off (layer reported missing, Job Object kept) when a write path isn't labelled Low or any path is on a network share (Windows denies SMB to Low: `ERROR_NETWORK_ACCESS_DENIED`). Reads/network open until AppContainer. Layers: `job_object`, `low_integrity` (`SPINDLE_SANDBOX_FORCE_MISSING` names). `platform::win_sandbox`.
- Linux: cgroup v2 memory via systemd user scope (not RLIMIT_AS: breaks GPU drivers; helper start: one `StartTransientUnit` `app-spindle-helper-<pid>.scope`, `Delegate=yes`, helper in `helper/` leaf; per worker `w-<job>-<attempt>`: memory.max, swap 0, oom.group, pids.max 1024, joined in `pre_exec`; OOM/SIGXCPU = final, no retry; `platform::cgroup`), RLIMIT_CPU, Landlock (read input/app/libs/`/dev/dri`,`/dev/nvidia*`; write scratch + `.part`; no TCP, abstract sockets, signals out), seccomp (denylist, EPERM: execve, AF_INET/INET6/PACKET sockets, ptrace, mount, namespaces, bpf, io_uring...), PR_SET_NO_NEW_PRIVS. Worker applies them to itself after reading the job, before any user file or thread (`platform::confine_self`); GPU probe + video probe runs too. Debug `SPINDLE_NO_SANDBOX=1` skips all, `SPINDLE_SANDBOX_FORCE_MISSING=landlock,seccomp,no_new_privs,cgroups|all` fakes missing layers; `SPINDLE_WORKER_TEST=escape:<dir>` tests it. A missing layer never stops jobs (logged, shown in `spindle info`).
- Helper enforces wall-clock timeout per job. Per job it sends `options.sandbox` (`core::sandbox::Spec`: reads = inputs, writes = `.part`, scratch, memory_bytes, cpu_secs = timeout x cores) and creates scratch `<state>/scratch/<job_id>` (worker `TMPDIR`/`TMP`/`TEMP`, `MESA_SHADER_CACHE_DIR`, `CUDA_CACHE_PATH`; emptied for a retry, deleted after, tracked in history).

## Output + files
- Output next to source, same stem, new ext; collision -> `name (1).ext`. Copy source mtime. Detect format by magic bytes, not extension.
- Notifications: one per batch on success ("Open folder" selects outputs via FileManager1 D-Bus); per-file on failure with 1-line reason (max 5, then "N more"); none for cancelled. Only for menu/app jobs: CLI is silent. Debug builds with `SPINDLE_STATE_DIR` set log them to `<state>/notifications.jsonl` instead (tests).
- Settings: `%APPDATA%\Spindle\settings.json` | `~/.config/spindle/settings.json` (`core::settings`: idle_timeout_s, max_parallel_jobs, recursive_folders, quality (fast|balanced|smallest), output (next_to_source|downloads|folder) + output_folder, extraction caps, worker_memory_mb 2048 / video_worker_memory_mb 4096 (min 512, capped at RAM/2); serde defaults, unknown keys ignored; read at helper start and on `reload_settings` (app writes it atomically, unknown keys kept); debug + `SPINDLE_STATE_DIR` -> `<state>/config`). Downloads fallback: `<state>/Downloads` in that test mode. Logs/history: `%LOCALAPPDATA%\Spindle\` | `~/.local/state/spindle/` (rotate 1 MB).

## Menus
- Windows: HKCU registry (`platform::explorer` builds the keys, tested on Linux), `SystemFileAssociations\.<ext>\shell\Spindle.Convert` (+ `Spindle.Extract1Here/2Folder` for archives), `*\shell` + `Directory\shell\Spindle.Compress`, `Directory\shell\Spindle.Contents`; `SubCommands=""`, `MultiSelectModel=Player`, numbered subkeys for order, command `"spindle.exe" enqueue --to <fmt> "%1"`. Created keys recorded in `HKCU\Software\Spindle\MenuKeys` for uninstall. Appears under "Show more options". No admin.
- GNOME: `~/.local/share/nautilus-python/extensions/spindle_menu.py` (spindle path written in at install), `Nautilus.MenuProvider.get_file_items(files)`, submenu by MIME from `~/.cache/spindle/menu-targets.json` (`targets --dump`, refreshed when the binary's size/mtime change), whole selection in one call, non-blocking. Offers only built pairs (`engines::built`), common targets for mixed selections. Needs `nautilus-python`; restart with `nautilus -q`. Tested via real GI bindings (`tests/menu`).

## Desktop app (Slint)
Screens: Convert (drop zone, per-file target dropdown), Queue (progress/cancel/retry/show in folder), History, Tools (panels: trim timeline, PDF page grid, archive peek, rename preview, file info), Settings (+ watch folders) (quality preset Fast/Balanced/Smallest, output rule, idle timeout, caps, menu toggle), About (engines, GPU encoders, Office engine, Slint attribution - required by licence). Follows system theme. Single instance. Closing app never cancels jobs.

## Dev
- Windows dev: see `.project-memory/windows.md` (MSVC Rust, vcpkg, libvips web build, `SPINDLE_MSVC=1 scripts/build-ffmpeg`).
- Develop on Fedora. Deps: `dnf install vips-devel libarchive-devel nautilus-python nasm lame-devel opus-devel libvorbis-devel openh264-devel svt-av1-devel libdav1d-devel libvpl-devel libva-devel`, then `scripts/build-ffmpeg` (minimal LGPL FFmpeg, linked via `.cargo/config.toml` + rpath). RPM Fusion `ffmpeg-devel` only for `scripts/make-fixtures`.
- CI (GitHub Actions): Fedora container (all); `windows-core` (core/platform/helper, no C libs); `windows-full` (vcpkg libarchive/lame/opus/vorbis, pinned libvips web build, FFmpeg via `SPINDLE_MSVC=1 scripts/build-ffmpeg`; green since 2026-11-23; required since 2026-11-24, vcpkg pinned via `VCPKG_COMMIT`). No cross-compiling. Windows: no rpath, DLLs next to `spindle.exe`; engine + Slint system DLLs are delay-loaded (`crates/spindle/build.rs`, keeps start-up <100 ms; a DLL with data imports can't be added there).
- Platform: one `Platform` trait, `platform/src/{linux,windows}.rs`; free functions in `platform/src/lib.rs` add env overrides (`SPINDLE_SOCKET/STATE_DIR/CONFIG_DIR/DOWNLOADS_DIR`).
- Release: MSI + portable zip (Windows); RPM + AppImage (build AppImage on older glibc base).

## Phases (update `Current` as work progresses)
1. Core + CLI: detection, images, audio, remux-only video, archives + safety. (done 2026-11-21)
2. Helper + IPC + GNOME menu (2a done 2026-11-21), then Windows menu + CI Windows build (2b done 2026-11-23).
3. GPU probe/encoders, OpenH264/SVT-AV1 fallback, pools, GIF both ways. (done 2026-11-24)
4. Sandboxed workers (Job Objects + low IL; Landlock/seccomp/cgroups), helper-owned outputs, timeouts, crash recovery. (done 2026-11-27)
5. Slint app. <- Current
6. Docs (built-in tier, then Office detection). 7. Packaging + releases.
8. Media + image tools (Tools tab, tools menu). 9. PDF tools (PDFium + qpdf). 10. Archive tools + file utilities. 11. Watch folders + clipboard.
Deferred (not now): local AI (whisper subtitles, bg removal, upscale, OCR), AppContainer, Win11 top-level menu.

## Updates
Opt-in daily check of GitHub Releases from the app only (sole network request; no telemetry). Windows: MSI in-place upgrade (winget later). Fedora: COPR + `dnf upgrade`; AppImage replace. Releases ship SHA-256 + minisign sig; verify before running a downloaded update. Semver; `proto` versioned separately.

## Performance targets (initial; re-baseline on real laptops after phase 1)
Menu <100 ms · queued <50 ms warm / <300 ms cold helper · first progress <1 s · 2 GB remux <=1.2x file copy · 1080p H.264 >=4x realtime GPU, >=1x CPU · 12 MP JPEG->WebP <1 s · 100 photos <20 s on 8 cores · 1 GB ZIP extract <=1.5x 7-Zip · DOCX->PDF <1.5 s warm / <6 s cold · idle helper <30 MB.
Bench: `bench/` corpus + script via CLI (reference tools timed only as yardstick); `criterion` for hot paths; CI fails if a CPU case regresses >20% vs last release; GPU cases manual.

## Testing
- Layers: unit (`core`: matrix, naming, path normalization, estimates, serde round-trip) · conversions (`tests/conversions/`, every matrix pair via CLI) · safety (`tests/safety/`) · integration (multi-client helper, cancel, idle exit, startup cleanup, worker panic via env var) · sandbox (`tests/sandbox/`, Linux: worker denied socket/outside write+read/exec/UNIX socket/signal/symlink write-through, memory cap; Windows: outside write denied by low IL, exec denied by the Job Object, memory cap, IPC refusal; skips layers the machine lacks, ABI-aware) · fuzz (`fuzz/`: detection, path normalizer, protocol; nightly).
- Fixtures `tests/fixtures/<category>/` (<1 MB each, generated by `scripts/make-fixtures`), incl. rotated JPEG, 0 s video, no-audio video, untagged audio, multi-sheet XLSX, Hindi/emoji/space names.
- Malicious `tests/fixtures/malicious/`: `../`/absolute/`C:\`/`CON` entries, TAR symlink escape + write-through, high-ratio + overlapping ZIP bombs, understated 7Z/RAR, 200k entries, 100k x 100k PNG, truncated/corrupt of every type. Must refuse with right code, nothing outside target, memory under cap, helper survives.
- Verify outputs by re-probe (format, codec, dims, duration +-0.1 s, audio presence, sheet/page count), never byte equality. Lossless images: pixel-exact. Lossy: SSIM > 0.95.
- CI gates: fmt --check, clippy -D warnings, tests, `cargo audit`, `cargo deny` (licence allowlist blocks GPL), CPU bench regression.
- Manual per release: both menus, GPU encoders on both laptops, app light/dark, install/upgrade/uninstall clean.

## Conventions
- Errors: `thiserror` in libs, `anyhow` only in the binary. Every user-facing failure maps to an error code + 1-line sentence.
- Don't add a dependency without checking its licence against Hard rules (`cargo deny` enforces).
