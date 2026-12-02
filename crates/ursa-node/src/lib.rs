//! The storage node, as a library: the binary in `main.rs`, and other crates' tests (the share
//! gateway's) run one in-process.

pub mod server;
pub mod store;
mod uptime;
