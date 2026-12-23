//! Core building blocks shared by every Javal Env binary.
//!
//! This crate holds pure logic: where files live ([`paths`]), how project
//! files are found and parsed ([`project`]), how installed versions are
//! matched ([`version`]) and the JSON-RPC protocol the daemon speaks
//! ([`rpc`]). The optional `ipc` feature adds the async transport used by
//! the daemon and CLI.

#![deny(unsafe_code)]

pub mod config;
pub mod format;
pub mod framework;
pub mod hosts;
pub mod module;
pub mod paths;
pub mod plugin;
pub mod project;
pub mod registry;
pub mod resolve;
pub mod rpc;
pub mod site;
pub mod site_template;
pub mod template;
pub mod version;

#[cfg(feature = "ipc")]
pub mod desktop;
#[cfg(feature = "ipc")]
pub mod ipc;
#[cfg(feature = "ipc")]
pub mod launch;

/// Product version, shared by all binaries built from this workspace.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Identifier used for every OS-level name (pipe, service, folders).
///
/// Javal is a parent brand with other products, so nothing in this project
/// may use the bare `javal` name on its own.
pub const PRODUCT_ID: &str = "javal-env";
