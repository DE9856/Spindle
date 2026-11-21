//! Embed the path of the minimal FFmpeg (scripts/build-ffmpeg) so `khepri` never loads the
//! system's FFmpeg, whose libraries have the same names.
fn main() {
    let lib = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/ffmpeg/install/lib");
    println!("cargo:rerun-if-changed={}", lib.display());
    if let Ok(lib) = lib.canonicalize() {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib.display());
    }
}
