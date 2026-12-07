//! Layer 1: local storage and external infrastructure.
//!
//! Depends only on `core`; owns configuration files, client-side configuration
//! rendering, ECH transport, the Mixin plugin host, and web-search probing.

pub mod clients;
pub mod config;
pub(crate) mod ech;
pub mod plugin_host;
pub mod web_search;
