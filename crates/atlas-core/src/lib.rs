//! Atlas core library.
//!
//! UI-agnostic logic lives here so it can be tested without a display:
//! package backends, catalog merging, search ranking, the discover page, the AppImage manager,
//! app permissions and user configuration.

pub mod appimage;
pub mod auto_update;
pub mod backends;
pub mod cache;
pub mod catalog;
pub mod config;
pub mod discover;
pub mod error;
pub mod i18n;
pub mod icons;
pub mod launch;
pub mod memory;
pub mod model;
mod net;
pub mod operation;
pub mod permissions;
pub mod publisher;
pub mod search;
mod self_update;
pub mod store;
pub mod text;
pub mod timing;
pub mod updates;
pub mod version;
pub mod whats_new;

pub use error::{AtlasError, Result};

/// Application version, taken from the workspace manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
