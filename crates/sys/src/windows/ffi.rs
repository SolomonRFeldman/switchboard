//! A path or an argument as bytes. Windows' are UTF-16, held by the
//! standard library in an extension of UTF-8, so text is its UTF-8 bytes,
//! as on Unix.

use std::ffi::{OsStr, OsString};

pub trait OsStrExt {
    fn as_bytes(&self) -> &[u8];
    /// Bytes git or a file gave, as a name: only UTF-8 names one here, and
    /// any other bytes name nothing (an empty name).
    fn from_bytes(bytes: &[u8]) -> &Self;
}

impl OsStrExt for OsStr {
    fn as_bytes(&self) -> &[u8] {
        self.as_encoded_bytes()
    }
    fn from_bytes(bytes: &[u8]) -> &OsStr {
        OsStr::new(std::str::from_utf8(bytes).unwrap_or(""))
    }
}

pub trait OsStringExt {
    fn from_vec(bytes: Vec<u8>) -> Self;
    fn into_vec(self) -> Vec<u8>;
}

impl OsStringExt for OsString {
    fn from_vec(bytes: Vec<u8>) -> OsString {
        String::from_utf8_lossy(&bytes).into_owned().into()
    }
    fn into_vec(self) -> Vec<u8> {
        self.into_encoded_bytes()
    }
}
