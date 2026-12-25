//! Shared wire protocol, detail previews, turn metrics, and image raster helpers for `xh`.
pub mod auth;
pub mod detail;
pub mod metrics;
pub mod protocol;
pub mod raster;
#[cfg(windows)]
pub mod winfs;
