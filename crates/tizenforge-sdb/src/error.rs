use std::fmt;

/// An SDB transport, lock, capture or I/O error.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// SDB handshake, stream or protocol failure.
    Protocol(String),
    /// The SDB lock is already held, timed out, or could not be opened.
    Lock(String),
    /// An appinstall capture failed or is damaged.
    Capture(String),
    /// A socket or file operation failed.
    Io(std::io::Error),
}

/// A result with [`Error`] as the default error type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Protocol(message) | Error::Lock(message) | Error::Capture(message) => f.write_str(message),
            Error::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Error {
        Error::Io(error)
    }
}

pub(crate) fn sdb_error(message: impl Into<String>) -> Error {
    Error::Protocol(message.into())
}

pub(crate) fn lock_error(message: impl Into<String>) -> Error {
    Error::Lock(message.into())
}

pub(crate) fn capture_error(message: impl Into<String>) -> Error {
    Error::Capture(message.into())
}

pub(crate) fn io_error(error: std::io::Error) -> Error {
    Error::Io(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_have_display_and_sources() {
        assert_eq!(sdb_error("sdb: bad").to_string(), "sdb: bad");
        assert_eq!(lock_error("sdb: busy").to_string(), "sdb: busy");
        assert_eq!(capture_error("capture failed").to_string(), "capture failed");
        let io = Error::from(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(matches!(&io, Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound));
        assert!(std::error::Error::source(&io).is_some());
        assert!(std::error::Error::source(&sdb_error("sdb: bad")).is_none());
    }
}
