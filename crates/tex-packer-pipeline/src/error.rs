use std::path::PathBuf;

use thiserror::Error;

/// Errors returned by the `tex-packer-pipeline` asset compiler.
#[derive(Debug, Error)]
pub enum PipelineError {
    #[error("I/O error at '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to parse manifest '{path}': {reason}")]
    ManifestParse { path: PathBuf, reason: String },

    #[error("invalid manifest: {reason}")]
    InvalidManifest { reason: String },

    #[error("failed to traverse '{path}': {reason}")]
    Walk { path: PathBuf, reason: String },

    #[error("invalid glob pattern '{pattern}': {reason}")]
    Glob { pattern: String, reason: String },

    #[error("failed to decode image '{path}': {reason}")]
    Decode { path: PathBuf, reason: String },

    #[error("failed to encode {format} output: {reason}")]
    Encode {
        format: &'static str,
        reason: String,
    },

    #[error("duplicate sprite key '{key}' from '{first}' and '{second}'")]
    DuplicateSpriteKey {
        key: String,
        first: PathBuf,
        second: PathBuf,
    },

    #[error("sprite '{key}' channel '{channel}' error: {reason}")]
    ChannelMismatch {
        key: String,
        channel: String,
        reason: String,
    },

    #[error("output file '{output}' would overwrite input asset '{input}'")]
    OutputOverwritesInput { output: PathBuf, input: PathBuf },

    #[error("no input images matched any configured source")]
    NoInputsFound,

    #[error("pipeline job cancelled")]
    Cancelled,

    #[error(transparent)]
    Core(#[from] tex_packer_core::TexPackerError),

    #[error(transparent)]
    Layout(#[from] tex_packer_layout::LayoutError),

    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, PipelineError>;
