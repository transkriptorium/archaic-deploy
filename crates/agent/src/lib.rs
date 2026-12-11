//! Per-host agent that runs the model servers.

pub mod nvml;
pub mod server;
pub mod wire;

pub use server::{router, serve};
