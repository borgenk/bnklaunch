//! Tooling for working on the launcher, compiled only under cfg(test) and
//! reached through make targets.
//!
//! The performance gate and the scan bench (perf), one frame drawn without a
//! compositor and what it measures out to (screenshot), and the encoder that
//! writes that frame to a file (png). The ways the UI can stall, provoked
//! through a fake compositor (stall). Page fault counts, for the tests and the
//! gate that hold down what a start touches (faults).

pub(crate) mod faults;
mod perf;
mod png;
mod screenshot;
mod stall;
