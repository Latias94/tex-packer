use tex_packer_layout::LayoutError;
use thiserror::Error;

/// Unified error type for `tex-packer-core`.
#[derive(Debug, Error)]
pub enum TexPackerError {
    #[error("layout error: {0}")]
    Layout(#[from] LayoutError),

    #[cfg(feature = "image")]
    #[error("image error: {0}")]
    Image(#[from] image::ImageError),

    #[error("invalid pixel buffer: {reason}")]
    InvalidPixelBuffer { reason: String },

    #[error("invalid channel configuration: {reason}")]
    InvalidChannel { reason: String },

    #[error("invalid sampling configuration: {reason}")]
    InvalidSampling { reason: String },

    #[error("duplicate sprite key '{key}'")]
    DuplicateKey { key: String },

    #[error("input sprite list is empty")]
    EmptyInput,

    #[error("no packable sprites remain after trimming/filtering")]
    NoPackableInputs,

    #[error(
        "requested pixel allocation ({requested} bytes) exceeds configured limit ({limit} bytes)"
    )]
    AllocationLimitExceeded { requested: u128, limit: usize },

    #[error("invalid atlas document: {reason}")]
    InvalidDocument { reason: String },

    #[error("polygon error: {reason}")]
    InvalidPolygon { reason: String },

    #[error("runtime atlas error: {reason}")]
    Runtime { reason: String },
}

pub type Result<T> = std::result::Result<T, TexPackerError>;
