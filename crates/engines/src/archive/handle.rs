//! Safe wrappers over the libarchive FFI: a reader and a writer driven by Rust I/O callbacks.

use super::ffi::{self, archive, archive_entry};
use crate::{EngineError, Input, Output, io_code};
use spindle_core::{ErrorCode, Format};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ptr;

const READ_BLOCK: usize = 256 * 1024;

fn cstr_opt(p: *const c_char) -> Option<&'static [u8]> {
    // SAFETY: libarchive returns NULL or a NUL-terminated string valid until the next call
    // on the same entry/archive; callers copy it out immediately.
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_bytes())
}

fn error_string(a: *mut archive) -> String {
    // SAFETY: `a` is a live archive handle owned by the caller.
    cstr_opt(unsafe { ffi::archive_error_string(a) })
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_else(|| "unknown libarchive error".into())
}

/// libarchive converts names through the C library's locale. Rust programs run in the "C"
/// locale, where every non-ASCII name fails to convert (7z drops the entry, the pax writer
/// even crashes on the NULL name). Switch *this thread* to a UTF-8 ctype locale; `uselocale`
/// is per-thread, so nothing else in the process is affected.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn utf8_locale() {
    use std::cell::Cell;
    thread_local! { static DONE: Cell<bool> = const { Cell::new(false) }; }
    unsafe extern "C" {
        fn newlocale(mask: c_int, locale: *const c_char, base: *mut c_void) -> *mut c_void;
        fn uselocale(loc: *mut c_void) -> *mut c_void;
    }
    const LC_CTYPE_MASK: c_int = 1; // 1 << LC_CTYPE (0) in glibc
    DONE.with(|done| {
        if !done.get() {
            // SAFETY: newlocale returns NULL on failure (then we keep "C"); the locale object
            // stays alive for the thread's lifetime (deliberately never freed).
            unsafe {
                let loc = newlocale(LC_CTYPE_MASK, c"C.UTF-8".as_ptr(), ptr::null_mut());
                if !loc.is_null() {
                    uselocale(loc);
                }
            }
            done.set(true);
        }
    });
}
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn utf8_locale() {}

/// With a UTF-8 thread locale, "native" names *are* UTF-8: set them directly. (Setting only
/// the UTF-8 form crashes libarchive 3.8's pax writer on non-ASCII names.)
const LOCALE_IS_UTF8: bool = cfg!(all(target_os = "linux", target_env = "gnu"));

// ------------------------------------------------------------------------------------------
// Reading
// ------------------------------------------------------------------------------------------

struct ReadCtx {
    input: Box<dyn Input>,
    buf: Vec<u8>,
    io_error: Option<io::Error>,
}

unsafe extern "C" fn read_cb(_: *mut archive, data: *mut c_void, out: *mut *const c_void) -> ffi::la_ssize_t {
    // SAFETY: `data` is the `ReadCtx` registered in `Reader::open`, alive while the archive is.
    let ctx = unsafe { &mut *data.cast::<ReadCtx>() };
    loop {
        match ctx.input.read(&mut ctx.buf) {
            Ok(n) => {
                // SAFETY: libarchive passes a valid out-pointer.
                unsafe { *out = ctx.buf.as_ptr().cast() };
                return n as ffi::la_ssize_t;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                ctx.io_error = Some(e);
                return ffi::ARCHIVE_FATAL as ffi::la_ssize_t;
            }
        }
    }
}

unsafe extern "C" fn seek_cb(_: *mut archive, data: *mut c_void, off: i64, whence: c_int) -> i64 {
    // SAFETY: as in `read_cb`.
    let ctx = unsafe { &mut *data.cast::<ReadCtx>() };
    let pos = match whence {
        0 => SeekFrom::Start(off.max(0) as u64),
        1 => SeekFrom::Current(off),
        _ => SeekFrom::End(off),
    };
    match ctx.input.seek(pos) {
        Ok(p) => p as i64,
        Err(e) => {
            ctx.io_error = Some(e);
            ffi::ARCHIVE_FATAL as i64
        }
    }
}

