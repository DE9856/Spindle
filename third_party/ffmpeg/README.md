# FFmpeg

## Minimal LGPL build (`scripts/build-ffmpeg`)
Spindle ships against its own FFmpeg: shared libraries, LGPL 2.1+, only the demuxers, muxers,
codecs, parsers and bitstream filters the engines use (lists in the script). Fedora's/RPM
Fusion's FFmpeg is a GPL build with everything enabled: ~230 extra libraries and ~50 ms at
every start. Build once (needs nasm, lame-devel, opus-devel, libvorbis-devel):

    scripts/build-ffmpeg

It installs to `install/` (git-ignored). `.cargo/config.toml` puts its pkg-config folder
first and the build scripts embed an rpath. Without it, builds fall back to the system FFmpeg.
CI sets `SPINDLE_REQUIRE_LGPL_FFMPEG=1` so a test fails if a non-LGPL FFmpeg was linked.

## Bindings (vendored)
`binding-ffmpeg-8.1.rs` is the pre-generated bindgen output shipped in
`rusty_ffmpeg` 0.17.0+ffmpeg.8.1 (MIT, see `LICENSE-rusty_ffmpeg`).

Why: `rsmpeg` 0.18 depends on `rusty_ffmpeg` 0.16.7, which runs bindgen at build time.
With the system clang 22 that produces opaque structs (`AVFormatContext { _address: u8 }`)
and the build fails. `.cargo/config.toml` sets `FFMPEG_BINDING_PATH` so 0.16.7 uses this
file instead. Valid for FFmpeg 8.x (libavformat 62); replace when moving to another major.

### Windows (MSVC): `binding-ffmpeg-8.1-msvc.rs`
The Linux file can't be used with MSVC: C enums are `int` there (bindgen gives `c_int`, not
`c_uint`; rsmpeg casts accordingly) and `long` is 32-bit, so struct layouts differ. Windows
builds set `FFMPEG_BINDING_PATH` to the `-msvc` file (a real env var overrides
`.cargo/config.toml`; see `ci.yml` and `.project-memory/windows.md`). Generated on Windows
with bindgen 0.73.2 (0.71 in rusty_ffmpeg 0.16.7 gives opaque structs with clang 23), same
options and header list as rusty_ffmpeg's build.rs, against the FFmpeg 8.1.3 source tree
after `scripts/build-ffmpeg` (all headers incl. avfilter/swscale, plus generated avconfig.h):

    cargo run --release --manifest-path scripts/gen-ffmpeg-binding/Cargo.toml -- \
        third_party/ffmpeg/src/ffmpeg-8.1.3 third_party/ffmpeg/binding-ffmpeg-8.1-msvc.rs

Needs LLVM (`winget install LLVM.LLVM`, `LIBCLANG_PATH=C:\Program Files\LLVM\bin`); only to
regenerate, not to build Spindle.
