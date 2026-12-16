//! Worker limits on Windows (CLAUDE.md "Worker sandbox"; Phase 4 step 6). Two layers:
//!
//! - **Job Object** (helper side, [`Job`]): process memory limit, CPU-time limit, one active
//!   process (no children), kill on close, no breakaway. The worker starts suspended, joins
//!   the job, then runs ([`Job::attach`]): std can't start a process inside a job. A
//!   completion port tells a memory/CPU-limit stop from a crash.
//! - **Low integrity** (worker side, [`lower_self`]): the worker lowers its own token to Low
//!   right after reading the job, before any user file. Low can't write anything labelled
//!   Medium (every unlabelled file), so the helper labels the job's `.part` / staging folder
//!   and scratch Low first ([`label_low`]) and removes that label again before committing
//!   ([`clear_label`]). Reads and network stay open until AppContainer (deferred).

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, GetNamedSecurityInfoW,
    SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACL, ACL_REVISION, GetLengthSid, GetSecurityDescriptorSacl, InitializeAcl, LABEL_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SID_AND_ATTRIBUTES, SetTokenInformation, TOKEN_ADJUST_DEFAULT,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOB_OBJECT_LIMIT_PROCESS_TIME, JOBOBJECT_ASSOCIATE_COMPLETION_PORT,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectAssociateCompletionPortInformation,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::SystemServices::{
    JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO, JOB_OBJECT_MSG_END_OF_PROCESS_TIME,
    JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT, SE_GROUP_INTEGRITY,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, OpenThread, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    ResumeThread, THREAD_SUSPEND_RESUME, TerminateProcess,
};

/// The Low mandatory level.
const LOW_SID: &str = "S-1-16-4096";
/// Label SACLs: Low, no write-up; folders pass it on to what is created inside.
const LOW_DIR: &str = "S:(ML;OICI;NW;;;LW)";
const LOW_FILE: &str = "S:(ML;;NW;;;LW)";

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

fn last_error(what: &str) -> io::Error {
    let e = io::Error::last_os_error();
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

/// A kernel handle closed on drop.
#[derive(Debug)]
struct Handle(HANDLE);

// SAFETY: kernel handles may be used from any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    fn new(h: HANDLE, what: &str) -> io::Result<Handle> {
        if h.is_null() || h == INVALID_HANDLE_VALUE { Err(last_error(what)) } else { Ok(Handle(h)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle we own.
        unsafe { CloseHandle(self.0) };
    }
}

/// A security descriptor from SDDL, freed on drop.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn from_sddl(sddl: &str) -> io::Result<Descriptor> {
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        let s = wide(sddl);
        // SAFETY: NUL-terminated string, valid out-pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                s.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(last_error("SDDL"));
        }
        Ok(Descriptor(sd))
    }

    fn sacl(&self) -> io::Result<*mut ACL> {
        let (mut present, mut defaulted) = (0, 0);
        let mut acl: *mut ACL = std::ptr::null_mut();
        // SAFETY: valid descriptor and out-pointers.
        if unsafe { GetSecurityDescriptorSacl(self.0, &mut present, &mut acl, &mut defaulted) } == 0
            || present == 0
        {
            return Err(last_error("SACL"));
        }
        Ok(acl)
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by the system with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

fn set_label(path: &Path, sacl: *mut ACL) -> io::Result<()> {
    let p = wide(path);
    // SAFETY: NUL-terminated path; only the label part of the descriptor is written.
    let code = unsafe {
        SetNamedSecurityInfoW(
            p.as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            sacl,
        )
    };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    Ok(())
}

/// Let a Low-integrity worker write `path` (a file, or a folder and what will be made in it).
pub fn label_low(path: &Path) -> io::Result<()> {
    let sd = Descriptor::from_sddl(if path.is_dir() { LOW_DIR } else { LOW_FILE })?;
    set_label(path, sd.sacl()?)
}

/// Remove the Low label from `path` and, for a folder, from everything in it (what a Low
/// process created there is labelled Low too): outputs end up like any other new file.
pub fn clear_label(path: &Path) -> io::Result<()> {
    // An empty SACL: no label, so the default (Medium) applies.
    let mut acl = [0u64; 4]; // 32 bytes, 8-aligned: room for an ACL header
    let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
    // SAFETY: buffer large enough for an empty ACL.
    if unsafe { InitializeAcl(acl_ptr, std::mem::size_of_val(&acl) as u32, ACL_REVISION) } == 0 {
        return Err(last_error("InitializeAcl"));
    }
    let mut first_err = set_label(path, acl_ptr).err();
    if let Ok(m) = std::fs::symlink_metadata(path)
        && m.is_dir()
    {
        let mut stack = vec![path.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(p.clone());
                }
                if let Err(err) = set_label(&p, acl_ptr) {
                    first_err.get_or_insert(err);
                }
            }
        }
    }
    first_err.map_or(Ok(()), Err)
}

