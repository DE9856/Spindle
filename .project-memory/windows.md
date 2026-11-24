# Windows laptop (updated 2026-11-24)
Intel Arc iGPU (QSV h264/hevc/av1), 18 threads, Office COM. Phase 2b done 2026-11-23; Phase 3 steps 1-8 built + verified here 2026-11-24. Full build + tests pass here and in CI (`windows-full`, required).

## Next time here (start of session)
- `git pull`. Rust-only changes since 1efccb4 (AVI no B-frames) + 5 new video fixtures; no C lib rebuild needed.
- Run the matrix once with QSV: `cargo test -p khepri --test conversions` (new fixtures never ran with QSV; QSV also uses B-frames -> check AVI pairs).
- `khepri menu install`; Explorer: MP4 offers WebM/GIF, animated GIF offers MP4.
- If VS updates MSVC to >= 14.52 and vcpkg rebuilds dav1d: `git -C C:\vcpkg fetch` + checkout 74f5ea45 (dav1d 1.5.5) first.
- Phase 4 Windows half: Job Objects for `khepri --worker` (memory, CPU time, 1 process, kill-on-close), access limited to input + scratch.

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