unsafe extern "C" fn skip_cb(_: *mut archive, data: *mut c_void, request: i64) -> i64 {
    // SAFETY: as in `read_cb`.
    let ctx = unsafe { &mut *data.cast::<ReadCtx>() };
    match ctx.input.seek(SeekFrom::Current(request)) {
        Ok(_) => request,
        Err(_) => 0, // libarchive falls back to reading
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Hardlink,
    Other,
}

/// One entry header, copied out of libarchive.
#[derive(Debug, Clone)]
pub struct Entry {
    pub path: String,
    pub kind: Kind,
    pub size: Option<u64>,
    pub mtime: i64,
    pub perm: u32,
    pub link: Option<String>,
    pub encrypted: bool,
}

/// UTF-8 name, else the raw bytes (UTF-8 if valid, which is the common case under the C
/// locale; lossy otherwise).
fn entry_string(utf8: *const c_char, raw: *const c_char) -> Option<String> {
    // Windows: names a reader stored as raw bytes (ISO Rock Ridge/Joliet, tar without
    // hdrcharset) get "converted" from the ANSI codepage, garbling UTF-8 names. Raw bytes
    // that are valid UTF-8 are taken as-is (codepage text is almost never valid UTF-8).
    #[cfg(windows)]
    if let Some(s) = cstr_opt(raw).and_then(|b| std::str::from_utf8(b).ok()) {
        return Some(s.to_owned());
    }
    if let Some(b) = cstr_opt(utf8) {
        return Some(String::from_utf8_lossy(b).into_owned());
    }
    cstr_opt(raw).map(|b| String::from_utf8_lossy(b).into_owned())
}

pub struct Reader {
    a: *mut archive,
    /// Heap-allocated so its address stays fixed for the callbacks.
    ctx: Box<ReadCtx>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        if !self.a.is_null() {
            // SAFETY: `a` came from archive_read_new and is freed exactly once (nulled after).
            unsafe { ffi::archive_read_free(self.a) };
            self.a = ptr::null_mut();
        }
    }
}

impl Reader {
    /// Open `input` accepting only `format` (and the compression filters it can carry).
    /// External-program fallbacks are refused: a WARN from a `support_*` call means
    /// libarchive would exec a helper binary.
    pub fn open(input: Box<dyn Input>, format: Format, password: Option<&str>) -> Result<Self, EngineError> {
        utf8_locale();
        // SAFETY: plain constructor.
        let a = unsafe { ffi::archive_read_new() };
        if a.is_null() {
            return Err(EngineError::new(ErrorCode::IoError, "archive_read_new failed"));
        }
        let mut r = Reader { a, ctx: Box::new(ReadCtx { input, buf: vec![0; READ_BLOCK], io_error: None }) };
        type Support = unsafe extern "C" fn(*mut archive) -> c_int;
        let mut supports: Vec<(Support, &str)> = Vec::new();
        use Format::*;
        match format {
            Zip => supports.push((ffi::archive_read_support_format_zip_seekable, "zip")),
            SevenZ => supports.push((ffi::archive_read_support_format_7zip, "7zip")),
            Rar => {
                supports.push((ffi::archive_read_support_format_rar, "rar"));
                supports.push((ffi::archive_read_support_format_rar5, "rar5"));
            }
            Iso => supports.push((ffi::archive_read_support_format_iso9660, "iso9660")),
            Cab => supports.push((ffi::archive_read_support_format_cab, "cab")),
            Tar => supports.push((ffi::archive_read_support_format_tar, "tar")),
            Gzip | Bzip2 | Xz | Zstd => {
                supports.push((ffi::archive_read_support_format_tar, "tar"));
                supports.push((ffi::archive_read_support_format_raw, "raw"));
                supports.push(match format {
                    Gzip => (ffi::archive_read_support_filter_gzip, "gzip"),
                    Bzip2 => (ffi::archive_read_support_filter_bzip2, "bzip2"),
                    Xz => (ffi::archive_read_support_filter_xz, "xz"),
                    _ => (ffi::archive_read_support_filter_zstd, "zstd"),
                });
                if format == Xz {
                    supports.push((ffi::archive_read_support_filter_lzma, "lzma"));
                }
            }
            other => {
                return Err(EngineError::new(
                    ErrorCode::UnsupportedFormat,
                    format!("{other:?} is not an archive"),
                ));
            }
        }
        supports.push((ffi::archive_read_support_filter_none, "none"));
        for (f, name) in supports {
            // SAFETY: valid handle; support functions only register handlers.
            let rc = unsafe { f(a) };
            if rc != ffi::ARCHIVE_OK {
                return Err(EngineError::new(
                    ErrorCode::EngineMissing,
                    format!("libarchive has no built-in {name} support (would need an external program)"),
                ));
            }
        }
        if let Some(pw) = password {
            let pw = CString::new(pw)
                .map_err(|_| EngineError::new(ErrorCode::PasswordRequired, "NUL in password"))?;
            // SAFETY: libarchive copies the passphrase.
            unsafe { ffi::archive_read_add_passphrase(a, pw.as_ptr()) };
        }
        let data: *mut ReadCtx = &mut *r.ctx;
        // SAFETY: the callbacks match libarchive's typedefs. `data` points into the Box owned
        // by `r`; Drop frees `a` before the Box is dropped, so no callback sees a dangling ctx.
        let rc = unsafe {
            ffi::archive_read_set_read_callback(a, Some(read_cb));
            ffi::archive_read_set_seek_callback(a, Some(seek_cb));
            ffi::archive_read_set_skip_callback(a, Some(skip_cb));
            ffi::archive_read_set_callback_data(a, data.cast());
            ffi::archive_read_open1(a)
        };
        if rc < ffi::ARCHIVE_WARN {
            return Err(r.error(ErrorCode::CorruptFile, "open"));
        }
        Ok(r)
    }

