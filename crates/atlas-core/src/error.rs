//! Error types shared across Atlas.

use std::io;
use std::path::PathBuf;

use crate::model::PackageFormat;

/// Convenience alias used throughout the crate.
pub type Result<T, E = AtlasError> = std::result::Result<T, E>;

/// All errors produced by `atlas-core`.
#[derive(Debug, thiserror::Error)]
pub enum AtlasError {
    /// Reading or writing a file failed.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    /// The configuration file could not be parsed or contains invalid values.
    #[error("configuration error: {0}")]
    Config(String),

    /// The tooling required by a backend (e.g. `flatpak`, `snapd`) is missing.
    #[error("{0} is not available on this system")]
    BackendUnavailable(PackageFormat),

    /// A package with the given id does not exist in the backend.
    #[error("{format} package not found: {id}")]
    NotFound { format: PackageFormat, id: String },

    /// Package metadata (e.g. AppStream) is missing or malformed.
    #[error("metadata error: {0}")]
    Metadata(String),

    /// A backend service (e.g. snapd) reported an error.
    #[error("{format} error: {message}")]
    Backend {
        format: PackageFormat,
        message: String,
    },

    /// An AppImage could not be read, integrated or updated.
    #[error("AppImage error: {0}")]
    AppImage(String),

    /// A network request failed.
    #[error("network error: {0}")]
    Network(String),

    /// An external command exited unsuccessfully.
    #[error("command `{command}` failed (exit code {code:?}): {stderr}")]
    CommandFailed {
        command: String,
        code: Option<i32>,
        stderr: String,
    },

    /// The user cancelled the operation.
    #[error("cancelled")]
    Cancelled,
}

impl AtlasError {
    /// Builds an [`AtlasError::Io`] for the given path.
    pub fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
