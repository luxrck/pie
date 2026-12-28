//! Native desktop API and optional Python-backed agent tool.
#[cfg(feature = "native")]
mod native;
#[cfg(feature = "native")]
pub use native::*;

#[cfg(feature = "tool")]
pub mod tool;
