# FFmpeg bindings (vendored)

`binding-ffmpeg-8.1.rs` is the pre-generated bindgen output shipped in
`rusty_ffmpeg` 0.17.0+ffmpeg.8.1 (MIT, see `LICENSE-rusty_ffmpeg`).

Why: `rsmpeg` 0.18 depends on `rusty_ffmpeg` 0.16.7, which runs bindgen at build time.
With the system clang 22 that produces opaque structs (`AVFormatContext { _address: u8 }`)
and the build fails. `.cargo/config.toml` sets `FFMPEG_BINDING_PATH` so 0.16.7 uses this
file instead. Valid for FFmpeg 8.x (libavformat 62); replace when moving to another major.
