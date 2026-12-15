# Fedora laptop (updated 2026-11-30)
RTX 3050 Laptop (NVENC H.264/HEVC, no AV1 encode), driver 620.70, Fedora 44, kernel 7.3, 16 threads, 14 GB RAM. Always `source ~/.cargo/env` first.
- State 2026-11-24: all deps installed, minimal FFmpeg built, full suite green with NVENC, GNOME menu NOT installed since 2026-12-10 (old khepri menu removed; reinstall: release build, `target/release/spindle menu install`, `nautilus -q`).
- Phase 4 (Linux half) prerequisites present: Landlock in LSM list, cgroup v2 with user delegation (cpu io memory pids), seccomp, systemd 259 (`systemd-run --user --scope`).
- Test files for manual menu checks: `~/Videos/spindle-test/` (copies of fixtures + outputs).
- Next session (from Windows 2026-11-30): `git pull` (steps 4-8 + CI fix, all green in CI). Then: `cargo test --workspace --no-fail-fast`, clippy, fmt; then PLAN.md "Fedora checklist" (steps 4-8: big ZIP cancel "kept N of M", Queue retry/show via FileManager1, History Open via portal OpenURI / ShowFolders, Settings menu toggle installs/removes the Files extension (`nautilus -q`), output-folder rule via portal picker, About = `spindle info`, `phase6` NVENC bench rows into perf.md). Linux-only code never run on a desktop yet: `notify.rs` `linux::open` (portal + `#[allow(deprecated)]` zbus Value: try `zbus::Variant`), `menu::is_installed`. App test run: `mkdir -p /tmp/kstX && SPINDLE_SOCKET=/tmp/kstX/k.sock SPINDLE_STATE_DIR=/tmp/kstX target/debug/spindle` (debug + STATE_DIR also isolates config/Downloads; short path: sun_path 108 bytes). Screenshot the XWayland window: `xprop -root _NET_CLIENT_LIST` then `import -window <id> out.png` (no xdotool: user clicks). Long video for progress: system ffmpeg `testsrc2` 1080p 60 s -> webm (dev only). XIM is off in the app (IBus box); `SPINDLE_APP_IME=1` to test with IBus.

## Phase 3 runbook (done 2026-11-24; kept as the Fedora setup reference; results in `perf.md` + history)
1. `git pull`; `sudo dnf install libdav1d-devel` (new: AV1 software decode). Also needed (already there unless reinstalled): vips-devel libarchive-devel nasm lame-devel opus-devel libvorbis-devel openh264-devel svt-av1-devel libvpl-devel libva-devel nautilus-python.
2. Step 0: `scripts/build-ffmpeg` (rebuilds from scratch; `JOBS=8 scripts/build-ffmpeg` if memory is short). It fails loudly if libdav1d or any encoder didn't enable. Takes ~2 min here (1 min 55 s, 16 threads, 2026-11-24).
3. `ldd target/debug/spindle | grep -E 'av|sw'`: every FFmpeg lib must resolve to `third_party/ffmpeg/install/lib` (never `/usr/lib64`, which is RPM Fusion GPL).
4. `cargo test --workspace`, clippy, fmt (commands in MEMORY Overview). Tests here run with the GPU on (helper probes NVENC once per test helper).
5. `scripts/make-fixtures` (uses the system RPM Fusion FFmpeg, needs libx265 + libvpx there). New in `tests/fixtures/video/`: `av1.mkv`, `hevc-10bit.mp4`, `rotated.mov` (-90), `odd-dims.webm` (161x121), `vfr.mkv`. Check each < 1 MB, then commit `tests/fixtures/` (whole dir regenerates; check `git diff --stat` that only expected files changed).
6. `cargo test -p spindle --test conversions` with the new fixtures. Never run before, so expect findings; likely ones:
   - rotation lost in MKV/WebM copy (matroska muxer may not write the display matrix) -> matrix says `video ... rotation`; decide: accept (exempt like AVI) or fix.
   - `odd-dims.webm` -> encode targets: check even dims (161x121 -> 160x120).
   - `vfr.mkv` duration ±0.1 s; `hevc-10bit.mp4` -> OpenH264 needs 8-bit (swscale converts; check colours/size only).
7. GPU: `SPINDLE_STATE_DIR=/tmp/kst SPINDLE_SOCKET=/tmp/kst/sock target/debug/spindle info` -> expect h264_nvenc + hevc_nvenc ok, av1_nvenc unavailable; vaapi entries unavailable (no VAAPI on NVIDIA) unless nvidia-vaapi-driver.
   Convert (same env vars) `clip.webm` -> mov: expect `video: h264_nvenc` in the method; `clip.mp4` -> webm: expect `libsvtav1` (no AV1 on this GPU).
8. Bench: `cargo test --release -p spindle --test perf -- --ignored --nocapture phase3`; record in `perf.md` next to the Windows numbers; check pool size 2 still right for NVENC (consumer limit 8 sessions).
9. Close-out done 2026-11-24 (Phase 4 current).

## Gotchas
- `tests/sandbox` skip notes ("... unavailable here, checks skipped") are eprintln in passing tests: the harness hides them, so CI logs (run 45814191564) can't show what the Fedora container skipped. To see them: `cargo test -p spindle --test sandbox -- --nocapture`.
- Any manual `spindle` run: set SPINDLE_SOCKET + SPINDLE_STATE_DIR (else the real helper/history).
- Fixtures generator wipes and rewrites all of `tests/fixtures/` (deterministic except encoders' versions): unrelated binary diffs are possible after a Fedora FFmpeg update.
- Dev FFmpeg (RPM Fusion) is GPL+nonfree: only `scripts/make-fixtures` may use it; encoders picked by name.
- Network-path check without a NAS: mount this laptop over SFTP (`gio mount sftp://localhost/` in a real terminal; `!` can't take the password), path under `/run/user/1000/gvfs/sftp:host=localhost/...`; menu is hidden there by design, so test via CLI.
- Timing menu clicks: restart Nautilus with `SPINDLE_EXE=<wrapper logging date>` (the extension reads it) and `dbus-monitor --session "interface='org.freedesktop.Notifications',member='Notify'"`.
- Moving the checkout: fix prefixes in `third_party/ffmpeg/install/lib/pkgconfig/*.pc`, then `cargo clean -p spindle -p spindle-engines` (else no rpath -> system FFmpeg); check with `ldd target/debug/spindle`.

- C libs + Rust's "C" locale: non-ASCII names break libarchive; archive threads use `uselocale(C.UTF-8)` (`crates/engines/src/archive/handle.rs`).
