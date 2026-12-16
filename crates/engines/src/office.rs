//! Office documents through the installed Microsoft Office (phase 6, `PLAN.md` step 6):
//! Word, Excel and PowerPoint driven over COM with late-bound `IDispatch` (no type library
//! at build time). One [`Session`] per app lives in `spindle --worker --office <app>`, which
//! keeps it warm between jobs.
//!
//! Safety (`PLAN.md`): Office opens a copy in the job's scratch folder, read-only, never in
//! recent files; macros are force-disabled (`AutomationSecurity`), alerts are off, and a
//! dummy open password makes protected files fail instead of showing a password dialog. A
//! dialog that still appears is a hang: the helper's timeout kills the host, and with it the
//! Office process it started (adopted into the host's Job Object).

#[cfg(not(windows))]
use crate::EngineError;
use spindle_core::{ErrorCode, Format, OfficeApp};
#[cfg(not(windows))]
use std::path::Path;

/// The password tried on every open: protected files fail with a password error instead of
/// asking. A real document with exactly this password would open; that's acceptable.
pub const DUMMY_PASSWORD: &str = "spindle-no-password-7f3a";

/// Whether this build drives `app`: Microsoft Office over COM on Windows. LibreOffice comes
/// with `PLAN.md` step 7.
pub fn built_for(app: OfficeApp) -> bool {
    cfg!(windows) && app != OfficeApp::LibreOffice
}

/// Formats Office writes for `target` in `app`'s save call, or None (not a pair it does).
/// Word: wdFormat*, Excel: xlFileFormat, PowerPoint: ppSaveAs*. PDF goes through
/// `ExportAsFixedFormat` in Word and Excel (the codes here are for SaveAs).
pub fn save_format(app: OfficeApp, target: Format) -> Option<i32> {
    use Format::*;
    match (app, target) {
        (OfficeApp::Word, Pdf) => Some(17),
        (OfficeApp::Word, Docx) => Some(16),
        (OfficeApp::Word, Odt) => Some(23),
        (OfficeApp::Word, Rtf) => Some(6),
        (OfficeApp::Excel, Pdf) => Some(57),
        (OfficeApp::Excel, Xlsx) => Some(51),
        (OfficeApp::Excel, Ods) => Some(60),
        (OfficeApp::PowerPoint, Pdf) => Some(32),
        (OfficeApp::PowerPoint, Pptx) => Some(24),
        (OfficeApp::PowerPoint, Odp) => Some(35),
        _ => None,
    }
}

/// Encrypted OOXML (DOCX/XLSX/PPTX with a password) is an OLE2 compound file, not a ZIP.
/// Checked before Office sees the file: no dialog, a clear `password_required`.
pub fn is_encrypted_ooxml(format: Format, head: &[u8]) -> bool {
    const OLE2: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    matches!(format, Format::Docx | Format::Xlsx | Format::Pptx) && head.starts_with(OLE2)
}

/// Map an Office error to a code: password prompts, else the file couldn't be opened.
pub fn classify_open_error(description: &str, wcode: u16) -> ErrorCode {
    let d = description.to_lowercase();
    // Word 5408 "The password is incorrect"; Excel/PowerPoint say "password" in the text.
    if wcode == 5408 || d.contains("password") || d.contains("encrypted") {
        ErrorCode::PasswordRequired
    } else {
        ErrorCode::CorruptFile
    }
}

#[cfg(windows)]
pub use com::Session;

#[cfg(not(windows))]
/// No Microsoft Office outside Windows (LibreOffice comes in step 7).
pub struct Session;

#[cfg(not(windows))]
impl Session {
    pub fn start(app: OfficeApp) -> Result<Session, EngineError> {
        Err(EngineError::new(ErrorCode::EngineMissing, format!("{} needs Windows", app.label())))
    }
    pub fn pid(&self) -> Option<u32> {
        None
    }
    pub fn owned(&self) -> bool {
        false
    }
    pub fn convert(&mut self, _input: &Path, _target: Format, _out: &Path) -> Result<(), EngineError> {
        unreachable!()
    }
    pub fn quit(self) {}
}

