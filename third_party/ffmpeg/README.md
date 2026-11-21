# FFmpeg

## Minimal LGPL build (`scripts/build-ffmpeg`)
Khepri ships against its own FFmpeg: shared libraries, LGPL 2.1+, only the demuxers, muxers,
codecs, parsers and bitstream filters the engines use (lists in the script). Fedora's/RPM
Fusion's FFmpeg is a GPL build with everything enabled: ~230 extra libraries and ~50 ms at
every start. Build once (needs nasm, lame-devel, opus-devel, libvorbis-devel):

    scripts/build-ffmpeg

It installs to `install/` (git-ignored). `.cargo/config.toml` puts its pkg-config folder
first and the build scripts embed an rpath. Without it, builds fall back to the system FFmpeg.
CI sets `KHEPRI_REQUIRE_LGPL_FFMPEG=1` so a test fails if a non-LGPL FFmpeg was linked.

## Bindings (vendored)
`binding-ffmpeg-8.1.rs` is the pre-generated bindgen output shipped in
`rusty_ffmpeg` 0.17.0+ffmpeg.8.1 (MIT, see `LICENSE-rusty_ffmpeg`).

Why: `rsmpeg` 0.18 depends on `rusty_ffmpeg` 0.16.7, which runs bindgen at build time.
With the system clang 22 that produces opaque structs (`AVFormatContext { _address: u8 }`)
and the build fails. `.cargo/config.toml` sets `FFMPEG_BINDING_PATH` so 0.16.7 uses this
file instead. Valid for FFmpeg 8.x (libavformat 62); replace when moving to another major.
