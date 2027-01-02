//! The core domain service library face: configuration, state, the
//! token store, and the domain gRPC service implementations. The
//! binary (`main.rs`) is a thin tonic assembly entry over this surface.

pub mod config;
pub mod data;

pub use state::{db_status, not_found_status, StatusResult};
pub mod server;
pub mod service;
pub mod state;
#[cfg(test)]
mod test_support;
pub mod token;
