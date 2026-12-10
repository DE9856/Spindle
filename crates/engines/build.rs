//! Link libarchive (rs-vips links libvips itself).
fn main() {
    // Tests of this crate: same rpath as the binary (see crates/spindle/build.rs).
    let ff = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/ffmpeg/install/lib");
    println!("cargo:rerun-if-changed={}", ff.display());
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    if !windows && let Ok(ff) = ff.canonicalize() {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", ff.display());
    }

    // Fedora: libarchive-devel. Windows: vcpkg's `archive.lib`, folder in LIBARCHIVE_LIB_DIR.
    println!("cargo:rerun-if-env-changed=LIBARCHIVE_LIB_DIR");
    if windows {
        if let Ok(dir) = std::env::var("LIBARCHIVE_LIB_DIR") {
            println!("cargo:rustc-link-search=native={dir}");
        }
        println!("cargo:rustc-link-lib=dylib=archive");
        // rs-vips 0.7 links only libvips on Windows (glib/gobject only on other OSes); the
        // libvips web build ships their import libs next to libvips.lib (RUSTFLAGS -L C:\vips\lib).
        println!("cargo:rustc-link-lib=dylib=libglib-2.0");
        println!("cargo:rustc-link-lib=dylib=libgobject-2.0");
    } else if let Err(e) = pkg_config::Config::new().atleast_version("3.6").probe("libarchive") {
        panic!("libarchive >= 3.6 not found via pkg-config: {e}");
    }
}