    /// Build an error, preferring a recorded I/O error and recognising password failures.
    pub fn error(&mut self, default: ErrorCode, what: &str) -> EngineError {
        if let Some(e) = self.ctx.io_error.take() {
            return EngineError::new(io_code(&e), format!("{what}: {e}"));
        }
        let msg = error_string(self.a);
        let code = if msg.to_ascii_lowercase().contains("passphrase") {
            ErrorCode::PasswordRequired
        } else {
            default
        };
        EngineError::new(code, format!("{what}: {msg}"))
    }

    pub fn next_entry(&mut self) -> Result<Option<Entry>, EngineError> {
        let mut e: *mut archive_entry = ptr::null_mut();
        // SAFETY: valid handle and out-pointer.
        let rc = unsafe { ffi::archive_read_next_header(self.a, &mut e) };
        if rc == ffi::ARCHIVE_EOF {
            return Ok(None);
        }
        if rc < ffi::ARCHIVE_WARN || e.is_null() {
            return Err(self.error(ErrorCode::CorruptFile, "read header"));
        }
        // SAFETY: `e` is valid until the next header call; everything is copied out here.
        unsafe {
            let path = entry_string(ffi::archive_entry_pathname_utf8(e), ffi::archive_entry_pathname(e))
                .unwrap_or_default();
            let hardlink = entry_string(ffi::archive_entry_hardlink_utf8(e), ffi::archive_entry_hardlink(e));
            let ftype = ffi::archive_entry_filetype(e) as u32 & ffi::AE_IFMT;
            let kind = if hardlink.is_some() {
                Kind::Hardlink
            } else {
                match ftype {
                    ffi::AE_IFREG => Kind::File,
                    ffi::AE_IFDIR => Kind::Dir,
                    ffi::AE_IFLNK => Kind::Symlink,
                    _ => Kind::Other,
                }
            };
            let link = match kind {
                Kind::Hardlink => hardlink,
                Kind::Symlink => {
                    entry_string(ffi::archive_entry_symlink_utf8(e), ffi::archive_entry_symlink(e))
                }
                _ => None,
            };
            let size =
                (ffi::archive_entry_size_is_set(e) != 0).then(|| ffi::archive_entry_size(e).max(0) as u64);
            Ok(Some(Entry {
                path,
                kind,
                size,
                mtime: ffi::archive_entry_mtime(e),
                perm: ffi::archive_entry_perm(e) as u32,
                link,
                encrypted: ffi::archive_entry_is_encrypted(e) != 0,
            }))
        }
    }

    /// Read the current entry's data; 0 = end of entry.
    pub fn read_data(&mut self, buf: &mut [u8]) -> Result<usize, EngineError> {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        let n = unsafe { ffi::archive_read_data(self.a, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(self.error(ErrorCode::CorruptFile, "read data"));
        }
        Ok(n as usize)
    }

    /// Compressed bytes consumed from the input so far.
    pub fn consumed(&self) -> u64 {
        // SAFETY: valid handle; -1 = the raw input.
        unsafe { ffi::archive_filter_bytes(self.a, -1) }.max(0) as u64
    }

    /// True if libarchive fell back to the raw format (a single compressed file, no tar).
    pub fn is_raw(&self) -> bool {
        // SAFETY: valid handle.
        (unsafe { ffi::archive_format(self.a) }) == ffi::ARCHIVE_FORMAT_RAW
    }

    /// Close and hand the input back (for a second pass).
    pub fn into_input(mut self) -> Box<dyn Input> {
        // SAFETY: free first so no callback can run afterwards; Drop then skips the null handle.
        unsafe { ffi::archive_read_free(self.a) };
        self.a = ptr::null_mut();
        let empty = ReadCtx { input: Box::new(io::Cursor::new(Vec::new())), buf: Vec::new(), io_error: None };
        std::mem::replace(&mut self.ctx, Box::new(empty)).input
    }
}

// ------------------------------------------------------------------------------------------
// Writing
// ------------------------------------------------------------------------------------------

struct WriteCtx {
    output: Box<dyn Output>,
    io_error: Option<io::Error>,
}

unsafe extern "C" fn write_cb(
    _: *mut archive,
    data: *mut c_void,
    buf: *const c_void,
    len: usize,
) -> ffi::la_ssize_t {
    // SAFETY: `data` is the `WriteCtx` registered in `Writer::new`; `buf` has `len` bytes.
    let ctx = unsafe { &mut *data.cast::<WriteCtx>() };
    let bytes = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) };
    match ctx.output.write_all(bytes) {
        Ok(()) => len as ffi::la_ssize_t,
        Err(e) => {
            ctx.io_error = Some(e);
            -1
        }
    }
}

