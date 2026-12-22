//! Per-host agent that runs the model servers.

pub mod client;
pub mod figures;
pub mod nvml;
pub mod server;
pub mod wire;

pub use client::{AgentClient, HttpProbe};
pub use figures::Sampler;
pub use server::{
    AgentPolicy, bearer, figures_router, listen, read_key_file, read_only_router, router, serve,
};
