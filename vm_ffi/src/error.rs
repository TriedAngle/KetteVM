use crate::{TypeError, TypeId};
use core::fmt;

pub type FfiResult<T> = Result<T, FfiError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FfiError {
    NullPointer,
    DeadPointer,
    NotOwned,
    LibraryClosed,
    InvalidLibrary,
    LoadFailed(String),
    SymbolNotFound { name: String, message: String },
    NotCallable,
    NotAFunction(TypeId),
    VariadicCallback,
    UnsupportedType(TypeId),
    ArgCount { expected: usize, found: usize },
    InvalidArgument(&'static str),
    MismatchedType { expected: TypeId, found: TypeId },
    EmbeddedNul,
    InvalidUtf8,
    NotATypeObject,
    UnknownField(String),
    IndexOutOfBounds,
    AddressOverflow,
    NotAnArray(TypeId),
    OutOfMemory { size: usize, align: usize },
    UnsupportedAlignment(usize),
    NotAnObject(TypeId),
    Type(TypeError),
}

impl From<TypeError> for FfiError {
    fn from(error: TypeError) -> Self {
        Self::Type(error)
    }
}

impl fmt::Display for FfiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FfiError::NullPointer => write!(f, "null C pointer"),
            FfiError::DeadPointer => write!(f, "dead C pointer"),
            FfiError::NotOwned => write!(f, "C value does not own its storage"),
            FfiError::LibraryClosed => write!(f, "the owning C library was closed"),
            FfiError::InvalidLibrary => write!(f, "object is not a foreign library"),
            FfiError::LoadFailed(message) => write!(f, "failed to load library: {message}"),
            FfiError::SymbolNotFound { name, message } => {
                write!(f, "symbol '{name}' not found: {message}")
            }
            FfiError::NotCallable => write!(f, "value is not a C function"),
            FfiError::NotAFunction(id) => write!(f, "C type {id:?} is not a function type"),
            FfiError::VariadicCallback => {
                write!(f, "a variadic signature cannot be used as a callback")
            }
            FfiError::UnsupportedType(id) => write!(f, "C type {id:?} is not supported here yet"),
            FfiError::ArgCount { expected, found } => {
                write!(
                    f,
                    "wrong argument count: expected {expected}, found {found}"
                )
            }
            FfiError::InvalidArgument(reason) => write!(f, "invalid C argument: {reason}"),
            FfiError::MismatchedType { expected, found } => {
                write!(
                    f,
                    "C pointer type mismatch: expected {expected:?}, found {found:?}"
                )
            }
            FfiError::EmbeddedNul => write!(f, "string contains an interior NUL byte"),
            FfiError::InvalidUtf8 => write!(f, "C string is not valid UTF-8"),
            FfiError::NotATypeObject => write!(f, "value is not a C type"),
            FfiError::UnknownField(name) => write!(f, "unknown C field '{name}'"),
            FfiError::IndexOutOfBounds => write!(f, "C array index out of bounds"),
            FfiError::AddressOverflow => write!(f, "C pointer arithmetic overflowed"),
            FfiError::NotAnArray(id) => write!(f, "C type {id:?} is not an array"),
            FfiError::OutOfMemory { size, align } => {
                write!(f, "C allocation failed ({size} bytes, align {align})")
            }
            FfiError::UnsupportedAlignment(align) => {
                write!(f, "C type alignment {align} exceeds VM-backed storage")
            }
            FfiError::NotAnObject(id) => write!(f, "C type {id:?} is not an object type"),
            FfiError::Type(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for FfiError {}
