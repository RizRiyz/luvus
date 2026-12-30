//! Transport-independent contract for Luvus Universal Harness Protocol 1.0.
//!
//! IPC owns transport framing and connection lifetime; the app dispatcher owns state.
//! This module is the shared discovery, schema, validation, and DTO boundary.

pub mod capabilities;
pub mod error;
pub mod host;
pub mod protocol;
pub mod schema;
pub mod topology;

pub const PROTOCOL_NAME: &str = "luvus-uhp";
pub const PROTOCOL_MAJOR: u64 = 1;
pub const PROTOCOL_MINOR: u64 = 0;

pub use capabilities::capabilities;
pub use schema::schema_bundle;
