//! Failures from preparing, rendering, storing and updating atlases. Layout failures
//! retain the underlying [`LayoutError`] so callers can inspect page constraints.

use tex_packer_layout::LayoutError;
use thiserror::Error;

/// Unified error type for `tex-packer-core`.
#[derive(Debug, Error)]
pub enum TexPackerError {
    /// The layout kernel rejected dimensions, constraints or a placement.
    #[error("layout error: {0}")]
    Layout(#[from] LayoutError),

    /// The optional image adapter reported a codec or image error.
    #[cfg(feature = "image")]
    #[error("image error: {0}")]
    Image(#[from] image::ImageError),

    /// Pixel data does not match the requested surface or copy bounds.
    #[error("invalid pixel buffer: {reason}")]
    InvalidPixelBuffer {
        /// Failed size, stride, format or bounds check.
        reason: String,
    },

    /// Channel definitions or supplied sprite views are inconsistent.
    #[error("invalid channel configuration: {reason}")]
    InvalidChannel {
        /// Invalid channel name, format or dimension relationship.
        reason: String,
    },

    /// Filtering or alignment requirements cannot be satisfied.
    #[error("invalid sampling configuration: {reason}")]
    InvalidSampling {
        /// Invalid mip level, alignment or spacing calculation.
        reason: String,
    },

    /// Two inputs share a key under the reject-duplicates policy.
    #[error("duplicate sprite key '{key}'")]
    DuplicateKey {
        /// Repeated logical sprite name.
        key: String,
    },

    /// No sprites were supplied for packing.
    #[error("input sprite list is empty")]
    EmptyInput,

    /// Filtering removed every input sprite.
    #[error("no packable sprites remain after trimming/filtering")]
    NoPackableInputs,

    /// A requested allocation exceeded its byte budget or could not be reserved.
    #[error(
        "requested pixel allocation ({requested} bytes) exceeds configured limit ({limit} bytes)"
    )]
    AllocationLimitExceeded {
        /// Size of the requested storage in bytes.
        requested: u128,
        /// Applicable allocation ceiling in bytes.
        limit: usize,
    },

    /// Atlas metadata failed serialization, decoding or invariant checks.
    #[error("invalid atlas document: {reason}")]
    InvalidDocument {
        /// Wire format or atlas consistency error.
        reason: String,
    },

    /// Polygon construction or irregular placement failed.
    #[error("polygon error: {reason}")]
    InvalidPolygon {
        /// Invalid geometry or nesting failure.
        reason: String,
    },

    /// A live atlas operation could not be completed.
    #[error("runtime atlas error: {reason}")]
    Runtime {
        /// Failed runtime constraint or handle check.
        reason: String,
    },
}

/// Result type shared by offline and runtime atlas operations.
pub type Result<T> = std::result::Result<T, TexPackerError>;
