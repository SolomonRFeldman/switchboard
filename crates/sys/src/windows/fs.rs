//! A file's mode and links. Windows keeps who may read a file in an access
//! list the file takes from its folder, and a folder of yours under your
//! profile is yours alone (and the computer's administrators') from the
//! start, so a mode asked for here sets only what Windows has for one:
//! whether the file may be written.

use std::fs::{DirBuilder, Metadata, OpenOptions, Permissions};
use std::io;
use std::path::Path;

/// What a file says its mode is: its owner's alone, and one that may be run,
/// since on Windows a file's name says that (`switchboard_sys::is_program`).
const OWNER: u32 = 0o700;
const WRITE: u32 = 0o200;
/// What a mode says of every file here and so tells nothing: that it runs.
pub const ALWAYS: u32 = 0o100;

/// Sets when a file or folder was last written: opened for that alone, since
/// a folder can't be opened as a file is, nor a read-only file to be written.
pub fn set_modified(
    path: impl AsRef<std::path::Path>,
    at: std::time::SystemTime,
) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
    };
    OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?
        .set_modified(at)
}

pub trait PermissionsExt {
    fn mode(&self) -> u32;
    fn set_mode(&mut self, mode: u32);
    fn from_mode(mode: u32) -> Self;
}

impl PermissionsExt for Permissions {
    fn mode(&self) -> u32 {
        if self.readonly() {
            OWNER & !WRITE
        } else {
            OWNER
        }
    }
    #[allow(clippy::permissions_set_readonly_false)]
    fn set_mode(&mut self, mode: u32) {
        self.set_readonly(mode & WRITE == 0);
    }
    /// An ordinary file's, taken from the running program's, since the
    /// standard library makes none from nothing.
    fn from_mode(mode: u32) -> Permissions {
        let mut perms = std::env::current_exe()
            .and_then(std::fs::metadata)
            .expect("the running program's file")
            .permissions();
        perms.set_mode(mode);
        perms
    }
}

pub trait OpenOptionsExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

impl OpenOptionsExt for OpenOptions {
    fn mode(&mut self, _mode: u32) -> &mut OpenOptions {
        self
    }
}

pub trait DirBuilderExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

impl DirBuilderExt for DirBuilder {
    fn mode(&mut self, _mode: u32) -> &mut DirBuilder {
        self
    }
}

pub trait MetadataExt {
    fn mode(&self) -> u32;
    /// When it was last written, in seconds since 1970.
    fn mtime(&self) -> i64;
}

impl MetadataExt for Metadata {
    fn mode(&self) -> u32 {
        self.permissions().mode()
    }
    fn mtime(&self) -> i64 {
        self.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64)
    }
}

/// Links `link` to `target`. Windows lets a link be made only by an
/// administrator or with Developer Mode on; without either, a folder is
/// joined (a junction, which anyone may make) and a file given a second name
/// on the same drive (a hard link).
pub fn symlink(target: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    // A link's target is read as it is written, and one with `/` in it
    // names nothing.
    let target = target.as_ref().to_string_lossy().replace('/', "\\");
    let (target, link) = (Path::new(&target), link.as_ref());
    // A relative target is from the link's folder, as it will be read.
    let real = link
        .parent()
        .map_or_else(|| target.to_path_buf(), |dir| dir.join(target));
    let dir = real.is_dir();
    let made = if dir {
        symlink_dir(target, link)
    } else {
        symlink_file(target, link)
    };
    match made {
        Err(e) if e.raw_os_error() == Some(NOT_ALLOWED) && real.exists() => {
            if dir {
                super::junction::create(&real, link)
            } else {
                std::fs::hard_link(&real, link)
            }
        }
        made => made,
    }
}

/// `ERROR_PRIVILEGE_NOT_HELD`.
const NOT_ALLOWED: i32 = 1314;
