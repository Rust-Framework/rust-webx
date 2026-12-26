//! S3-compatible object storage adapter for rust-webx.
//!
//! [`S3ObjectStore`] implements [`IObjectStore`](webx_core::storage::IObjectStore)
//! over the S3 REST API: single PUT/GET/HEAD/DELETE, multipart resumable
//! uploads, pre-signed PUT/GET URLs, and prefix listing (ListObjectsV2).
//! Signing is delegated to [`aws-sigv4`](https://crates.io/crates/aws-sigv4)
//! (SigV4); the adapter never hand-rolls signing cryptography.
//!
//! The HTTP transport and clock are injectable so tests can replay buffered
//! responses without opening a socket.
//!
//! # Compatibility
//!
//! This crate is a pure addition to the storage port: it implements the core
//! [`IObjectStore`] trait, including the optional `presign_get` /
//! `list_prefix` methods added by the core. Existing in-memory and filesystem
//! stores are untouched.

mod options;
mod signing;
mod store;
mod transport;
mod xml;

pub use options::S3Options;
pub use signing::{S3Clock, SystemClock};
pub use store::S3ObjectStore;
pub use transport::S3Transport;

#[cfg(test)]
mod tests;
