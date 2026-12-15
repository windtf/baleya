//! The realm host lock: a pure state machine ([`machine`]), the model it
//! follows ([`model`]), and the proofs that tie them together.
//!
//! docs/HOSTLOCK.md tells the design; specs/hostlock holds the TLA+ model
//! that TLC checks on small sizes.

// Verus checks this code, and Verus reads only plain `match`es and
// hand-written saturating arithmetic: clippy's style advice does not fit.
#![allow(clippy::style, clippy::complexity)]

pub mod machine;
pub mod model;
pub mod refine;

pub use machine::*;
