use std::path::PathBuf;

use thiserror::Error;

/// Result type alias for onetools.
pub type Result<T> = std::result::Result<T, OnetoolsError>;

/// Errors returned by onetools.
#[derive(Error, Debug)]
pub enum OnetoolsError {
    #[error("I/O error on {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("I/O error")]
    IoPlain(#[from] std::io::Error),

    #[error("{0}")]
    Onelib(#[from] onelib::error::OneError),

    #[error("unsupported format: {0}")]
    UnsupportedFormat(String),

    #[error("format error: {0}")]
    Format(String),

    #[error("{0}")]
    Usage(String),
}

/// Extension trait for attaching path context to [`std::io::Result`].
pub trait IoResultExt<T> {
    /// Attach a file path to an I/O error, converting it to [`OnetoolsError::Io`].
    fn with_path(self, path: impl Into<PathBuf>) -> Result<T>;
}

impl<T> IoResultExt<T> for std::io::Result<T> {
    fn with_path(self, path: impl Into<PathBuf>) -> Result<T> {
        self.map_err(|source| OnetoolsError::Io {
            path: path.into(),
            source,
        })
    }
}