/// `path` carries a Low label (a Low process can write it), or its volume has no ACLs at all
/// (FAT, where integrity levels don't apply).
pub fn writable_at_low(path: &Path) -> Result<(), String> {
    if !volume_has_acls(path) {
        return Ok(());
    }
    let p = wide(path);
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: NUL-terminated path; the descriptor is freed below.
    let code = unsafe {
        GetNamedSecurityInfoW(
            p.as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if code != 0 {
        return Err(format!(
            "{}: reading its label: {}",
            path.display(),
            io::Error::from_raw_os_error(code as i32)
        ));
    }
    let sd = Descriptor(sd);
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: valid descriptor; the string is freed below.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd.0,
            SDDL_REVISION_1,
            LABEL_SECURITY_INFORMATION,
            &mut s,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(format!("{}: {}", path.display(), last_error("label to SDDL")));
    }
    // SAFETY: NUL-terminated string from the system.
    let len = (0..).take_while(|&i| unsafe { *s.add(i) } != 0).count();
    let sddl = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(s, len) });
    unsafe { LocalFree(s.cast()) };
    if sddl.contains(";;;LW)") {
        Ok(())
    } else {
        Err(format!("{} is not labelled for a low-integrity writer", path.display()))
    }
}

/// Windows refuses network shares to Low-integrity processes (`ERROR_NETWORK_ACCESS_DENIED`,
/// measured 2026-11-26): a job that touches one runs at Medium. `Err` names the path.
pub fn not_on_network<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Result<(), String> {
    match paths.into_iter().find(|p| on_network(p)) {
        Some(p) => {
            Err(format!("{} is on a network share, which Windows closes to low integrity", p.display()))
        }
        None => Ok(()),
    }
}

/// A UNC path (`\\server\share`, `\\?\UNC\...`) or a path on a mapped network drive.
fn on_network(path: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_REMOTE: u32 = 4;
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.as_os_str().to_string_lossy();
    let upper = s.to_ascii_uppercase();
    if upper.starts_with(r"\\?\UNC\") {
        return true;
    }
    let rest = upper.strip_prefix(r"\\?\").or_else(|| upper.strip_prefix(r"\\.\"));
    let rest = match rest {
        Some(r) => r,
        None if upper.starts_with(r"\\") => return true,
        None => &upper,
    };
    let b = rest.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        let root = wide(format!("{}:\\", b[0] as char));
        // SAFETY: NUL-terminated root path.
        return unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_REMOTE;
    }
    false
}

fn volume_has_acls(path: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
    const FILE_PERSISTENT_ACLS: u32 = 0x8;
    // std opens folders too (it always asks for backup semantics).
    let Ok(f) = std::fs::File::open(path) else { return true };
    let mut flags = 0u32;
    // SAFETY: an open handle; unused out-parameters NULL.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            f.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    ok == 0 || flags & FILE_PERSISTENT_ACLS != 0
}

