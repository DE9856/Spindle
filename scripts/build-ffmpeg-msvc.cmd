@echo off
rem Local Windows build of the minimal LGPL FFmpeg (same as CI windows-full):
rem MSVC dev environment + MSYS2 bash running scripts/build-ffmpeg with SPINDLE_MSVC=1.
rem Needs: VS Build Tools (C++), MSYS2 at C:\msys64 (make nasm pkgconf diffutils tar xz curl),
rem vcpkg at C:\vcpkg with: "libarchive[bzip2,lz4,lzma,zstd,crypto]" mp3lame opus libvorbis
rem openh264 svt-av1 dav1d libvpl amd-amf (x64-windows).
rem Usage: scripts\build-ffmpeg-msvc.cmd   (extra args, e.g. CONFIGURE_ONLY=1, go to bash env)
setlocal
rem VS 18 (2026) or 17 (2022), Community or Build Tools.
for %%v in (18 2022) do for %%e in (Community BuildTools Professional Enterprise) do (
  if not defined VCVARS if exist "%ProgramFiles%\Microsoft Visual Studio\%%v\%%e\VC\Auxiliary\Build\vcvars64.bat" set "VCVARS=%ProgramFiles%\Microsoft Visual Studio\%%v\%%e\VC\Auxiliary\Build\vcvars64.bat"
)
if not defined VCVARS goto novs
call "%VCVARS%" >nul || exit /b 1
set MSYS2_PATH_TYPE=inherit
set CHERE_INVOKING=1
cd /d "%~dp0.."
C:\msys64\usr\bin\bash -lc "V=C:/vcpkg/installed/x64-windows; export SPINDLE_MSVC=1 PKG_CONFIG_PATH=/c/vcpkg/installed/x64-windows/lib/pkgconfig CONFIGURE_EXTRA=\"--extra-cflags=-I$V/include --extra-ldflags=-LIBPATH:$V/lib\" %*; scripts/build-ffmpeg"
exit /b %ERRORLEVEL%
:novs
echo build-ffmpeg-msvc: vcvars64.bat not found (install VS Build Tools with C++) 1>&2
exit /b 1
