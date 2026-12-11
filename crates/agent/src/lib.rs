//! Per-host agent that runs the model servers.

pub mod client;
pub mod nvml;
pub mod server;
pub mod wire;

pub use client::{AgentClient, HttpProbe};
pub use server::{AgentPolicy, bearer, read_key_file, router, serve};
