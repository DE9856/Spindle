//! Link libarchive (rs-vips links libvips itself).
fn main() {
    // Fedora: libarchive-devel. Windows (later): vcpkg / prebuilt, set via env in CI.
    if let Err(e) = pkg_config::Config::new().atleast_version("3.6").probe("libarchive") {
        if cfg!(windows) {
            println!("cargo:rustc-link-lib=dylib=archive");
        } else {
            panic!("libarchive >= 3.6 not found via pkg-config: {e}");
        }
    }
}
