//! `khepriw.exe`: what Explorer's menu entries run. `khepri.exe` is a console program (so the
//! CLI prints to its terminal), and Windows opens a console window for every console program
//! Explorer starts. This stub is a GUI-subsystem program: it starts `khepri.exe` from its own
//! folder with the same arguments and no window, waits, and passes on the exit code.
//! No logic here: errors become notifications inside `khepri enqueue` itself.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let Ok(exe) = std::env::current_exe() else { return ExitCode::FAILURE };
    let status = Command::new(exe.with_file_name("khepri.exe"))
        .args(std::env::args_os().skip(1))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    match status.ok().and_then(|s| s.code()) {
        Some(c) => ExitCode::from(u8::try_from(c).unwrap_or(1)),
        None => ExitCode::FAILURE,
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("khepriw is the Windows menu launcher; run khepri instead");
    ExitCode::from(2)
}
