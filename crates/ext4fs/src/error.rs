//! Error type shared by the ext4 engine and the driver.

use std::ffi::CStr;
use std::fmt;

/// libext2fs' `errcode_t` (a C `long`; 32-bit on Windows).
pub type Errcode = ext2fs_sys::errcode_t;

/// An error from libext2fs, an I/O backend, or this crate.
#[derive(Debug)]
pub enum Error {
    /// libext2fs returned a non-zero `errcode_t`.  `message` is the
    /// com_err description, which is far more useful than the number.
    Ext2 { code: Errcode, message: String },
    /// The backing device or image could not be read or written.
    Io(std::io::Error),
    /// The filesystem uses a feature this driver cannot handle in the
    /// requested mode.
    Unsupported(String),
    /// Bad arguments, corrupt metadata, or a request that does not make
    /// sense (for example renaming a directory into itself).
    Invalid(String),
    /// A directory could not be modified because it has no space left and
    /// expanding it failed.
    DirectoryFull,
    /// Operation requires a read/write mount.
    ReadOnly,
    /// The requested object does not exist.
    NotFound,
    /// The name already exists.
    Exists,
    /// The directory is not empty (rmdir).
    NotEmpty,
    /// The operation is not implemented yet.
    Unimplemented(&'static str),
}

impl Error {
    pub fn from_errcode(code: Errcode) -> Self {
        if code == 0 {
            return Error::Invalid("from_errcode(0)".into());
        }
        let message = ext2fs_error_message(code);
        Error::Ext2 { code, message }
    }

    /// The raw libext2fs error number, if this is an ext2fs error.
    pub fn errcode(&self) -> Option<Errcode> {
        match self {
            Error::Ext2 { code, .. } => Some(*code),
            _ => None,
        }
    }

    pub fn is_ext2(&self, code: Errcode) -> bool {
        self.errcode() == Some(code)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Ext2 { code, message } => write!(f, "ext2fs error {code}: {message}"),
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Unsupported(m) => write!(f, "unsupported: {m}"),
            Error::Invalid(m) => write!(f, "invalid request: {m}"),
            Error::DirectoryFull => write!(f, "directory is full"),
            Error::ReadOnly => write!(f, "filesystem is mounted read-only"),
            Error::NotFound => write!(f, "not found"),
            Error::Exists => write!(f, "already exists"),
            Error::NotEmpty => write!(f, "directory not empty"),
            Error::Unimplemented(what) => write!(f, "unimplemented: {what}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Look up the com_err description of a libext2fs error code.
pub fn ext2fs_error_message(code: Errcode) -> String {
    // SAFETY: error_message() only reads the error table registered by
    // libext2fs and returns a pointer to a static string.
    unsafe {
        let ptr = ext2fs_sys::error_message(code);
        if ptr.is_null() {
            format!("unknown error {code}")
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

/// Convert a libext2fs return code into a `Result`.
#[inline]
pub fn check(code: Errcode) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(Error::from_errcode(code))
    }
}

/// Convert a libext2fs return code into a `Result<T>` using `value`.
#[inline]
pub fn check_value<T>(code: Errcode, value: T) -> Result<T> {
    if code == 0 {
        Ok(value)
    } else {
        Err(Error::from_errcode(code))
    }
}
