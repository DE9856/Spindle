# Windows dev environment for cargo (same as CI windows-full). Dot-source it:
#   . scripts\win-env.ps1; cargo test --workspace --exclude spindle-fixtures
# Needs: scripts\build-ffmpeg-msvc.cmd run once, vcpkg libs, libvips at C:\vips.
$root = Split-Path -Parent $PSScriptRoot
$ff = "$root\third_party\ffmpeg\install"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$ff\bin;C:\vips\bin;C:\vcpkg\installed\x64-windows\bin;$env:PATH"
$env:CARGO_TARGET_DIR = "$env:USERPROFILE\.spindle-target" # out of OneDrive
$env:FFMPEG_LIBS_DIR = if (Test-Path "$ff\bin\avcodec.lib") { "$ff\bin" } else { "$ff\lib" }
$env:FFMPEG_LINK_MODE = "dynamic"
$env:FFMPEG_BINDING_PATH = "$root\third_party\ffmpeg\binding-ffmpeg-8.1-msvc.rs"
$env:LIBARCHIVE_LIB_DIR = "C:\vcpkg\installed\x64-windows\lib"
$env:RUSTFLAGS = "-L native=C:\vips\lib"
$env:SPINDLE_REQUIRE_LGPL_FFMPEG = "1"
