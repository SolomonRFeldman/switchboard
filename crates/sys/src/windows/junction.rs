//! A folder joined to another (a junction), which anyone may make, where a
//! link needs Developer Mode.

use std::fs::OpenOptions;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_MOUNT_POINT;

pub fn create(target: &Path, link: &Path) -> io::Result<()> {
    let target = std::path::absolute(target)?;
    let shown: Vec<u16> = target.as_os_str().encode_wide().collect();
    let plain = shown
        .strip_prefix(wide(r"\\?\").as_slice())
        .unwrap_or(&shown);
    let real: Vec<u16> = wide(r"\??\")
        .into_iter()
        .chain(plain.iter().copied())
        .collect();
    let data = reparse_data(&real, plain)?;
    std::fs::create_dir(link)?;
    let made = OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(link)
        .and_then(|dir| {
            let mut returned = 0;
            // SAFETY: reads the buffer given, whose length is passed, for
            // the folder just made and held open here.
            let ok = unsafe {
                DeviceIoControl(
                    dir.as_raw_handle(),
                    FSCTL_SET_REPARSE_POINT,
                    data.as_ptr().cast(),
                    data.len() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    if made.is_err() {
        let _ = std::fs::remove_dir(link);
    }
    made
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// A `REPARSE_DATA_BUFFER` for a mount point: its tag and length, where
/// each name is and how long, then both names, each ended by a zero.
fn reparse_data(real: &[u16], shown: &[u16]) -> io::Result<Vec<u8>> {
    let too_long = |_| io::Error::new(io::ErrorKind::InvalidInput, "the folder's path is too long");
    let bytes = |s: &[u16]| u16::try_from(s.len() * 2).map_err(too_long);
    let (real_len, shown_len) = (bytes(real)?, bytes(shown)?);
    let names = usize::from(real_len) + usize::from(shown_len) + 4;
    let length = u16::try_from(8 + names).map_err(too_long)?;
    let mut data = Vec::with_capacity(16 + names);
    data.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    for n in [length, 0, 0, real_len, real_len + 2, shown_len] {
        data.extend(n.to_le_bytes());
    }
    for unit in real.iter().chain(&[0]).chain(shown).chain(&[0]) {
        data.extend(unit.to_le_bytes());
    }
    Ok(data)
}
