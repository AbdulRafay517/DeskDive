//! What the worker needs from Windows for itself: its standard files and the clock.

use std::ffi::{c_char, c_int};
use std::fs::File;
use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle};

use windows::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAGS, HANDLE_FLAG_INHERIT, SYSTEMTIME};
use windows::Win32::System::Console::{SetStdHandle, STD_OUTPUT_HANDLE};
use windows::Win32::System::SystemInformation::GetLocalTime;

fn take_handle(handle: BorrowedHandle<'_>) -> io::Result<File> {
    let own = handle.try_clone_to_owned()?;
    // SAFETY: the handle is open while it is borrowed.
    unsafe { SetHandleInformation(HANDLE(handle.as_raw_handle()), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }?;
    Ok(own.into())
}

pub(crate) fn local_time() -> SYSTEMTIME {
    // SAFETY: GetLocalTime has no preconditions.
    unsafe { GetLocalTime() }
}

// The C runtime, which Python shares with this program, keeps its own table of open files.
unsafe extern "C" {
    fn _open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn _dup2(from: c_int, to: c_int) -> c_int;
}

/// Takes stdin and stdout over for the control channel: no child process inherits them, whatever else writes to
/// standard output writes to stderr instead, and nothing else touches the channel. Python looks at its standard files
/// when it starts, and Windows would make that wait for as long as the channel is being read.
pub fn take_stdio() -> io::Result<(File, File)> {
    let input = take_handle(io::stdin().as_handle())?;
    let output = take_handle(io::stdout().as_handle())?;
    // SAFETY: the path is NUL-terminated, stderr stays open for as long as the process runs, and nothing uses the
    // files 0 and 1 yet: this is the first thing the worker does.
    unsafe {
        let nothing = _open(c"NUL".as_ptr(), 0);
        if nothing < 0 || _dup2(nothing, 0) < 0 || _dup2(2, 1) < 0 {
            return Err(io::Error::last_os_error());
        }
        SetStdHandle(STD_OUTPUT_HANDLE, HANDLE(io::stderr().as_raw_handle()))?;
    }
    Ok((input, output))
}
