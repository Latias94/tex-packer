//! Errors from project parsing, discovery, decoding, packing, and publishing.
//!
//! Match [`PipelineError::Cancelled`] separately when a background job is
//! superseded. I/O and decoding errors carry the path associated with the failure.

use std::path::PathBuf;

use thiserror::Error;

/// Errors returned by the `tex-packer-pipeline` asset compiler.
#[derive(Debug, Error)]
pub enum PipelineError {
    /// A filesystem operation failed.
    #[error("I/O error at '{path}': {source}")]
    Io {
        /// Path involved in the failed operation.
        path: PathBuf,
        /// Underlying operating system error.
        #[source]
        source: std::io::Error,
    },

    /// TOML could not be parsed into the strict project schema.
    #[error("failed to parse manifest '{path}': {reason}")]
    ManifestParse {
        /// Manifest path supplied for diagnostics.
        path: PathBuf,
        /// Parser or deserializer diagnostic.
        reason: String,
    },

    /// A configuration or planned output violates a pipeline constraint.
    #[error("invalid manifest: {reason}")]
    InvalidManifest {
        /// Constraint that failed and the relevant setting or path.
        reason: String,
    },

    /// A source root is missing or directory traversal failed.
    #[error("failed to traverse '{path}': {reason}")]
    Walk {
        /// Source or entry that could not be visited.
        path: PathBuf,
        /// Explanation from the source check or directory walker.
        reason: String,
    },

    /// A source filter or sprite rule contains an invalid glob.
    #[error("invalid glob pattern '{pattern}': {reason}")]
    Glob {
        /// Pattern supplied by the project.
        pattern: String,
        /// Glob compiler diagnostic.
        reason: String,
    },

    /// Input bytes or decoded geometry could not be interpreted as expected.
    #[error("failed to decode image '{path}': {reason}")]
    Decode {
        /// File associated with the failed decode.
        path: PathBuf,
        /// Format, geometry, or resource constraint that failed.
        reason: String,
    },

    /// A texture or metadata encoder could not produce its output.
    #[error("failed to encode {format} output: {reason}")]
    Encode {
        /// Output format or encoder that reported the failure.
        format: &'static str,
        /// Encoder diagnostic or unsupported combination of options.
        reason: String,
    },

    /// Two inputs or expanded frames produced the same logical sprite key.
    #[error("duplicate sprite key '{key}' from '{first}' and '{second}'")]
    DuplicateSpriteKey {
        /// Conflicting key after normalization or frame expansion.
        key: String,
        /// Source that claimed the key first.
        first: PathBuf,
        /// Source that reused the key.
        second: PathBuf,
    },

    /// A secondary map is ambiguous or incompatible with its primary sprite.
    #[error("sprite '{key}' channel '{channel}' error: {reason}")]
    ChannelMismatch {
        /// Logical key of the primary sprite.
        key: String,
        /// Configured name of the affected map.
        channel: String,
        /// Pairing or geometry mismatch.
        reason: String,
    },

    /// A planned write would replace a protected input.
    #[error("output file '{output}' would overwrite input asset '{input}'")]
    OutputOverwritesInput {
        /// Proposed destination.
        output: PathBuf,
        /// Input that resolves to the same comparison key.
        input: PathBuf,
    },

    /// Discovery or frame expansion yielded no sprites.
    #[error("no input images matched any configured source")]
    NoInputsFound,

    /// The caller requested cancellation at a cooperative checkpoint.
    #[error("pipeline job cancelled")]
    Cancelled,

    /// Atlas preparation, rendering, or persistence failed in the core library.
    #[error(transparent)]
    Core(#[from] tex_packer_core::TexPackerError),

    /// A geometry or packing constraint failed in the layout library.
    #[error(transparent)]
    Layout(#[from] tex_packer_layout::LayoutError),

    /// JSON serialization or deserialization failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Result of a pipeline operation with [`PipelineError`] as its error type.
pub type Result<T> = std::result::Result<T, PipelineError>;
