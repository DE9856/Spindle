//! Link libarchive (rs-vips links libvips itself).
fn main() {
    // Tests of this crate: same rpath as the binary (see crates/khepri/build.rs).
    let ff = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/ffmpeg/install/lib");
    println!("cargo:rerun-if-changed={}", ff.display());
    if let Ok(ff) = ff.canonicalize() {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", ff.display());
    }

    // Fedora: libarchive-devel. Windows (later): vcpkg / prebuilt, set via env in CI.
    if let Err(e) = pkg_config::Config::new().atleast_version("3.6").probe("libarchive") {
        if cfg!(windows) {
            println!("cargo:rustc-link-lib=dylib=archive");
        } else {
            panic!("libarchive >= 3.6 not found via pkg-config: {e}");
        }
    }
}
