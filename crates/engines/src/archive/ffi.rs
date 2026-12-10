//! Hand-written libarchive declarations: only what Spindle uses (libarchive >= 3.6).
//! Kept minimal on purpose; the C API is stable. Signatures follow `archive.h`/`archive_entry.h`.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_int, c_long, c_uint, c_void};

#[repr(C)]
pub struct archive {
    _private: [u8; 0],
}

#[repr(C)]
pub struct archive_entry {
    _private: [u8; 0],
}

pub type la_ssize_t = isize;
pub type la_int64_t = i64;
pub type time_t = i64;
/// `__LA_MODE_T`: `mode_t` on Unix, `int` on Windows (MSVC).
#[cfg(unix)]
pub type la_mode_t = c_uint;
#[cfg(windows)]
pub type la_mode_t = c_int;

pub const ARCHIVE_EOF: c_int = 1;
pub const ARCHIVE_OK: c_int = 0;
pub const ARCHIVE_WARN: c_int = -20;
pub const ARCHIVE_FATAL: c_int = -30;

pub const ARCHIVE_FORMAT_RAW: c_int = 0x90000;

pub const AE_IFMT: u32 = 0o170000;
pub const AE_IFREG: u32 = 0o100000;
pub const AE_IFLNK: u32 = 0o120000;
pub const AE_IFDIR: u32 = 0o040000;

pub type archive_read_callback =
    unsafe extern "C" fn(*mut archive, *mut c_void, *mut *const c_void) -> la_ssize_t;
pub type archive_skip_callback = unsafe extern "C" fn(*mut archive, *mut c_void, la_int64_t) -> la_int64_t;
pub type archive_seek_callback =
    unsafe extern "C" fn(*mut archive, *mut c_void, la_int64_t, c_int) -> la_int64_t;
pub type archive_write_callback =
    unsafe extern "C" fn(*mut archive, *mut c_void, *const c_void, usize) -> la_ssize_t;
pub type archive_open_callback = unsafe extern "C" fn(*mut archive, *mut c_void) -> c_int;
pub type archive_close_callback = unsafe extern "C" fn(*mut archive, *mut c_void) -> c_int;
pub type archive_free_callback = unsafe extern "C" fn(*mut archive, *mut c_void) -> c_int;

