# Windows laptop (updated 2026-11-26)
Intel Arc iGPU (QSV h264/hevc/av1), 18 threads, Office COM. Phase 2b done 2026-11-23; Phase 3 steps 1-8 built + verified here 2026-11-24. Full build + tests pass here and in CI (`windows-full`, required).

## Next time here (start of session)
- `git pull`. Since 7756d0e: Phase 4 Linux sandbox (Rust only, new crates landlock/seccompiler are Linux-only); no C lib rebuild needed. Check CI run 45813277077 first (`gh run view 45813277077`): Fedora container skips of `tests/sandbox` -> note in `fedora.md`.
- Then `PLAN.md` step 6 (below: "Phase 4 step 6 design"). Build + full tests here first (`cargo test --workspace`): Phase 4 changed helper/worker/output code that only CI has compiled on Windows.
- Run the matrix once with QSV: `cargo test -p khepri --test conversions` (new fixtures never ran with QSV; QSV also uses B-frames -> check AVI pairs).
- `khepri menu install`; Explorer: MP4 offers WebM/GIF, animated GIF offers MP4.
- If VS updates MSVC to >= 14.52 and vcpkg rebuilds dav1d: `git -C C:\vcpkg fetch` + checkout 74f5ea45 (dav1d 1.5.5) first.

## Phase 4 step 6 design (agreed on Fedora 2026-11-26; mirror the Linux layout)
- Stubs to fill: `crates/platform/src/windows.rs` `sandbox_setup` (Ok), `confine` (Job Object), `sandbox_self` (low IL). Linux reference: `cgroup.rs` (helper side), `confine_self.rs` (worker side). Layer names in `khepri info`: `job_object`, `low_integrity` (`tests/cli` expects exactly these).
- Low integrity = worker lowers ITSELF in `sandbox_self` (SetTokenInformation TokenIntegrityLevel on its own token -> S-1-16-4096), right after reading the job, before any user file; std/tokio Command can't start a process with a custom token. Existing stdin/stdout handles keep working.
- Helper labels the job's scratch dir and the `.part` file / staging folder Low (SetNamedSecurityInfoW, LABEL_SECURITY_INFORMATION, mandatory label ACE, inheritable for folders) right after creating them (`helper::output::{Pending, Scratch}`, call through a new platform fn). Low IL then can write only there; reads of medium files stay allowed (no AppContainer yet).
- Job Object (helper, `confine`): JOB_OBJECT_LIMIT_PROCESS_MEMORY (`spec.memory_bytes`), PROCESS_TIME (`spec.cpu_secs`), ACTIVE_PROCESS 1, KILL_ON_JOB_CLOSE, no BREAKAWAY. Start the worker suspended (tokio `creation_flags(CREATE_SUSPENDED)`), AssignProcessToJobObject, then resume (NtResumeProcess, or Toolhelp thread enum + ResumeThread); or PROC_THREAD_ATTRIBUTE_JOB_LIST via std `raw_attribute` if stable on this toolchain. `Confined` gets a Windows field holding the job handle; `limit_hit`: query JOBOBJECT_BASIC_ACCOUNTING / limit-violation info (or exit code + peak memory) -> `LimitHit::Memory` / `CpuTime`.
- IPC refusal (7b): `peer_creds().pid()` on the named pipe (GetNamedPipeClientProcessId inside interprocess): verify; PID set only (job forbids children).
- Tests: make `tests/sandbox` run on Windows too (it is `#![cfg(target_os = "linux")]` now): escape hook write outside = denied, exec = denied (active-process limit), memory cap (alloc hook) -> "memory limit reached". read/socket/unix/signal stay allowed on Windows (no AppContainer): skip those there.
- Manual: QSV encode under the sandbox (low IL + D3D11/QSV must still work), a network-share (SMB) input converts, OneDrive placeholder input, `khepri info` shows both layers active.

## Build env
- Build env: prepend `$env:USERPROFILE\.cargo\bin` to PATH; `CARGO_TARGET_DIR=C:\Users\Deepesh\.khepri-target` (out of OneDrive).
- Also build a crate alone (`cargo build -p khepri-platform`): feature unification hid a missing windows-sys feature.
- Toast shows on screen (confirmed 2026-11-23).