pub struct Writer {
    a: *mut archive,
    ctx: Box<WriteCtx>,
    entry: *mut archive_entry,
}

impl Drop for Writer {
    fn drop(&mut self) {
        // SAFETY: both handles are owned and freed once. archive_write_free also closes.
        unsafe {
            ffi::archive_entry_free(self.entry);
            ffi::archive_write_free(self.a);
        }
    }
}

/// What to put in an archive entry header.
pub struct NewEntry<'a> {
    /// Raw name bytes (UTF-8 where the OS allows; always '/'-separated).
    pub path: &'a [u8],
    pub utf8: bool,
    pub kind: Kind,
    pub size: u64,
    pub perm: u32,
    pub mtime: i64,
    pub link: Option<&'a [u8]>,
}

impl Writer {
    pub fn new(
        format: &str,
        filter: Option<&str>,
        options: &str,
        output: Box<dyn Output>,
    ) -> Result<Self, EngineError> {
        utf8_locale();
        // SAFETY: constructors.
        let (a, entry) = unsafe { (ffi::archive_write_new(), ffi::archive_entry_new()) };
        let mut w = Writer { a, ctx: Box::new(WriteCtx { output, io_error: None }), entry };
        if a.is_null() || entry.is_null() {
            return Err(EngineError::new(ErrorCode::IoError, "archive_write_new failed"));
        }
        // SAFETY: valid handle for all setup calls.
        let rc = unsafe {
            match format {
                "zip" => ffi::archive_write_set_format_zip(a),
                "7zip" => ffi::archive_write_set_format_7zip(a),
                "iso9660" => ffi::archive_write_set_format_iso9660(a),
                _ => ffi::archive_write_set_format_pax_restricted(a),
            }
        };
        if rc != ffi::ARCHIVE_OK {
            return Err(w.error(ErrorCode::EngineMissing, "set format"));
        }
        if let Some(f) = filter {
            // SAFETY: valid handle.
            let rc = unsafe {
                match f {
                    "gzip" => ffi::archive_write_add_filter_gzip(a),
                    "bzip2" => ffi::archive_write_add_filter_bzip2(a),
                    "xz" => ffi::archive_write_add_filter_xz(a),
                    _ => ffi::archive_write_add_filter_zstd(a),
                }
            };
            if rc != ffi::ARCHIVE_OK {
                return Err(w.error(
                    ErrorCode::EngineMissing,
                    &format!("no built-in {f} (would need external program)"),
                ));
            }
        }
        if !options.is_empty() {
            let opts = CString::new(options).expect("static options");
            // SAFETY: valid handle and string.
            if unsafe { ffi::archive_write_set_options(a, opts.as_ptr()) } != ffi::ARCHIVE_OK {
                return Err(w.error(ErrorCode::EngineMissing, &format!("options `{options}`")));
            }
        }
        // No zero padding after the last block: it breaks zstd readers ("unknown frame
        // descriptor") and wastes up to 10 KB per archive.
        // SAFETY: valid handle.
        unsafe { ffi::archive_write_set_bytes_in_last_block(a, 1) };
        let data: *mut WriteCtx = &mut *w.ctx;
        // SAFETY: callback matches the typedef; ctx lives as long as `w`.
        if unsafe { ffi::archive_write_open2(a, data.cast(), None, Some(write_cb), None, None) }
            != ffi::ARCHIVE_OK
        {
            return Err(w.error(ErrorCode::IoError, "open"));
        }
        Ok(w)
    }

