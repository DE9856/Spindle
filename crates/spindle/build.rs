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
    if windows && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        delay_load_engines();
    }
}

/// Engine DLLs load on first use, not at process start: menu/CLI/helper runs that never touch
/// an engine skipped ~115 ms of loading (~100 modules) per start (`perf.md`, Windows start-up).
/// Same search order as static imports (exe folder first). A name the binary doesn't import
/// only gives LNK4199; a data import would fail the link (LNK1194), so keep this list to DLLs
/// we call functions in.
fn delay_load_engines() {
    const DLLS: &[&str] = &[
        "archive.dll",
        "libvips-42.dll",
        "libgobject-2.0-0.dll",
        "libglib-2.0-0.dll",
        "avformat-62.dll",
        "avcodec-62.dll",
        "avfilter-11.dll",
        "swscale-9.dll",
        "swresample-6.dll",
        "avutil-60.dll",
        // Slint's window stack: only the app needs these.
        "opengl32.dll",
        "dwrite.dll",
        "uiautomationcore.dll",
        "dwmapi.dll",
        "uxtheme.dll",
        "imm32.dll",
    ];
    for dll in DLLS {
        println!("cargo:rustc-link-arg-bin=spindle=/DELAYLOAD:{dll}");
    }
    println!("cargo:rustc-link-arg-bin=spindle=delayimp.lib");
}
