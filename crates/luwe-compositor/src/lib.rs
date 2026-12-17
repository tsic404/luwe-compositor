//! `luwe-compositor`: the per-login user compositor process.

pub mod app;
pub mod startup;

#[cfg(test)]
#[path = "session_tests.rs"]
mod session_tests;
