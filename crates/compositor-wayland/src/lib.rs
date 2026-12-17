//! Native Wayland application endpoint for one authenticated graphical login.

pub mod endpoint;
pub mod protocols;

#[cfg(test)]
#[path = "endpoint_tests.rs"]
mod endpoint_tests;