## What exists (verified on Windows 2026-11-23)
- `crates/platform/src/windows.rs`: `Platform` impl (pipe `\\.\pipe\khepri-<user>`, DETACHED_PROCESS / CREATE_NO_WINDOW, GlobalMemoryStatusEx, SHGetKnownFolderPath Downloads, APPDATA/LOCALAPPDATA dirs, Zone.Identifier copy) + `registry` module (HKCU set/delete/get, SHChangeNotify).
- `crates/platform/src/explorer.rs`: menu keys as data (unit tests run on Linux too); `menu.rs` Windows branch writes them, records tops in `HKCU\Software\Khepri\MenuKeys`.
- `crates/platform/src/notify.rs`: Windows toasts (notify-rust, PowerShell AUMID until the MSI adds a shortcut with Khepri's AUMID); body click / "Open folder" -> `SHOpenFolderAndSelectItems` (<= 3 folders). Clicks work only while the helper lives.
- Worker stop on Windows = stdin EOF (`stop_on_eof`), no signal.
- CI: `windows-core` + `windows-full` both required (since 2026-11-24); `windows-full` pins libvips (`VIPS_VERSION`/`VIPS_SHA256`) and vcpkg (`VCPKG_COMMIT`) in `ci.yml`; cold vcpkg build ~1 h, cached after.

## Setup on the laptop (user installs; give commands only)
- Rust: rustup (MSVC toolchain) + Visual Studio Build Tools ("Desktop development with C++").
- First check, no C libs needed: `cargo clippy -p khepri-core -p khepri-platform -p khepri-helper --all-targets -- -D warnings` then `cargo test -p khepri-core -p khepri-platform -p khepri-helper`.
- Full build: vcpkg `libarchive[bzip2,lz4,lzma,zstd,crypto] mp3lame opus libvorbis openh264 svt-av1 dav1d libvpl amd-amf` (x64-windows); libvips `vips-dev-x64-web-8.18.7.zip` -> `C:\vips` (checked: LGPL; libimagequant = BSD-2 v2.4.1 fork; ships its own `libarchive-13.dll`, watch PATH order vs vcpkg); vcpkg = classic clone at `C:\vcpkg` (VS 18's bundled vcpkg is manifest-only); FFmpeg 8.1.3 via MSYS2 + MSVC dev shell: `KHEPRI_MSVC=1 scripts/build-ffmpeg` (CONFIGURE_EXTRA with vcpkg include/lib, see `ci.yml`). Env: `FFMPEG_LIBS_DIR`, `FFMPEG_LINK_MODE=dynamic`, `FFMPEG_BINDING_PATH=<repo>/third_party/ffmpeg/binding-ffmpeg-8.1-msvc.rs` (Linux binding has wrong enum types for MSVC), `LIBARCHIVE_LIB_DIR`, `RUSTFLAGS=-L native=C:\vips\lib`, DLL dirs on PATH.
- FFmpeg MSVC build works (2026-11-23); build-ffmpeg aliases vcpkg `libmp3lame.lib` -> `mp3lame.lib` and (MSVC only) also builds near-empty avdevice/avfilter/swscale, because rusty_ffmpeg's FFMPEG_LIBS_DIR mode links all 7 libs. Run `scripts/build-ffmpeg-msvc.cmd` (vcvars64 + `MSYS2_PATH_TYPE=inherit` + `C:\msys64\usr\bin\bash -lc` (use `/c/...` paths, Git Bash `/tmp` differs)). Phase 3 vcpkg adds: openh264 svt-av1 libvpl amd-amf (installed 2026-11-24). dav1d 1.5.4 fails on MSVC >= 14.52 (`__has_include_next`): needs vcpkg >= 74f5ea45 (dav1d 1.5.5); CI pins it (`VCPKG_COMMIT`). Runtime DLLs now also openh264-8, SvtAv1Enc, libvpl (vcpkg bin): ship next to khepri.exe. LLVM installed (only to regenerate the MSVC binding).

## Manual checklist
- `khepri menu install`: entries under "Show more options" for png/jpg/mp3/mp4/zip/folders; `menu uninstall` removes all.
- Toast "Open folder" opens Explorer with outputs selected: confirmed 2026-11-23.
- Multi-select 3 files -> Convert: one notification; Compress: one archive: confirmed 2026-11-23.
- Console flash on menu click: confirmed by user; fixed with `khepriw.exe` launcher (registry commands point at it). MSI must ship khepriw.exe next to khepri.exe.
- Two helpers can't run at once on the pipe (`tests/ipc` one_helper_per_socket); stale pipe handling.
- Ctrl+C on `khepri convert` in a console cancels its jobs, exit 130 (automated test is Unix-only: uses `kill`).
- Tests on Windows map `KHEPRI_SOCKET` file paths to `\\.\pipe\khepri-path-<hash>` (`platform::ipc_name`); `tests/menu` is Linux-only (would write real HKCU).
- Reserved names (`CON.mp4` -> `CON_.mp4`), long paths (>260), case-insensitive collisions, Unicode names.
- Downloaded zip -> extracted files keep Mark of the Web (Properties shows "Unblock").
- Tests with Linux assumptions (chmod, /proc, `sock.exists()`, nautilus) may need `cfg(unix)` gates.
