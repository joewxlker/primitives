#[cfg(not(feature = "loom"))]
pub(crate) use std::sync::Mutex;

#[cfg(feature = "loom")]
pub(crate) use loom::sync::Mutex;