/// Lower this process's token to Low integrity. Irreversible; open handles keep working.
pub fn lower_self() -> Result<String, String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: pseudo-handle of this process; valid out-pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_DEFAULT | TOKEN_QUERY, &mut token) } == 0 {
        return Err(last_error("OpenProcessToken").to_string());
    }
    let token = Handle(token);
    let mut sid: PSID = std::ptr::null_mut();
    let s = wide(LOW_SID);
    // SAFETY: NUL-terminated string; the SID is freed below.
    if unsafe { ConvertStringSidToSidW(s.as_ptr(), &mut sid) } == 0 {
        return Err(last_error("ConvertStringSidToSid").to_string());
    }
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES { Sid: sid, Attributes: SE_GROUP_INTEGRITY as u32 },
    };
    // SAFETY: valid token handle; the label struct is followed by nothing (the SID is separate).
    let ok = unsafe {
        SetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            (&label as *const TOKEN_MANDATORY_LABEL).cast(),
            std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(sid),
        )
    };
    let err = last_error("SetTokenInformation");
    // SAFETY: allocated by ConvertStringSidToSidW.
    unsafe { LocalFree(sid) };
    if ok == 0 {
        return Err(err.to_string());
    }
    Ok(format!("active ({LOW_SID})"))
}

/// One worker's Job Object and the completion port its limit messages arrive on.
#[derive(Debug)]
pub struct Job {
    job: Handle,
    port: Handle,
    /// What [`Job::limit_hit`] found (the port's messages can be read only once).
    hit: Mutex<Option<Option<crate::LimitHit>>>,
}

impl Job {
    /// A job with `spec`'s memory and CPU-time limits, one process (plus
    /// `spec.extra_processes`), kill on close.
    pub fn new(spec: &spindle_core::sandbox::Spec) -> io::Result<Job> {
        // SAFETY: anonymous job, default security.
        let job =
            Handle::new(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) }, "CreateJobObject")?;
        // SAFETY: a new port not tied to a file.
        let port = Handle::new(
            unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) },
            "CreateIoCompletionPort",
        )?;
        // SAFETY: zeroed POD struct.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let basic = &mut info.BasicLimitInformation;
        // No breakaway flags: the worker (and anything it could start) stays inside.
        basic.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
        basic.ActiveProcessLimit = 1 + spec.extra_processes;
        if spec.cpu_secs > 0 {
            basic.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_TIME;
            // 100 ns units; user-mode time of all the process's threads.
            basic.PerProcessUserTimeLimit =
                (spec.cpu_secs.min(i64::MAX as u64 / 10_000_000) * 10_000_000) as i64;
        }
        if spec.memory_bytes > 0 {
            basic.LimitFlags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            info.ProcessMemoryLimit = spec.memory_bytes as usize;
        }
        // SAFETY: valid job handle and struct of the stated size.
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        };
        if ok == 0 {
            return Err(last_error("SetInformationJobObject(limits)"));
        }
        let assoc = JOBOBJECT_ASSOCIATE_COMPLETION_PORT { CompletionKey: job.0, CompletionPort: port.0 };
        // SAFETY: as above.
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectAssociateCompletionPortInformation,
                (&assoc as *const JOBOBJECT_ASSOCIATE_COMPLETION_PORT).cast(),
                std::mem::size_of_val(&assoc) as u32,
            )
        };
        if ok == 0 {
            return Err(last_error("SetInformationJobObject(port)"));
        }
        Ok(Job { job, port, hit: Mutex::new(None) })
    }

    /// The suspended process `pid` joins the job, then runs. If joining fails it still runs
    /// (without these limits) and the error is returned; if it can't be resumed it is killed.
    pub fn attach(&self, pid: u32) -> io::Result<()> {
        // SAFETY: plain open; closed by Handle.
        let process = Handle::new(
            unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) },
            "OpenProcess",
        )?;
        // SAFETY: valid handles.
        let joined = if unsafe { AssignProcessToJobObject(self.job.0, process.0) } == 0 {
            Err(last_error("AssignProcessToJobObject"))
        } else {
            Ok(())
        };
        if let Err(e) = resume(pid) {
            // SAFETY: our own child.
            unsafe { TerminateProcess(process.0, 1) };
            return Err(e);
        }
        joined
    }

    /// Put the running process `pid` (one the worker had started indirectly, such as the
    /// Office COM starts for the Office host) into the job: its limits apply, and it is
    /// killed when the job closes.
    pub fn adopt(&self, pid: u32) -> io::Result<()> {
        // SAFETY: plain open; closed by Handle.
        let process = Handle::new(
            unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) },
            "OpenProcess",
        )?;
        // SAFETY: valid handles.
        if unsafe { AssignProcessToJobObject(self.job.0, process.0) } == 0 {
            return Err(last_error("AssignProcessToJobObject"));
        }
        Ok(())
    }

    /// Whether the OS stopped the (exited) worker at a limit: read the job's messages.
    pub fn limit_hit(&self) -> Option<crate::LimitHit> {
        let mut hit = self.hit.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(h) = *hit {
            return h;
        }
        let mut found = None;
        loop {
            let (mut msg, mut key, mut ov) = (0u32, 0usize, std::ptr::null_mut::<OVERLAPPED>());
            // The exit messages follow the limit ones; wait briefly for them.
            // SAFETY: valid port and out-pointers.
            let ok = unsafe { GetQueuedCompletionStatus(self.port.0, &mut msg, &mut key, &mut ov, 200) };
            if ok == 0 {
                break; // timed out: no more messages
            }
            match msg {
                JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT => found = Some(crate::LimitHit::Memory),
                JOB_OBJECT_MSG_END_OF_PROCESS_TIME => found = Some(crate::LimitHit::CpuTime),
                JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO => break,
                _ => {}
            }
        }
        *hit = Some(found);
        found
    }
}

