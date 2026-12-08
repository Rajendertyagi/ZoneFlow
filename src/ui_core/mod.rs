//! Pure UI logic shared by the GPUI frontend and tested by the default
//! (headless) suite. No GPUI types here: everything is plain data so the
//! geometry/workflow rules can be unit-tested without a window.

pub mod geometry;
pub mod selection;
pub mod templates;
pub mod workflow;
