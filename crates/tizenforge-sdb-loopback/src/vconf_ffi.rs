// Runtime bindings for the vconf functions that the loopback override uses.
use std::ffi::{c_char, c_int};
use std::fmt;
use std::sync::OnceLock;

const NAMES: &[&str] = &["libvconf.so.0"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Library { reason: String },
    Symbol { symbol: &'static str, reason: String },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Library { reason } => write!(f, "missing {}: {reason}", NAMES[0]),
            Error::Symbol { symbol, reason } => write!(f, "{} has no {symbol}: {reason}", NAMES[0]),
        }
    }
}

impl std::error::Error for Error {}

pub struct Returned<T> {
    pub function: &'static str,
    pub value: T,
}

fn library() -> Result<&'static libloading::Library, Error> {
    static LIBRARY: OnceLock<Result<libloading::Library, Error>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            let mut first = None;
            for &name in NAMES {
                // SAFETY: the TV vconf library runs no code at load time that the app must know about.
                match unsafe { libloading::Library::new(name) } {
                    Ok(library) => return Ok(library),
                    Err(error) => {
                        first.get_or_insert(error.to_string());
                    }
                }
            }
            Err(Error::Library { reason: first.unwrap_or_default() })
        })
        .as_ref()
        .map_err(Clone::clone)
}

unsafe fn symbol<T: Copy>(name: &'static str) -> Result<T, Error> {
    let library = library()?;
    // SAFETY: the caller gives the type of the named vconf function.
    let symbol = unsafe { library.get::<T>(name.as_bytes()) }.map_err(|error| Error::Symbol { symbol: name, reason: error.to_string() })?;
    Ok(*symbol)
}

pub mod vconf {
    use super::{Returned, c_char, c_int, symbol};

    pub unsafe fn vconf_get_bool(key: *const c_char, value: *mut c_int) -> Result<Returned<c_int>, super::Error> {
        // SAFETY: the symbol name is a vconf function and the type matches its signature.
        let function: unsafe extern "C" fn(*const c_char, *mut c_int) -> c_int = unsafe { symbol("vconf_get_bool") }?;
        // SAFETY: the caller passes valid key and output pointers for this function.
        Ok(Returned { function: "vconf_get_bool", value: unsafe { function(key, value) } })
    }

    pub unsafe fn vconf_get_int(key: *const c_char, value: *mut c_int) -> Result<Returned<c_int>, super::Error> {
        // SAFETY: the symbol name is a vconf function and the type matches its signature.
        let function: unsafe extern "C" fn(*const c_char, *mut c_int) -> c_int = unsafe { symbol("vconf_get_int") }?;
        // SAFETY: the caller passes valid key and output pointers for this function.
        Ok(Returned { function: "vconf_get_int", value: unsafe { function(key, value) } })
    }

    pub unsafe fn vconf_get_dbl(key: *const c_char, value: *mut f64) -> Result<Returned<c_int>, super::Error> {
        // SAFETY: the symbol name is a vconf function and the type matches its signature.
        let function: unsafe extern "C" fn(*const c_char, *mut f64) -> c_int = unsafe { symbol("vconf_get_dbl") }?;
        // SAFETY: the caller passes valid key and output pointers for this function.
        Ok(Returned { function: "vconf_get_dbl", value: unsafe { function(key, value) } })
    }

    pub unsafe fn vconf_get_str(key: *const c_char) -> Result<Returned<*mut c_char>, super::Error> {
        // SAFETY: the symbol name is a vconf function and the type matches its signature.
        let function: unsafe extern "C" fn(*const c_char) -> *mut c_char = unsafe { symbol("vconf_get_str") }?;
        // SAFETY: the caller passes a valid key pointer for this function.
        Ok(Returned { function: "vconf_get_str", value: unsafe { function(key) } })
    }

    pub unsafe fn vconf_set_bool(key: *const c_char, value: c_int) -> Result<Returned<c_int>, super::Error> {
        // SAFETY: the symbol name is a vconf function and the type matches its signature.
        let function: unsafe extern "C" fn(*const c_char, c_int) -> c_int = unsafe { symbol("vconf_set_bool") }?;
        // SAFETY: the caller passes valid key and value arguments for this function.
        Ok(Returned { function: "vconf_set_bool", value: unsafe { function(key, value) } })
    }

    pub unsafe fn vconf_set_int(key: *const c_char, value: c_int) -> Result<Returned<c_int>, super::Error> {
        // SAFETY: the symbol name is a vconf function and the type matches its signature.
        let function: unsafe extern "C" fn(*const c_char, c_int) -> c_int = unsafe { symbol("vconf_set_int") }?;
        // SAFETY: the caller passes valid key and value arguments for this function.
        Ok(Returned { function: "vconf_set_int", value: unsafe { function(key, value) } })
    }

    pub unsafe fn vconf_set_dbl(key: *const c_char, value: f64) -> Result<Returned<c_int>, super::Error> {
        // SAFETY: the symbol name is a vconf function and the type matches its signature.
        let function: unsafe extern "C" fn(*const c_char, f64) -> c_int = unsafe { symbol("vconf_set_dbl") }?;
        // SAFETY: the caller passes valid key and value arguments for this function.
        Ok(Returned { function: "vconf_set_dbl", value: unsafe { function(key, value) } })
    }

    pub unsafe fn vconf_set_str(key: *const c_char, value: *const c_char) -> Result<Returned<c_int>, super::Error> {
        // SAFETY: the symbol name is a vconf function and the type matches its signature.
        let function: unsafe extern "C" fn(*const c_char, *const c_char) -> c_int = unsafe { symbol("vconf_set_str") }?;
        // SAFETY: the caller passes valid key and value pointers for this function.
        Ok(Returned { function: "vconf_set_str", value: unsafe { function(key, value) } })
    }

    pub unsafe fn vconf_sync_key(key: *const c_char) -> Result<Returned<c_int>, super::Error> {
        // SAFETY: the symbol name is a vconf function and the type matches its signature.
        let function: unsafe extern "C" fn(*const c_char) -> c_int = unsafe { symbol("vconf_sync_key") }?;
        // SAFETY: the caller passes a valid key pointer for this function.
        Ok(Returned { function: "vconf_sync_key", value: unsafe { function(key) } })
    }
}