/// Resume every thread of the suspended process `pid` (a new process has one).
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: snapshot closed by Handle.
    let snap = Handle::new(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }, "thread snapshot")?;
    // SAFETY: zeroed POD with its size set.
    let mut te: THREADENTRY32 = unsafe { std::mem::zeroed() };
    te.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    let mut resumed = 0;
    // SAFETY: valid snapshot and entry.
    let mut more = unsafe { Thread32First(snap.0, &mut te) } != 0;
    while more {
        if te.th32OwnerProcessID == pid {
            // SAFETY: plain open; closed by Handle.
            if let Ok(t) =
                Handle::new(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, te.th32ThreadID) }, "OpenThread")
                && unsafe { ResumeThread(t.0) } != u32::MAX
            {
                resumed += 1;
            }
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snap.0, &mut te) } != 0;
    }
    if resumed == 0 {
        return Err(io::Error::other(format!("could not resume process {pid}")));
    }
    Ok(())
}

/// Whether Job Objects work here (`spindle info`): make one and drop it.
pub fn check_jobs() -> Result<(), String> {
    Job::new(&spindle_core::sandbox::Spec::default()).map(drop).map_err(|e| e.to_string())
}

/// Put this process (the helper) in a kill-on-close job that only it holds. Every process it
/// starts is then in that job from `CreateProcess` on (no breakaway allowed), and dies when
/// the helper exits for any reason. This closes the gap between a worker's suspended start
/// and [`Job::attach`]: a helper killed there used to leave the worker suspended forever.
/// The worker's own job then nests inside this one. Idempotent.
pub fn contain_children() -> io::Result<()> {
    static TREE: std::sync::OnceLock<Handle> = std::sync::OnceLock::new();
    if TREE.get().is_some() {
        return Ok(());
    }
    // SAFETY: anonymous job, default security (handle not inheritable).
    let job =
        Handle::new(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) }, "CreateJobObject")?;
    // SAFETY: zeroed POD struct.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: valid job handle and struct of the stated size.
    let ok = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if ok == 0 {
        return Err(last_error("SetInformationJobObject(helper tree)"));
    }
    // SAFETY: valid job; pseudo-handle of this process.
    if unsafe { AssignProcessToJobObject(job.0, GetCurrentProcess()) } == 0 {
        return Err(last_error("AssignProcessToJobObject(helper)"));
    }
    // Never closed: the handle goes when this process does, and the job's members with it.
    let _ = TREE.set(job);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A "helper" (this test binary again) starts a suspended "worker" and exits before
    /// resuming it, as a helper killed mid-spawn would. Contained, the worker dies with it;
    /// without [`contain_children`] (the control) it would stay suspended forever.
    #[test]
    fn suspended_children_die_with_the_helper() {
        use crate::Platform;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{
            CREATE_SUSPENDED, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        const NAME: &str = "win_sandbox::tests::suspended_children_die_with_the_helper";
        let exe = std::env::current_exe().unwrap();
        match std::env::var("SPINDLE_TEST_CONTAIN").as_deref() {
            Ok("worker") => return, // never runs: stays suspended
            Ok(mode) => {
                if mode == "contained" {
                    contain_children().unwrap();
                }
                // Else the suspended child keeps our stdout pipe open and the test's
                // `output()` waits for it (CreateProcess passes every inheritable handle).
                let mut cmd = std::process::Command::new(&exe);
                crate::Os::detach(&mut cmd);
                let child = cmd
                    .args([NAME, "--exact"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .env("SPINDLE_TEST_CONTAIN", "worker")
                    .creation_flags(CREATE_SUSPENDED)
                    .spawn()
                    .unwrap();
                println!("WORKER_PID={}", child.id());
                std::process::exit(0); // no resume, no kill
            }
            Err(_) => {}
        }
        let worker_of = |mode: &str| -> u32 {
            let out = std::process::Command::new(&exe)
                .args([NAME, "--exact", "--nocapture"])
                .env("SPINDLE_TEST_CONTAIN", mode)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            text.lines()
                .find_map(|l| l.strip_prefix("WORKER_PID="))
                .expect("worker pid")
                .trim()
                .parse()
                .unwrap()
        };
        // Ends within 5 s (or is already gone)?
        let ends = |pid: u32| -> bool {
            // SAFETY: plain open; closed by Handle.
            match Handle::new(unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) }, "open")
            {
                Err(_) => true,
                Ok(h) => {
                    // SAFETY: valid handle.
                    let gone = unsafe { WaitForSingleObject(h.0, 5000) } == WAIT_OBJECT_0;
                    if !gone {
                        // SAFETY: the stray test process; clean up.
                        unsafe { TerminateProcess(h.0, 1) };
                    }
                    gone
                }
            }
        };
        assert!(!ends(worker_of("plain")), "control: an uncontained suspended worker outlives its helper");
        assert!(ends(worker_of("contained")), "contained worker survived its helper");
    }

    #[test]
    fn network_paths() {
        assert!(on_network(Path::new(r"\\server\share\a.png")));
        assert!(on_network(Path::new(r"\\?\UNC\server\share\a.png")));
        assert!(!on_network(Path::new(r"C:\Users\a.png")));
        assert!(!on_network(Path::new(r"\\?\C:\Users\a.png")));
        assert!(
            not_on_network([Path::new(r"C:\a"), Path::new(r"\\srv\s\b")]).unwrap_err().contains(r"\\srv\s\b")
        );
    }

    /// A labelled folder passes Low on to what is made in it; clearing removes it everywhere.
    #[test]
    fn labels_set_inherit_and_clear() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("staging");
        std::fs::create_dir(&dir).unwrap();
        assert!(writable_at_low(&dir).is_err(), "unlabelled = Medium");
        label_low(&dir).unwrap();
        writable_at_low(&dir).unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/f.txt"), b"x").unwrap();
        writable_at_low(&dir.join("sub/f.txt")).unwrap();
        clear_label(&dir).unwrap();
        for p in [dir.clone(), dir.join("sub"), dir.join("sub/f.txt")] {
            assert!(writable_at_low(&p).is_err(), "{} still Low", p.display());
        }
    }
}