unsafe extern "C" {
    /// "libarchive 3.7.7 zlib/1.3.1 liblzma/5.6.3 ..." (About screen).
    pub fn archive_version_details() -> *const c_char;
    // reading
    pub fn archive_read_new() -> *mut archive;
    pub fn archive_read_support_filter_none(a: *mut archive) -> c_int;
    pub fn archive_read_support_filter_gzip(a: *mut archive) -> c_int;
    pub fn archive_read_support_filter_bzip2(a: *mut archive) -> c_int;
    pub fn archive_read_support_filter_xz(a: *mut archive) -> c_int;
    pub fn archive_read_support_filter_lzma(a: *mut archive) -> c_int;
    pub fn archive_read_support_filter_zstd(a: *mut archive) -> c_int;
    pub fn archive_read_support_format_zip_seekable(a: *mut archive) -> c_int;
    pub fn archive_read_support_format_7zip(a: *mut archive) -> c_int;
    pub fn archive_read_support_format_rar(a: *mut archive) -> c_int;
    pub fn archive_read_support_format_rar5(a: *mut archive) -> c_int;
    pub fn archive_read_support_format_tar(a: *mut archive) -> c_int;
    pub fn archive_read_support_format_raw(a: *mut archive) -> c_int;
    pub fn archive_read_support_format_iso9660(a: *mut archive) -> c_int;
    pub fn archive_read_support_format_cab(a: *mut archive) -> c_int;
    pub fn archive_read_set_read_callback(a: *mut archive, cb: Option<archive_read_callback>) -> c_int;
    pub fn archive_read_set_skip_callback(a: *mut archive, cb: Option<archive_skip_callback>) -> c_int;
    pub fn archive_read_set_seek_callback(a: *mut archive, cb: Option<archive_seek_callback>) -> c_int;
    pub fn archive_read_set_callback_data(a: *mut archive, data: *mut c_void) -> c_int;
    pub fn archive_read_add_passphrase(a: *mut archive, pass: *const c_char) -> c_int;
    pub fn archive_read_open1(a: *mut archive) -> c_int;
    pub fn archive_read_next_header(a: *mut archive, entry: *mut *mut archive_entry) -> c_int;
    pub fn archive_read_data(a: *mut archive, buf: *mut c_void, len: usize) -> la_ssize_t;
    pub fn archive_read_free(a: *mut archive) -> c_int;

    // writing
    pub fn archive_write_new() -> *mut archive;
    pub fn archive_write_set_format_zip(a: *mut archive) -> c_int;
    pub fn archive_write_set_format_7zip(a: *mut archive) -> c_int;
    pub fn archive_write_set_format_pax_restricted(a: *mut archive) -> c_int;
    pub fn archive_write_add_filter_gzip(a: *mut archive) -> c_int;
    pub fn archive_write_add_filter_zstd(a: *mut archive) -> c_int;
    pub fn archive_write_add_filter_bzip2(a: *mut archive) -> c_int;
    pub fn archive_write_add_filter_xz(a: *mut archive) -> c_int;
    pub fn archive_write_set_format_iso9660(a: *mut archive) -> c_int;
    pub fn archive_write_set_bytes_in_last_block(a: *mut archive, n: c_int) -> c_int;
    pub fn archive_write_set_options(a: *mut archive, opts: *const c_char) -> c_int;
    pub fn archive_write_zip_set_compression_deflate(a: *mut archive) -> c_int;
    pub fn archive_write_zip_set_compression_store(a: *mut archive) -> c_int;
    pub fn archive_write_open2(
        a: *mut archive,
        data: *mut c_void,
        open: Option<archive_open_callback>,
        write: Option<archive_write_callback>,
        close: Option<archive_close_callback>,
        free: Option<archive_free_callback>,
    ) -> c_int;
    pub fn archive_write_header(a: *mut archive, entry: *mut archive_entry) -> c_int;
    pub fn archive_write_data(a: *mut archive, buf: *const c_void, len: usize) -> la_ssize_t;
    pub fn archive_write_finish_entry(a: *mut archive) -> c_int;
    pub fn archive_write_close(a: *mut archive) -> c_int;
    pub fn archive_write_free(a: *mut archive) -> c_int;

    // common
    pub fn archive_error_string(a: *mut archive) -> *const c_char;
    pub fn archive_filter_bytes(a: *mut archive, n: c_int) -> la_int64_t;
    pub fn archive_format(a: *mut archive) -> c_int;

    // entries
    pub fn archive_entry_new() -> *mut archive_entry;
    pub fn archive_entry_free(e: *mut archive_entry);
    pub fn archive_entry_clear(e: *mut archive_entry) -> *mut archive_entry;
    pub fn archive_entry_pathname(e: *mut archive_entry) -> *const c_char;
    pub fn archive_entry_pathname_utf8(e: *mut archive_entry) -> *const c_char;
    pub fn archive_entry_symlink(e: *mut archive_entry) -> *const c_char;
    pub fn archive_entry_symlink_utf8(e: *mut archive_entry) -> *const c_char;
    pub fn archive_entry_hardlink(e: *mut archive_entry) -> *const c_char;
    pub fn archive_entry_hardlink_utf8(e: *mut archive_entry) -> *const c_char;
    pub fn archive_entry_filetype(e: *mut archive_entry) -> la_mode_t;
    pub fn archive_entry_perm(e: *mut archive_entry) -> la_mode_t;
    pub fn archive_entry_size(e: *mut archive_entry) -> la_int64_t;
    pub fn archive_entry_size_is_set(e: *mut archive_entry) -> c_int;
    pub fn archive_entry_mtime(e: *mut archive_entry) -> time_t;
    pub fn archive_entry_is_encrypted(e: *mut archive_entry) -> c_int;
    pub fn archive_entry_set_pathname(e: *mut archive_entry, name: *const c_char);
    pub fn archive_entry_set_pathname_utf8(e: *mut archive_entry, name: *const c_char);
    pub fn archive_entry_set_symlink(e: *mut archive_entry, target: *const c_char);
    pub fn archive_entry_set_symlink_utf8(e: *mut archive_entry, target: *const c_char);
    pub fn archive_entry_set_filetype(e: *mut archive_entry, t: c_uint);
    pub fn archive_entry_set_perm(e: *mut archive_entry, p: la_mode_t);
    pub fn archive_entry_set_size(e: *mut archive_entry, s: la_int64_t);
    pub fn archive_entry_set_mtime(e: *mut archive_entry, t: time_t, ns: c_long);
    // Wide (UTF-16 on Windows) forms: libarchive keeps names as WCS there.
    #[cfg(windows)]
    pub fn archive_entry_pathname_w(e: *mut archive_entry) -> *const u16;
    #[cfg(windows)]
    pub fn archive_entry_symlink_w(e: *mut archive_entry) -> *const u16;
}
