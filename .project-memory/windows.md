# Windows session handoff (updated 2026-11-21)
Phase 2b (PLAN steps 11-13) was written on Fedora and never compiled for Windows. Start here on the Windows laptop.

## What exists (all unverified on Windows)
- `crates/platform/src/windows.rs`: `Platform` impl (pipe `\\.\pipe\khepri-<user>`, DETACHED_PROCESS / CREATE_NO_WINDOW, GlobalMemoryStatusEx, SHGetKnownFolderPath Downloads, APPDATA/LOCALAPPDATA dirs, Zone.Identifier copy) + `registry` module (HKCU set/delete/get, SHChangeNotify).
- `crates/platform/src/explorer.rs`: menu keys as data (unit tests run on Linux too); `menu.rs` Windows branch writes them, records tops in `HKCU\Software\Khepri\MenuKeys`.
- `crates/platform/src/notify.rs`: Windows still a no-op; notify-rust is in the Windows deps (toasts, PowerShell AUMID until the MSI adds a shortcut). Wire `notify`/`notify_now` to `notify_rust::Notification` there.
- Worker stop on Windows = stdin EOF (`stop_on_eof`), no signal.
- CI: `windows-core` (blocking), `windows-full` (continue-on-error; needs `VIPS_VERSION` + `VIPS_SHA256` in `ci.yml`).

## Setup on the laptop (user installs; give commands only)
- Rust: rustup (MSVC toolchain) + Visual Studio Build Tools ("Desktop development with C++").
- First check, no C libs needed: `cargo clippy -p khepri-core -p khepri-platform -p khepri-helper --all-targets -- -D warnings` then `cargo test -p khepri-core -p khepri-platform -p khepri-helper`.
- Full build: vcpkg `libarchive[bzip2,lz4,lzma,zstd,crypto] mp3lame opus libvorbis` (x64-windows); libvips `vips-dev-w64-web` zip (check it has no libimagequant/GPL parts); FFmpeg 8.1.3 via MSYS2 + MSVC dev shell: `KHEPRI_MSVC=1 scripts/build-ffmpeg` (CONFIGURE_EXTRA with vcpkg include/lib, see `ci.yml`). Env: `FFMPEG_LIBS_DIR`, `FFMPEG_LINK_MODE=dynamic`, `LIBARCHIVE_LIB_DIR`, `RUSTFLAGS=-L native=C:\vips\lib`, DLL dirs on PATH.

## Manual checklist
- `khepri menu install`: entries under "Show more options" for png/jpg/mp3/mp4/zip/folders; `menu uninstall` removes all.
- Multi-select 3 files -> Convert: one notification; Compress: one archive (helper gathering, 400 ms).
- Console window flash on menu click: likely (console-subsystem exe). Fix options: GUI-subsystem launcher `khepriw.exe` (needs khepri lib split) or `conhost --headless`.
- Two helpers can't run at once on the pipe (`tests/ipc` one_helper_per_socket); stale pipe handling.
- Reserved names (`CON.mp4` -> `CON_.mp4`), long paths (>260), case-insensitive collisions, Unicode names.
- Downloaded zip -> extracted files keep Mark of the Web (Properties shows "Unblock").
- Tests with Linux assumptions (chmod, /proc, `sock.exists()`, nautilus) may need `cfg(unix)` gates.
