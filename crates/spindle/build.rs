//! Embed the path of the minimal FFmpeg (scripts/build-ffmpeg) so `spindle` never loads the
//! system's FFmpeg, whose libraries have the same names. Windows has no rpath: the DLLs go
//! next to `spindle.exe` (CI copies them; the MSI installs them there).
fn main() {
    let lib = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/ffmpeg/install/lib");
    println!("cargo:rerun-if-changed={}", lib.display());
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    if !windows && let Ok(lib) = lib.canonicalize() {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib.display());
    }
}
