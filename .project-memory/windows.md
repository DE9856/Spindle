# Windows laptop (updated 2026-11-26)
Intel Arc iGPU (QSV h264/hevc/av1), 18 threads, Office COM. Phase 2b done 2026-11-23; Phase 3 steps 1-8 built + verified here 2026-11-24; Phase 4 step 6 (Job Object + low IL) 2026-11-26. Full build + tests pass here and in CI (`windows-full`, required).

## Next time here (start of session)
- Rename to Spindle (2026-12-10): before pulling, run the old `khepri.exe menu uninstall` from `.khepri-menu-test\bin` and stop khepri processes; then rebuild the kit with spindle.exe/spindlew.exe and its `run-*.cmd` with SPINDLE_* env vars.
- `git pull`. Phase 5 steps 1-7 built + checked here (2026-11-27..30). Test app builds from `.khepri-menu-test\bin` (copy new spindle.exe there: target dir has no DLLs), or dot-source `scripts\win-env.ps1` in the same command.
- Manual app checks: `~\.khepri-menu-test\run-app.cmd` / `run-cli.cmd` (copy release spindle.exe into `bin` first). They set SPINDLE_SOCKET, SPINDLE_STATE_DIR, SPINDLE_CONFIG_DIR and SPINDLE_DOWNLOADS_DIR (folders under `run\`): release builds isolate config/Downloads only through the last two. The Settings menu toggle still writes the real HKCU menu (by design).
- Test builds: `cargo test ... --no-run` first (retry on LNK1104), then the tests; never `connect_or_start` in a test after `start_helper` (a lost race starts a helper with the user's real dirs).
- Explorer menu still installed from the staged bin (Manual checklist); uninstall when not needed.
- Open: OneDrive online-only (placeholder) input at low IL, untested (needs a test file synced to the cloud, then `attrib +U -P` to dehydrate; ask the user first).
- If VS updates MSVC to >= 14.52 and vcpkg rebuilds dav1d: `git -C C:\vcpkg fetch` + checkout 74f5ea45 (dav1d 1.5.5) first.

## Worker sandbox on Windows (built 2026-11-26, Phase 4 step 6)
- Code: `crates/platform/src/win_sandbox.rs`. Helper `confine`: Job Object (process memory, user CPU time, 1 active process, kill on close, die on unhandled exception, no breakaway, completion port) + `DETACHED_PROCESS | CREATE_SUSPENDED` (no console: conhost would be a 2nd process in the job). After spawn `Confined::started(pid)` assigns + resumes (Toolhelp thread enum + ResumeThread; resume failure -> kill). `limit_hit` reads port messages (PROCESS_MEMORY_LIMIT / END_OF_PROCESS_TIME) until ACTIVE_PROCESS_ZERO.
- Worker `sandbox_self` lowers its own token to Low (S-1-16-4096), unless a write path isn't Low-labelled or any read/write path is UNC / a mapped network drive: Low gets ERROR_NETWORK_ACCESS_DENIED on SMB (measured via `\\localhost\C$`), so those jobs stay Medium (layer reported missing, Job Object kept).
- Helper labels `.part`/staging + scratch Low (`S:(ML;OICI;NW;;;LW)` dirs, `S:(ML;;NW;;;LW)` files) in `helper::output`; before commit clears labels over the whole tree, so outputs carry no Low label (checked with icacls). Labelling needs WRITE_OWNER: folders where the user only has Modify -> Medium fallback.
- Verified 2026-11-26: `tests/sandbox` 8/8 (outside write denied by low IL; `cmd /c` denied by the job; 128 MB cap -> "memory limit reached", no retry; helper refuses its worker on the pipe with low IL forced off), full suite + QSV matrix green sandboxed, `spindle info` both layers active, QSV probe + av1_qsv encode at low IL.

## Build env
- Build env: prepend `$env:USERPROFILE\.cargo\bin` to PATH; `CARGO_TARGET_DIR=C:\Users\Deepesh\.spindle-target` (out of OneDrive).
- Also build a crate alone (`cargo build -p spindle-platform`): feature unification hid a missing windows-sys feature.
- Toast shows on screen (confirmed 2026-11-23).
- Git Bash turns a leading `\\host` into `\host` in arguments: run UNC-path checks from PowerShell.

## What exists (verified on Windows 2026-11-23)
- `crates/platform/src/windows.rs`: `Platform` impl (pipe `\\.\pipe\spindle-<user>`, DETACHED_PROCESS / CREATE_NO_WINDOW, GlobalMemoryStatusEx, SHGetKnownFolderPath Downloads, APPDATA/LOCALAPPDATA dirs, Zone.Identifier copy) + `registry` module (HKCU set/delete/get, SHChangeNotify).
- `crates/platform/src/explorer.rs`: menu keys as data (unit tests run on Linux too); `menu.rs` Windows branch writes them, records tops in `HKCU\Software\Spindle\MenuKeys`.
- `crates/platform/src/notify.rs`: Windows toasts (notify-rust, PowerShell AUMID until the MSI adds a shortcut with Spindle's AUMID); body click / "Open folder" -> `SHOpenFolderAndSelectItems` (<= 3 folders). Clicks work only while the helper lives.
- Worker stop on Windows = stdin EOF (`stop_on_eof`), no signal.
- CI: `windows-core` + `windows-full` both required (since 2026-11-24); `windows-full` pins libvips (`VIPS_VERSION`/`VIPS_SHA256`) and vcpkg (`VCPKG_COMMIT`) in `ci.yml`; cold vcpkg build ~1 h, cached after.

## Setup on the laptop (user installs; give commands only)
- Rust: rustup (MSVC toolchain) + Visual Studio Build Tools ("Desktop development with C++").
- First check, no C libs needed: `cargo clippy -p spindle-core -p spindle-platform -p spindle-helper --all-targets -- -D warnings` then `cargo test -p spindle-core -p spindle-platform -p spindle-helper`.
- Full build: vcpkg `libarchive[bzip2,lz4,lzma,zstd,crypto] mp3lame opus libvorbis openh264 svt-av1 dav1d libvpl amd-amf` (x64-windows); libvips `vips-dev-x64-web-8.18.7.zip` -> `C:\vips` (checked: LGPL; libimagequant = BSD-2 v2.4.1 fork; ships its own `libarchive-13.dll`, watch PATH order vs vcpkg); vcpkg = classic clone at `C:\vcpkg` (VS 18's bundled vcpkg is manifest-only); FFmpeg 8.1.3 via MSYS2 + MSVC dev shell: `SPINDLE_MSVC=1 scripts/build-ffmpeg` (CONFIGURE_EXTRA with vcpkg include/lib, see `ci.yml`). Env: `FFMPEG_LIBS_DIR`, `FFMPEG_LINK_MODE=dynamic`, `FFMPEG_BINDING_PATH=<repo>/third_party/ffmpeg/binding-ffmpeg-8.1-msvc.rs` (Linux binding has wrong enum types for MSVC), `LIBARCHIVE_LIB_DIR`, `RUSTFLAGS=-L native=C:\vips\lib`, DLL dirs on PATH.
- FFmpeg MSVC build works (2026-11-23); build-ffmpeg aliases vcpkg `libmp3lame.lib` -> `mp3lame.lib` and (MSVC only) also builds near-empty avdevice/avfilter/swscale, because rusty_ffmpeg's FFMPEG_LIBS_DIR mode links all 7 libs. Run `scripts/build-ffmpeg-msvc.cmd` (vcvars64 + `MSYS2_PATH_TYPE=inherit` + `C:\msys64\usr\bin\bash -lc` (use `/c/...` paths, Git Bash `/tmp` differs)). Phase 3 vcpkg adds: openh264 svt-av1 libvpl amd-amf (installed 2026-11-24). dav1d 1.5.4 fails on MSVC >= 14.52 (`__has_include_next`): needs vcpkg >= 74f5ea45 (dav1d 1.5.5); CI pins it (`VCPKG_COMMIT`). Runtime DLLs now also openh264-8, SvtAv1Enc, libvpl (vcpkg bin): ship next to spindle.exe. LLVM installed (only to regenerate the MSVC binding).

## Manual checklist
- Try the menu for real (2026-11-25): copy release `spindle.exe`/`spindlew.exe` + `third_party\ffmpeg\install\bin\*.dll` + `C:\vcpkg\installed\x64-windows\bin\*.dll` into `C:\Users\Deepesh\.khepri-menu-test\bin` (vips files already there), run `spindle.exe menu install` from there; undo = `menu uninstall` + stop `spindle` processes.
- `spindle menu install`: entries under "Show more options" for png/jpg/mp3/mp4/zip/folders; `menu uninstall` removes all.
- Toast "Open folder" opens Explorer with outputs selected: confirmed 2026-11-23.
- Multi-select 3 files -> Convert: one notification; Compress: one archive: confirmed 2026-11-23.
- Console flash on menu click: confirmed by user; fixed with `spindlew.exe` launcher (registry commands point at it). MSI must ship spindlew.exe next to spindle.exe.
- Two helpers can't run at once on the pipe (`tests/ipc` one_helper_per_socket); stale pipe handling.
- Ctrl+C on `spindle convert` in a console cancels its jobs, exit 130 (automated test is Unix-only: uses `kill`).
- Tests on Windows map `SPINDLE_SOCKET` file paths to `\\.\pipe\spindle-path-<hash>` (`platform::ipc_name`); `tests/menu` is Linux-only (would write real HKCU).
- Reserved names (`CON.mp4` -> `CON_.mp4`), long paths (>260), case-insensitive collisions, Unicode names.
- Downloaded zip -> extracted files keep Mark of the Web (Properties shows "Unblock").
- Tests with Linux assumptions (chmod, /proc, `sock.exists()`, nautilus) may need `cfg(unix)` gates.