    fn error(&mut self, default: ErrorCode, what: &str) -> EngineError {
        if let Some(e) = self.ctx.io_error.take() {
            return EngineError::new(io_code(&e), format!("{what}: {e}"));
        }
        EngineError::new(default, format!("{what}: {}", error_string(self.a)))
    }

    /// ZIP only: store (no compression) for the next entry, or deflate.
    pub fn zip_store(&mut self, store: bool) {
        // SAFETY: valid handle; only meaningful for the zip format.
        unsafe {
            if store {
                ffi::archive_write_zip_set_compression_store(self.a);
            } else {
                ffi::archive_write_zip_set_compression_deflate(self.a);
            }
        }
    }

    pub fn header(&mut self, e: &NewEntry) -> Result<(), EngineError> {
        let name = CString::new(e.path).map_err(|_| EngineError::new(ErrorCode::PathError, "NUL in name"))?;
        let link = e
            .link
            .map(CString::new)
            .transpose()
            .map_err(|_| EngineError::new(ErrorCode::PathError, "NUL in link"))?;
        let ftype = match e.kind {
            Kind::Dir => ffi::AE_IFDIR,
            Kind::Symlink => ffi::AE_IFLNK,
            _ => ffi::AE_IFREG,
        };
        // SAFETY: `entry` is owned; strings are copied by libarchive.
        let rc = unsafe {
            let en = ffi::archive_entry_clear(self.entry);
            if e.utf8 && !LOCALE_IS_UTF8 {
                ffi::archive_entry_set_pathname_utf8(en, name.as_ptr());
            } else {
                ffi::archive_entry_set_pathname(en, name.as_ptr());
            }
            ffi::archive_entry_set_filetype(en, ftype);
            ffi::archive_entry_set_perm(en, e.perm as ffi::la_mode_t);
            ffi::archive_entry_set_mtime(en, e.mtime, 0);
            ffi::archive_entry_set_size(en, if e.kind == Kind::File { e.size as i64 } else { 0 });
            match &link {
                Some(l) if e.utf8 && !LOCALE_IS_UTF8 => ffi::archive_entry_set_symlink_utf8(en, l.as_ptr()),
                Some(l) => ffi::archive_entry_set_symlink(en, l.as_ptr()),
                None => {}
            }
            // A name the locale can't represent leaves NULL here, and some writers would
            // dereference it. Refuse instead of crashing. On Windows the narrow form is the
            // ANSI codepage (NULL for Hindi, emoji...) but writers convert from the wide form.
            #[cfg(windows)]
            let (name_set, link_set) =
                (!ffi::archive_entry_pathname_w(en).is_null(), !ffi::archive_entry_symlink_w(en).is_null());
            #[cfg(not(windows))]
            let (name_set, link_set) =
                (!ffi::archive_entry_pathname(en).is_null(), !ffi::archive_entry_symlink(en).is_null());
            if !name_set || (link.is_some() && !link_set) {
                return Err(EngineError::new(
                    ErrorCode::PathError,
                    format!("can't encode name `{}`", String::from_utf8_lossy(e.path)),
                ));
            }
            ffi::archive_write_header(self.a, en)
        };
        if rc < ffi::ARCHIVE_WARN {
            return Err(self.error(ErrorCode::IoError, "write header"));
        }
        Ok(())
    }

    pub fn data(&mut self, mut buf: &[u8]) -> Result<(), EngineError> {
        while !buf.is_empty() {
            // SAFETY: valid buffer.
            let n = unsafe { ffi::archive_write_data(self.a, buf.as_ptr().cast(), buf.len()) };
            if n <= 0 {
                return Err(self.error(ErrorCode::IoError, "write data"));
            }
            buf = &buf[n as usize..];
        }
        Ok(())
    }

    pub fn finish_entry(&mut self) -> Result<(), EngineError> {
        // SAFETY: valid handle.
        if unsafe { ffi::archive_write_finish_entry(self.a) } < ffi::ARCHIVE_WARN {
            return Err(self.error(ErrorCode::IoError, "finish entry"));
        }
        Ok(())
    }

    /// Write the trailer / central directory. Must succeed for a valid archive.
    pub fn close(mut self) -> Result<(), EngineError> {
        // SAFETY: valid handle; Drop still frees it.
        if unsafe { ffi::archive_write_close(self.a) } != ffi::ARCHIVE_OK {
            return Err(self.error(ErrorCode::IoError, "close"));
        }
        self.ctx.output.flush().map_err(|e| EngineError::new(io_code(&e), e.to_string()))
    }
}
