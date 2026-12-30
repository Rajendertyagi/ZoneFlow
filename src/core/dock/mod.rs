//! Pure Dock geometry, ownership registry, and non-blocking verification state machine (Layer 1).
//!
//! Zero Win32 calls, zero `unsafe`, zero I/O. Every invariant here is unit-testable
//! headlessly without creating OS windows.

mod geometry;
mod ownership;
mod queue;
mod relative;
#[cfg(test)]
mod tests;

pub use geometry::*;
pub use ownership::*;
pub use queue::*;
pub use relative::*;
