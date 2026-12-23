use std::fmt;

/// The kind of a Tizen error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    PermissionDenied,
    NotSupported,
    NotFound,
    InvalidParameter,
    InvalidOperation,
    NoData,
    Busy,
    TimedOut,
    Canceled,
    OutOfMemory,
    Io,
    Other,
}

const TIZEN_PLATFORM_ERROR: i64 = -0x4000_0000;

impl ErrorKind {
    pub fn from_code(code: i64) -> ErrorKind {
        match code {
            -1 | -13 => ErrorKind::PermissionDenied,
            -2 => ErrorKind::NotFound,
            -5 => ErrorKind::Io,
            -12 => ErrorKind::OutOfMemory,
            -16 => ErrorKind::Busy,
            -22 => ErrorKind::InvalidParameter,
            -38 => ErrorKind::InvalidOperation,
            -61 => ErrorKind::NoData,
            -110 => ErrorKind::TimedOut,
            -125 => ErrorKind::Canceled,
            c if c == TIZEN_PLATFORM_ERROR + 1 => ErrorKind::TimedOut,
            c if c == TIZEN_PLATFORM_ERROR + 2 => ErrorKind::NotSupported,
            _ => ErrorKind::Other,
        }
    }
}

/// A vconf, Tizen library, SDB or I/O error.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// vconf failed or an override journal is damaged.
    Vconf(String),
    /// An SDB operation failed.
    Sdb(tizenforge_sdb::Error),
    /// Loading the vconf library failed.
    Sys(crate::vconf_ffi::Error),
    /// A Tizen library function failed.
    Failed {
        /// The name of the library function.
        call: &'static str,
        /// The error code that the function returned.
        code: i64,
    },
    /// A socket or file operation failed.
    Io(std::io::Error),
    /// A string contained a NUL byte.
    InvalidString(std::ffi::NulError),
}

/// A result with [`Error`] as the default error type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Vconf(message) => f.write_str(message),
            Error::Sdb(error) => write!(f, "{error}"),
            Error::Sys(error) => write!(f, "{error}"),
            Error::Failed { call, code } => match ErrorKind::from_code(*code) {
                ErrorKind::Other => write!(f, "{call} failed with {code}"),
                kind => write!(f, "{call} failed with {code} ({kind:?})"),
            },
            Error::Io(error) => write!(f, "{error}"),
            Error::InvalidString(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Sdb(error) => Some(error),
            Error::Sys(error) => Some(error),
            Error::Io(error) => Some(error),
            Error::InvalidString(error) => Some(error),
            _ => None,
        }
    }
}

impl From<tizenforge_sdb::Error> for Error {
    fn from(error: tizenforge_sdb::Error) -> Error {
        Error::Sdb(error)
    }
}

impl From<crate::vconf_ffi::Error> for Error {
    fn from(error: crate::vconf_ffi::Error) -> Error {
        Error::Sys(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Error {
        Error::Io(error)
    }
}

impl From<std::ffi::NulError> for Error {
    fn from(error: std::ffi::NulError) -> Error {
        Error::InvalidString(error)
    }
}

pub(crate) fn vconf_error(message: impl Into<String>) -> Error {
    Error::Vconf(message.into())
}

pub(crate) fn io_error(error: std::io::Error) -> Error {
    Error::Io(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_keep_their_messages_and_sources() {
        assert_eq!(vconf_error("vconf failed").to_string(), "vconf failed");
        let sdb: Error = tizenforge_sdb::Error::Lock("busy".into()).into();
        assert_eq!(sdb.to_string(), "busy");
        assert!(std::error::Error::source(&sdb).is_some());
        let sys: Error = crate::vconf_ffi::Error::Symbol { symbol: "f", reason: "missing".into() }.into();
        assert_eq!(sys.to_string(), "libvconf.so.0 has no f: missing");
        assert!(std::error::Error::source(&sys).is_some());
        let failed = Error::Failed { call: "f", code: -13 };
        assert_eq!(failed.to_string(), "f failed with -13 (PermissionDenied)");
        assert_eq!(ErrorKind::from_code(-1073741822), ErrorKind::NotSupported);
        assert_eq!(ErrorKind::from_code(-0x0194_0002), ErrorKind::Other);
        let io: Error = std::io::Error::from(std::io::ErrorKind::NotFound).into();
        assert!(matches!(io, Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound));
    }

    #[test]
    fn errors_are_send_sync_and_static() {
        fn check<T: Send + Sync + 'static>() {}
        check::<Error>();
    }
}
