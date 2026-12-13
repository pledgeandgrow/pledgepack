//! Side features moved out of `pledgepack-core` (ROADMAP goal 25). The CLI
//! links this crate only when built with `--features extras`; the default
//! `pledge` binary does not contain them.

pub mod playground;
pub mod telemetry;
pub mod visual_regression;
