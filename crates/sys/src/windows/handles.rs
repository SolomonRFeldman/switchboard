//! A handle by its number, for what one server hands the build that takes
//! its place (src/mux/upgrade.rs in the workspace): a handle marked to be
//! inherited has the same number in the program started next, sockets among
//! them. Windows keeps 32 bits of a handle, so an `i32` holds one, as it
//! holds a descriptor on Unix.

use std::fs::File;
use std::io::{self, PipeReader, PipeWriter};
use std::os::windows::io::{
    AsRawHandle, AsRawSocket, FromRawHandle, FromRawSocket, OwnedHandle, OwnedSocket, RawHandle,
    RawSocket,
};

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, GetHandleInformation, HANDLE_FLAG_INHERIT,
    SetHandleInformation,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::net::{self, UnixListener, UnixStream};

/// What has a number to hand over.
pub trait Numbered {
    fn number(&self) -> i32;
}

macro_rules! by_handle {
    ($($t:ty),*) => {$(
        impl Numbered for $t {
            fn number(&self) -> i32 {
                self.as_raw_handle() as isize as i32
            }
        }
    )*};
}
by_handle!(File, PipeReader, PipeWriter);

impl Numbered for UnixStream {
    fn number(&self) -> i32 {
        self.socket().as_raw_socket() as i32
    }
}

impl Numbered for UnixListener {
    fn number(&self) -> i32 {
        self.socket().as_raw_socket() as i32
    }
}

fn raw(number: i32) -> RawHandle {
    number as isize as RawHandle
}

/// Whether a handle is open in this process.
pub fn is_open(number: i32) -> bool {
    let mut flags = 0;
    // SAFETY: only asks; a number that is no handle is refused.
    number > 0 && unsafe { GetHandleInformation(raw(number), &mut flags) } != 0
}

/// Whether the programs started from here on hold the handle too.
pub fn set_inherited(number: i32, on: bool) -> io::Result<()> {
    let flag = if on { HANDLE_FLAG_INHERIT } else { 0 };
    // SAFETY: changes a flag of a handle the caller holds.
    if unsafe { SetHandleInformation(raw(number), HANDLE_FLAG_INHERIT, flag) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A copy of a handle that isn't a socket's, inherited by nothing.
pub fn duplicate(number: i32) -> io::Result<OwnedHandle> {
    let mut copy = std::ptr::null_mut();
    // SAFETY: makes a handle in this process, owned from here on.
    unsafe {
        let own = GetCurrentProcess();
        let same = DUPLICATE_SAME_ACCESS;
        if DuplicateHandle(own, raw(number), own, &mut copy, 0, 0, same) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(copy))
    }
}

/// Closes a handle that isn't a socket's.
///
/// # Safety
/// It is open, and nothing else in this process owns it.
pub unsafe fn close(number: i32) {
    // SAFETY: the caller's word.
    drop(unsafe { OwnedHandle::from_raw_handle(raw(number)) });
}

/// The socket a program was started with, taken up by its number.
///
/// # Safety
/// It is an open socket, and nothing else in this process owns it.
unsafe fn socket(number: i32) -> io::Result<OwnedSocket> {
    net::start()?;
    // SAFETY: the caller's word.
    Ok(unsafe { OwnedSocket::from_raw_socket(number as RawSocket) })
}

/// A connection taken up by its number.
///
/// # Safety
/// As `socket`.
pub unsafe fn stream(number: i32) -> io::Result<UnixStream> {
    // SAFETY: the caller's word.
    unsafe { socket(number) }.map(UnixStream::from_socket)
}

/// A listening socket taken up by its number.
///
/// # Safety
/// As `socket`.
pub unsafe fn listener(number: i32) -> io::Result<UnixListener> {
    // SAFETY: the caller's word.
    unsafe { socket(number) }.map(UnixListener::from_socket)
}