#[cfg(windows)]
mod com {
    use super::{DUMMY_PASSWORD, classify_open_error, save_format};
    use crate::EngineError;
    use spindle_core::{ErrorCode, Format, OfficeApp};
    use std::mem::ManuallyDrop;
    use std::path::Path;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Com::{
        CLSCTX_LOCAL_SERVER, CLSIDFromProgID, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        DISPATCH_FLAGS, DISPATCH_METHOD, DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS, EXCEPINFO,
        IDispatch,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Ole::DISPID_PROPERTYPUT;
    use windows::Win32::System::Variant::VARIANT;
    use windows::core::{GUID, HSTRING, PCWSTR};

    /// en-US: argument names and numbers are parsed the same whatever Office's UI language.
    const LCID: u32 = 0x0409;

    /// A COM error with Office's own message, if it gave one.
    struct ComError {
        description: String,
        wcode: u16,
        hresult: windows::core::HRESULT,
    }

    impl ComError {
        fn text(&self) -> String {
            if self.description.is_empty() {
                format!("{:#010x}", self.hresult.0)
            } else {
                self.description.trim().to_owned()
            }
        }
    }

    impl From<windows::core::Error> for ComError {
        fn from(e: windows::core::Error) -> Self {
            ComError { description: e.message(), wcode: 0, hresult: e.code() }
        }
    }

    fn engine_err(what: &str, e: ComError) -> EngineError {
        EngineError::new(ErrorCode::EngineMissing, format!("{what}: {}", e.text()))
    }

    /// The Office process went away mid-call (crashed or killed): `worker_crash`, so the
    /// host exits and the helper retries the job once with a fresh Office.
    fn office_gone(e: &ComError) -> bool {
        // RPC_E_DISCONNECTED, RPC_S_SERVER_UNAVAILABLE, RPC_S_CALL_FAILED, CO_E_OBJNOTCONNECTED
        matches!(e.hresult.0 as u32, 0x8001_0108 | 0x8007_06BA | 0x8007_06BE | 0x8004_01FD)
    }

    /// Late-bound calls on an `IDispatch`, arguments by name.
    struct Disp(IDispatch);

    impl Disp {
        fn ids(&self, names: &[&str]) -> Result<Vec<i32>, ComError> {
            let wide: Vec<HSTRING> = names.iter().map(|n| HSTRING::from(*n)).collect();
            let ptrs: Vec<PCWSTR> = wide.iter().map(|h| PCWSTR(h.as_ptr())).collect();
            let mut ids = vec![0i32; names.len()];
            // SAFETY: `ptrs` and `ids` hold `names.len()` entries; the strings outlive the call.
            unsafe {
                self.0.GetIDsOfNames(
                    &GUID::zeroed(),
                    ptrs.as_ptr(),
                    names.len() as u32,
                    LCID,
                    ids.as_mut_ptr(),
                )?
            };
            Ok(ids)
        }

        fn invoke(
            &self,
            name: &str,
            flags: DISPATCH_FLAGS,
            args: Vec<(&str, VARIANT)>,
        ) -> Result<VARIANT, ComError> {
            let put = flags == DISPATCH_PROPERTYPUT;
            let mut names = vec![name];
            if !put {
                names.extend(args.iter().map(|(n, _)| *n));
            }
            let ids = self.ids(&names)?;
            let mut values: Vec<VARIANT> = args.into_iter().map(|(_, v)| v).collect();
            // Named arguments: `rgvarg[i]` goes with `rgdispidNamedArgs[i]`. A property put
            // passes its value as the one named argument DISPID_PROPERTYPUT.
            let mut named: Vec<i32> = if put { vec![DISPID_PROPERTYPUT] } else { ids[1..].to_vec() };
            let params = DISPPARAMS {
                rgvarg: values.as_mut_ptr(),
                rgdispidNamedArgs: named.as_mut_ptr(),
                cArgs: values.len() as u32,
                cNamedArgs: named.len() as u32,
            };
            let mut result = VARIANT::default();
            let mut info = EXCEPINFO::default();
            // SAFETY: arrays sized as stated and alive for the call; out-pointers valid.
            let r = unsafe {
                self.0.Invoke(
                    ids[0],
                    &GUID::zeroed(),
                    LCID,
                    flags,
                    &params,
                    Some(&mut result),
                    Some(&mut info),
                    None,
                )
            };
            // SAFETY: Invoke filled (or left empty) these BSTRs; we own them now.
            let (description, _source, _help) = unsafe {
                (
                    ManuallyDrop::take(&mut info.bstrDescription),
                    ManuallyDrop::take(&mut info.bstrSource),
                    ManuallyDrop::take(&mut info.bstrHelpFile),
                )
            };
            match r {
                Ok(()) => Ok(result),
                Err(e) => Err(ComError {
                    description: if description.is_empty() { e.message() } else { description.to_string() },
                    wcode: info.wCode,
                    hresult: e.code(),
                }),
            }
        }

        fn get(&self, name: &str) -> Result<VARIANT, ComError> {
            self.invoke(name, DISPATCH_PROPERTYGET, Vec::new())
        }

        fn get_obj(&self, name: &str) -> Result<Disp, ComError> {
            let v = self.get(name)?;
            Ok(Disp(IDispatch::try_from(&v)?))
        }

        fn put(&self, name: &str, value: impl Into<VARIANT>) -> Result<(), ComError> {
            self.invoke(name, DISPATCH_PROPERTYPUT, vec![("", value.into())]).map(|_| ())
        }

        fn call(&self, name: &str, args: Vec<(&str, VARIANT)>) -> Result<VARIANT, ComError> {
            self.invoke(name, DISPATCH_METHOD, args)
        }

        fn call_obj(&self, name: &str, args: Vec<(&str, VARIANT)>) -> Result<Disp, ComError> {
            let v = self.call(name, args)?;
            Ok(Disp(IDispatch::try_from(&v)?))
        }
    }

    fn v(x: impl Into<VARIANT>) -> VARIANT {
        x.into()
    }

    fn path_str(p: &Path) -> Result<String, EngineError> {
        p.to_str()
            .map(str::to_owned)
            .ok_or_else(|| EngineError::new(ErrorCode::PathError, "scratch path is not valid Unicode"))
    }

    /// PIDs of running processes named `exe` (case-insensitive).
    fn pids_named(exe: &str) -> Vec<u32> {
        let mut out = Vec::new();
        // SAFETY: snapshot closed below; entry sized as the API expects.
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
            let mut e = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut more = Process32FirstW(snap, &mut e).is_ok();
            while more {
                let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
                if String::from_utf16_lossy(&e.szExeFile[..len]).eq_ignore_ascii_case(exe) {
                    out.push(e.th32ProcessID);
                }
                more = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        out
    }

    /// One running Office app. Not `Send`: COM objects stay on the thread that made them.
    pub struct Session {
        app: OfficeApp,
        disp: Disp,
        pid: Option<u32>,
        owned: bool,
        /// Settings changed on someone else's PowerPoint, restored on [`Session::quit`].
        restore: Vec<(&'static str, VARIANT)>,
    }

    impl Session {
        /// Start `app` hidden, macros and alerts off. Word and Excel always get a new
        /// instance; PowerPoint has only one: if the user's is running we share it, never
        /// quit it and never touch their open files.
        pub fn start(app: OfficeApp) -> Result<Session, EngineError> {
            let (progid, exe) = match app {
                OfficeApp::Word => ("Word.Application", "WINWORD.EXE"),
                OfficeApp::Excel => ("Excel.Application", "EXCEL.EXE"),
                OfficeApp::PowerPoint => ("PowerPoint.Application", "POWERPNT.EXE"),
                OfficeApp::LibreOffice => {
                    return Err(EngineError::new(
                        ErrorCode::EngineMissing,
                        "LibreOffice isn't driven over COM",
                    ));
                }
            };
            // SAFETY: once per thread; this thread only runs Office calls.
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
                .ok()
                .map_err(|e| engine_err("COM", e.into()))?;
            let before = pids_named(exe);
            // SAFETY: plain COM activation calls.
            let disp: IDispatch = unsafe {
                let clsid =
                    CLSIDFromProgID(&HSTRING::from(progid)).map_err(|e| engine_err(progid, e.into()))?;
                CoCreateInstance(&clsid, None, CLSCTX_LOCAL_SERVER)
                    .map_err(|e| engine_err(progid, e.into()))?
            };
            let new: Vec<u32> = pids_named(exe).into_iter().filter(|p| !before.contains(p)).collect();
            let disp = Disp(disp);
            // Exactly one new process is ours. None new: we joined a running instance
            // (PowerPoint). It is the user's if it shows a window or has files open: leave it
            // alone. Hidden with nothing open, it's a leftover automation instance: ours now.
            let (pid, owned) = match new.as_slice() {
                [p] => (Some(*p), true),
                [] => {
                    let visible =
                        disp.get("Visible").ok().and_then(|v| i32::try_from(&v).ok()).unwrap_or(-1) != 0;
                    let open = disp
                        .get_obj("Presentations")
                        .and_then(|p| p.get("Count"))
                        .ok()
                        .and_then(|v| i32::try_from(&v).ok())
                        .unwrap_or(1);
                    (before.first().copied(), before.len() == 1 && !visible && open == 0)
                }
                _ => (None, true),
            };
            let mut s = Session { app, disp, pid, owned, restore: Vec::new() };
            s.configure().map_err(|e| engine_err(&format!("{} settings", app.label()), e))?;
            Ok(s)
        }

        fn configure(&mut self) -> Result<(), ComError> {
            let d = &self.disp;
            // msoAutomationSecurityForceDisable: no macro runs in files we open.
            let settings: Vec<(&'static str, VARIANT)> = match self.app {
                OfficeApp::Word => vec![
                    ("Visible", v(false)),
                    ("DisplayAlerts", v(0i32)), // wdAlertsNone
                    ("AutomationSecurity", v(3i32)),
                    ("ScreenUpdating", v(false)),
                ],
                OfficeApp::Excel => vec![
                    ("Visible", v(false)),
                    ("DisplayAlerts", v(false)),
                    ("AutomationSecurity", v(3i32)),
                    ("ScreenUpdating", v(false)),
                    ("EnableEvents", v(false)),
                    ("AskToUpdateLinks", v(false)),
                    ("Interactive", v(false)),
                ],
                // PowerPoint refuses Visible = false; files open without a window instead.
                OfficeApp::PowerPoint => vec![
                    ("DisplayAlerts", v(1i32)), // ppAlertsNone
                    ("AutomationSecurity", v(3i32)),
                ],
                OfficeApp::LibreOffice => Vec::new(),
            };
            for (name, value) in settings {
                if !self.owned {
                    self.restore.push((name, d.get(name)?));
                }
                d.put(name, value)?;
            }
            Ok(())
        }

        /// The Office process, if known, and whether we started it (only then may the
        /// helper kill it).
        pub fn pid(&self) -> Option<u32> {
            self.pid
        }

        pub fn owned(&self) -> bool {
            self.owned
        }

        /// Open `input` (a scratch copy with the right extension) read-only and write
        /// `target` to `out` (in scratch, with the target's extension).
        pub fn convert(&mut self, input: &Path, target: Format, out: &Path) -> Result<(), EngineError> {
            let code = save_format(self.app, target).ok_or_else(|| {
                EngineError::new(
                    ErrorCode::UnsupportedFormat,
                    format!("{} can't write {}", self.app.label(), target.ext()),
                )
            })?;
            let (inp, outp) = (path_str(input)?, path_str(out)?);
            let open_failed = |e: ComError| {
                let code = if office_gone(&e) {
                    ErrorCode::WorkerCrash
                } else {
                    classify_open_error(&e.description, e.wcode)
                };
                EngineError::new(code, format!("open: {}", e.text()))
            };
            let save_failed = |e: ComError| {
                let code = if office_gone(&e) { ErrorCode::WorkerCrash } else { ErrorCode::CorruptFile };
                EngineError::new(code, format!("save: {}", e.text()))
            };
            let d = &self.disp;
            match self.app {
                OfficeApp::Word => {
                    let docs = d.get_obj("Documents").map_err(open_failed)?;
                    let doc = docs
                        .call_obj(
                            "Open",
                            vec![
                                ("FileName", v(inp.as_str())),
                                ("ConfirmConversions", v(false)),
                                ("ReadOnly", v(true)),
                                ("AddToRecentFiles", v(false)),
                                ("PasswordDocument", v(DUMMY_PASSWORD)),
                                ("PasswordTemplate", v(DUMMY_PASSWORD)),
                                ("Revert", v(false)),
                                ("Visible", v(false)),
                                ("OpenAndRepair", v(false)),
                                ("NoEncodingDialog", v(true)),
                            ],
                        )
                        .map_err(open_failed)?;
                    let saved = if target == Format::Pdf {
                        doc.call(
                            "ExportAsFixedFormat",
                            vec![
                                ("OutputFileName", v(outp.as_str())),
                                ("ExportFormat", v(code)),
                                ("OpenAfterExport", v(false)),
                                ("OptimizeFor", v(0i32)),
                                ("IncludeDocProps", v(true)),
                                ("DocStructureTags", v(true)),
                                ("CreateBookmarks", v(1i32)), // headings
                            ],
                        )
                    } else {
                        doc.call(
                            "SaveAs2",
                            vec![
                                ("FileName", v(outp.as_str())),
                                ("FileFormat", v(code)),
                                ("AddToRecentFiles", v(false)),
                            ],
                        )
                    };
                    let _ = doc.call("Close", vec![("SaveChanges", v(0i32))]);
                    saved.map(|_| ()).map_err(save_failed)
                }
                OfficeApp::Excel => {
                    let books = d.get_obj("Workbooks").map_err(open_failed)?;
                    let book = books
                        .call_obj(
                            "Open",
                            vec![
                                ("Filename", v(inp.as_str())),
                                ("UpdateLinks", v(0i32)),
                                ("ReadOnly", v(true)),
                                // Only the open password: Excel refuses Password together
                                // with WriteResPassword on a workbook that has neither, and
                                // a read-only open never asks for the write password.
                                ("Password", v(DUMMY_PASSWORD)),
                                ("IgnoreReadOnlyRecommended", v(true)),
                                ("Notify", v(false)),
                                ("AddToMru", v(false)),
                            ],
                        )
                        .map_err(open_failed)?;
                    let saved = if target == Format::Pdf {
                        book.call(
                            "ExportAsFixedFormat",
                            vec![
                                ("Type", v(0i32)), // xlTypePDF
                                ("Filename", v(outp.as_str())),
                                ("Quality", v(0i32)),
                                ("IncludeDocProperties", v(true)),
                                ("IgnorePrintAreas", v(false)),
                                ("OpenAfterPublish", v(false)),
                            ],
                        )
                    } else {
                        book.call(
                            "SaveAs",
                            vec![
                                ("Filename", v(outp.as_str())),
                                ("FileFormat", v(code)),
                                ("AddToMru", v(false)),
                            ],
                        )
                    };
                    let _ = book.call("Close", vec![("SaveChanges", v(false))]);
                    saved.map(|_| ()).map_err(save_failed)
                }
                OfficeApp::PowerPoint => {
                    let pres = d.get_obj("Presentations").map_err(open_failed)?;
                    // `file::password::` supplies an open password (PowerPoint's Open has no
                    // password argument); ignored for files without one.
                    let p = pres
                        .call_obj(
                            "Open",
                            vec![
                                ("FileName", v(format!("{inp}::{DUMMY_PASSWORD}::").as_str())),
                                ("ReadOnly", v(-1i32)), // msoTrue
                                ("Untitled", v(0i32)),
                                ("WithWindow", v(0i32)),
                            ],
                        )
                        .map_err(open_failed)?;
                    let saved =
                        p.call("SaveAs", vec![("FileName", v(outp.as_str())), ("FileFormat", v(code))]);
                    let _ = p.call("Close", Vec::new());
                    saved.map(|_| ()).map_err(save_failed)
                }
                OfficeApp::LibreOffice => unreachable!("start refuses LibreOffice"),
            }
        }

        /// Quit an instance we started; give back someone else's PowerPoint as we found it.
        pub fn quit(self) {
            if self.owned {
                let args = match self.app {
                    OfficeApp::Word => vec![("SaveChanges", v(0i32))],
                    _ => Vec::new(),
                };
                let _ = self.disp.call("Quit", args);
            } else {
                for (name, value) in self.restore.iter().rev() {
                    let _ = self.disp.put(name, value.clone());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_formats_match_the_matrix() {
        use spindle_core::{Capabilities, Detected, DocGroup, convert_targets};
        // Every Office target the matrix offers has a save code in the group's MS app.
        for f in Format::ALL {
            let Some(group) = DocGroup::of(*f) else { continue };
            let d = Detected { format: *f, animated: false };
            for t in convert_targets(d, Capabilities::ALL) {
                if spindle_core::matrix::builtin_document(*f, t) {
                    continue;
                }
                assert!(save_format(group.ms_app(), t).is_some(), "{f:?} -> {t:?}");
            }
        }
        assert_eq!(save_format(OfficeApp::Word, Format::Xlsx), None);
    }

    #[test]
    fn encrypted_ooxml_and_errors() {
        let ole = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 0];
        assert!(is_encrypted_ooxml(Format::Docx, &ole));
        assert!(!is_encrypted_ooxml(Format::Rtf, &ole));
        assert!(!is_encrypted_ooxml(Format::Pptx, b"PK\x03\x04"));
        assert_eq!(classify_open_error("The password is incorrect.", 0), ErrorCode::PasswordRequired);
        assert_eq!(classify_open_error("x", 5408), ErrorCode::PasswordRequired);
        assert_eq!(classify_open_error("Word found unreadable content", 0), ErrorCode::CorruptFile);
    }
}
