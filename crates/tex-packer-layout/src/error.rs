use core::fmt;

/// Errors returned by layout validation, offline packing, or dynamic allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    /// Zero width or height where a positive dimension is required.
    ZeroExtent { width: u32, height: u32 },
    /// Invalid spacing parameters (alignment == 0 or arithmetic overflow).
    InvalidSpacing { reason: &'static str },
    /// Page constraint leaves no valid page size under the requested shape and limit.
    InvalidPageConstraint { reason: &'static str },
    /// Empty item slice passed to offline packing.
    EmptyInput,
    /// Two input items share the same `LayoutItem::id`.
    DuplicateItemId { id: u32 },
    /// A single item (with spacing) cannot fit inside the largest legal page.
    ItemTooLarge {
        id: u32,
        width: u32,
        height: u32,
        max_width: u32,
        max_height: u32,
    },
    /// Packing exceeded the configured `max_pages` budget.
    PageLimitExceeded {
        max_pages: u32,
        placed: usize,
        total: usize,
    },
    /// Internal or deserialized layout invariant failed verification.
    InvariantViolation { reason: &'static str },
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroExtent { width, height } => {
                write!(f, "extent must be positive, got {width}x{height}")
            }
            Self::InvalidSpacing { reason } => write!(f, "invalid spacing: {reason}"),
            Self::InvalidPageConstraint { reason } => {
                write!(f, "invalid page constraint: {reason}")
            }
            Self::EmptyInput => write!(f, "cannot pack an empty item list"),
            Self::DuplicateItemId { id } => write!(f, "duplicate layout item id {id}"),
            Self::ItemTooLarge {
                id,
                width,
                height,
                max_width,
                max_height,
            } => write!(
                f,
                "item {id} ({width}x{height}) exceeds largest legal page ({max_width}x{max_height})"
            ),
            Self::PageLimitExceeded {
                max_pages,
                placed,
                total,
            } => write!(
                f,
                "exceeded max_pages={max_pages} (placed {placed}/{total} items)"
            ),
            Self::InvariantViolation { reason } => {
                write!(f, "layout invariant violation: {reason}")
            }
        }
    }
}

impl core::error::Error for LayoutError {}

pub type Result<T> = core::result::Result<T, LayoutError>;
