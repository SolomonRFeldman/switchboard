//! Windows answers Unix's names with its own calls.

pub mod console;
pub mod ffi;
pub mod fs;
pub mod handles;
mod junction;
pub mod net;
pub mod process;

#[cfg(feature = "async")]
pub mod aio;

use std::io;
use std::path::{Path, PathBuf};

/// Whether a file, by its own metadata (`symlink_metadata`), is a socket: a
/// point another part of the system answers for that isn't a link, as few
/// others are. The standard library calls one a plain file.
pub fn is_socket(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && !meta.is_dir()
        && !meta.is_symlink()
}

/// Whether a file is a program that can be started: one whose name ends as
/// Windows' programs' do (`PATHEXT`).
pub fn is_program(path: &Path) -> bool {
    let Some(ext) = path.extension() else {
        return false;
    };
    path.is_file() && endings().any(|e| ext.eq_ignore_ascii_case(&e))
}

/// The files `name` may be in a folder of the PATH, in the order Windows
/// tries them: itself when it has a program's ending, then with each.
pub fn program_names(dir: &Path, name: &str) -> Vec<PathBuf> {
    let whole = dir.join(name);
    std::iter::once(whole)
        .chain(endings().map(|e| dir.join(format!("{name}.{e}"))))
        .collect()
}

/// `PATHEXT`'s endings a program can be started by, without their dots. The
/// scripting host's (`.js`, `.vbs`) are left out: those open in a program.
fn endings() -> impl Iterator<Item = String> {
    ["com", "exe", "bat", "cmd"].into_iter().map(String::from)
}

/// What tells a file from every other whatever it is called, a link
/// followed: its disk and its number there.
pub fn file_id(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, GetFileInformationByHandle,
    };
    // No access asked for, so a file another program holds can be told; the
    // flag opens a folder too.
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    // SAFETY: fills the struct given, for a file held open here.
    let info = unsafe {
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        info
    };
    let number = u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow);
    Ok((info.dwVolumeSerialNumber.into(), number))
}

/// Whether a file is your own account's. What asks looks only under your
/// profile and the temporary folder in it, which other accounts can't write
/// in, so what is there is yours.
pub fn is_yours(_meta: &std::fs::Metadata) -> bool {
    true
}

/// A path's real one, every link in it followed, written as programs take
/// it: Windows gives one starting `\\?\`, which git and many others don't
/// read, and which is kept only where the path means nothing without it.
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    let Some(text) = real.to_str() else {
        return Ok(real);
    };
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return Ok(PathBuf::from(format!(r"\\{share}")));
    }
    match text.strip_prefix(r"\\?\") {
        // Longer than programs that don't ask for more can open.
        Some(plain) if plain.len() < 260 && plain.as_bytes().get(1) == Some(&b':') => {
            Ok(PathBuf::from(plain))
        }
        _ => Ok(real),
    }
}

/// Whether starting a program failed only because its file is still open
/// elsewhere (a scanner reading one just written).
pub fn is_busy(e: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)
}

/// Puts the program `new` at `target`, which may be running: Windows lets a
/// running program's file be renamed but not replaced, so the old one is
/// moved aside first (`<name>.old-<n>`), and put back should that fail. The
/// ones moved aside before that nothing runs any more are deleted.
pub fn replace_program(new: &Path, target: &Path) -> io::Result<()> {
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return std::fs::rename(new, target);
    };
    let aside = format!("{}.old-", name.to_string_lossy());
    let mut n = 0;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(Ok(old)) = name.strip_prefix(&aside).map(str::parse::<u32>)
            && std::fs::remove_file(entry.path()).is_err()
        {
            n = n.max(old + 1);
        }
    }
    if !target.exists() {
        return std::fs::rename(new, target);
    }
    let old = dir.join(format!("{aside}{n}"));
    std::fs::rename(target, &old)?;
    if let Err(e) = std::fs::rename(new, target) {
        let _ = std::fs::rename(&old, target);
        return Err(e);
    }
    let _ = std::fs::remove_file(&old);
    Ok(())
}

/// Fills `bytes` with the system's own randomness.
pub fn random(bytes: &mut [u8]) -> io::Result<()> {
    use windows_sys::Win32::Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
    };
    let len = u32::try_from(bytes.len()).map_err(io::Error::other)?;
    // SAFETY: fills the buffer given, whose length is passed.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            len,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(io::Error::other(format!("no randomness ({status:#x})")));
    }
    Ok(())
}

/// A number for this user, for a name others can't clash with: 0, since
/// each user's temporary folder is their own here.
pub fn user_id() -> u32 {
    0
}

/// Opening a file itself, never what a link there points at.
pub trait NoLinks {
    fn no_links(&mut self) -> &mut Self;
}

impl NoLinks for std::fs::OpenOptions {
    fn no_links(&mut self) -> &mut Self {
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        std::os::windows::fs::OpenOptionsExt::custom_flags(self, FILE_FLAG_OPEN_REPARSE_POINT)
    }
}

/// Whether something was typed (or the input ended) within `wait`.
pub fn typed_within(wait: std::time::Duration) -> bool {
    use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    let millis = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX - 1);
    let stdin = std::os::windows::io::AsRawHandle::as_raw_handle(&io::stdin());
    // SAFETY: waits on the process's own input.
    unsafe { WaitForSingleObject(stdin, millis) != WAIT_TIMEOUT }
}

/// Windows keeps no load average.
pub fn load() -> f64 {
    0.0
}

/// Whether stdin holds data to pass on: a pipe, a socket or a file, not a
/// console or the null device.
pub fn stdin_is_data() -> bool {
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};
    let stdin = std::os::windows::io::AsRawHandle::as_raw_handle(&io::stdin());
    // SAFETY: only looks at the handle; one that isn't open is unknown.
    let kind = unsafe { GetFileType(stdin) };
    kind == FILE_TYPE_PIPE || kind == FILE_TYPE_DISK
}

/// When anything about a file last changed, its name and times among it
/// (Unix's ctime).
pub fn changed(path: &Path) -> io::Result<std::time::SystemTime> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let file = std::fs::File::open(path)?;
    // SAFETY: fills the struct given, whose size is passed.
    let info = unsafe {
        let mut info: FILE_BASIC_INFO = std::mem::zeroed();
        let ok = GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&raw mut info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        );
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        info
    };
    // Tenths of microseconds since 1601.
    const TO_1970: i64 = 116_444_736_000_000_000;
    let since = u64::try_from(info.ChangeTime - TO_1970).unwrap_or(0);
    Ok(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(since * 100))
}
