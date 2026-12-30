//! Win32 windowing, movement, matching, input, and layout-apply engine (Layer 2).

mod apply;
mod dpi;
mod input;
mod matching;
mod mover;
#[cfg(test)]
pub(crate) mod tests;
mod window;

// Pure geometry lives in `engine_core`. Re-exporting keeps the exact `engine::*`
// API that the API layer and native loop call.
pub use crate::core::engine_core::{compute_zones, zone_by_id, Rect};
pub use apply::*;
pub use dpi::*;
pub use matching::*;
pub use mover::*;
pub use window::*;
