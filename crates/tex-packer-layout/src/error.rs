//! Errors from geometry construction, page sizing, packing and allocator growth.

use core::fmt;

/// Errors returned by layout validation, offline packing, or dynamic allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    /// Zero width or height where a positive dimension is required.
    ZeroExtent {
        /// Requested width in pixels.
        width: u32,
        /// Requested height in pixels.
        height: u32,
    },
    /// Invalid spacing parameters (alignment == 0 or arithmetic overflow).
    InvalidSpacing {
        /// Spacing rule or arithmetic check that failed.
        reason: &'static str,
    },
    /// Page constraint leaves no valid page size under the requested shape and limit.
    InvalidPageConstraint {
        /// Constraint that prevented a legal page or tile configuration.
        reason: &'static str,
    },
    /// Empty item slice passed to offline packing.
    EmptyInput,
    /// Two input items share the same `LayoutItem::id`.
    DuplicateItemId {
        /// Repeated caller-assigned item ID.
        id: u32,
    },
    /// A single item (with spacing) cannot fit inside the largest legal page.
    ItemTooLarge {
        /// ID of the item that could not fit.
        id: u32,
        /// Unrotated content width in pixels.
        width: u32,
        /// Unrotated content height in pixels.
        height: u32,
        /// Maximum legal page width in pixels.
        max_width: u32,
        /// Maximum legal page height in pixels.
        max_height: u32,
    },
    /// A co-page affinity group cannot fit onto a single page under the largest legal page size.
    GroupTooLarge {
        /// Co-page affinity ID shared by the items.
        group: u32,
        /// Number of items in the group.
        item_count: usize,
        /// Maximum legal page width in pixels.
        max_width: u32,
        /// Maximum legal page height in pixels.
        max_height: u32,
    },
    /// Packing exceeded the configured `max_pages` budget.
    PageLimitExceeded {
        /// Configured page count limit.
        max_pages: u32,
        /// Number of items placed before reaching the limit.
        placed: usize,
        /// Number of items requested.
        total: usize,
    },
    /// Attempted to shrink a dynamic allocator along either axis during `grow`.
    InvalidGrow {
        /// Current width in pixels.
        old_width: u32,
        /// Current height in pixels.
        old_height: u32,
        /// Requested width in pixels.
        new_width: u32,
        /// Requested height in pixels.
        new_height: u32,
    },
    /// Internal or deserialized layout invariant failed verification.
    InvariantViolation {
        /// Layout consistency check that failed.
        reason: &'static str,
    },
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
            Self::GroupTooLarge {
                group,
                item_count,
                max_width,
                max_height,
            } => write!(
                f,
                "page group {group} ({item_count} items) cannot fit on a single page ({max_width}x{max_height})"
            ),
            Self::PageLimitExceeded {
                max_pages,
                placed,
                total,
            } => write!(
                f,
                "exceeded max_pages={max_pages} (placed {placed}/{total} items)"
            ),
            Self::InvalidGrow {
                old_width,
                old_height,
                new_width,
                new_height,
            } => write!(
                f,
                "cannot grow allocator from {old_width}x{old_height} to smaller {new_width}x{new_height}"
            ),
            Self::InvariantViolation { reason } => {
                write!(f, "layout invariant violation: {reason}")
            }
        }
    }
}

impl core::error::Error for LayoutError {}

/// Result of a fallible layout or allocator operation.
pub type Result<T> = core::result::Result<T, LayoutError>;
