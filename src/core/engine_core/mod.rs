//! Pure, Win32-independent geometry for the tiling engine.
//!
//! This module holds the *only* platform-independent parts of the engine:
//! zone math, shared-boundary detection, snap guides, percent/pixel conversion
//! and the DWM border-compensation arithmetic. It has no dependency on the
//! `windows` crate and can be compiled and unit-tested on any platform.
//!
//! The remaining engine functions (window enumeration, movement, input, hotkey
//! polling) are Win32-specific and stay in `engine.rs`, which calls into these
//! helpers where useful. Do not move Win32 calls into this module.
//!
//! Several helpers are library-style APIs intended for the UI/API layer, so
//! they are not all called from the binary yet. Allow dead_code here rather
//! than dropping tested logic.

#![allow(dead_code)]

mod geometry;
mod keys;
mod launcher_rules;
#[cfg(test)]
mod tests;

pub use geometry::*;
pub use keys::*;
pub use launcher_rules::*;
