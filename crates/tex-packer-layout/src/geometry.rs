//! Pixel geometry for source images and atlas pages. Coordinates increase right
//! and down from the top left. A [`Rect`] may be empty, while an [`Extent`] may not.

use core::num::NonZeroU32;

use crate::error::{LayoutError, Result};

/// Strictly positive 2D dimensions `(width, height)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Extent {
    width: NonZeroU32,
    height: NonZeroU32,
}

impl Extent {
    /// Creates a validated positive extent.
    #[inline]
    pub const fn new(width: u32, height: u32) -> Result<Self> {
        match (NonZeroU32::new(width), NonZeroU32::new(height)) {
            (Some(width), Some(height)) => Ok(Self { width, height }),
            _ => Err(LayoutError::ZeroExtent { width, height }),
        }
    }

    /// Creates an extent from already non-zero dimensions.
    #[inline]
    pub const fn from_nonzero(width: NonZeroU32, height: NonZeroU32) -> Self {
        Self { width, height }
    }

    /// Returns the positive horizontal pixel count.
    #[inline]
    pub const fn width(self) -> u32 {
        self.width.get()
    }

    /// Returns the positive vertical pixel count.
    #[inline]
    pub const fn height(self) -> u32 {
        self.height.get()
    }

    /// Returns `(width, height)` in pixels.
    #[inline]
    pub const fn as_tuple(self) -> (u32, u32) {
        (self.width.get(), self.height.get())
    }

    /// Returns the pixel count without overflow.
    #[inline]
    pub const fn area(self) -> u128 {
        self.width.get() as u128 * self.height.get() as u128
    }

    /// Exchanges width and height for a quarter turn.
    #[inline]
    pub const fn swapped(self) -> Self {
        Self {
            width: self.height,
            height: self.width,
        }
    }

    /// Returns the longer dimension in pixels.
    #[inline]
    pub const fn max_side(self) -> u32 {
        let w = self.width.get();
        let h = self.height.get();
        if w >= h { w } else { h }
    }

    /// Returns the shorter dimension in pixels.
    #[inline]
    pub const fn min_side(self) -> u32 {
        let w = self.width.get();
        let h = self.height.get();
        if w <= h { w } else { h }
    }
}

/// Explicit 2D placement orientation inside an atlas page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Orientation {
    /// Keep the source axes unchanged (the default).
    #[default]
    Upright,
    /// Rotated 90 degrees clockwise when written into the atlas page.
    Rotated90Cw,
}

impl Orientation {
    /// Returns whether the placement exchanges the source axes.
    #[inline]
    pub const fn is_rotated(self) -> bool {
        matches!(self, Self::Rotated90Cw)
    }

    /// Maps source dimensions to the dimensions occupied on the page.
    #[inline]
    pub const fn apply(self, size: Extent) -> Extent {
        match self {
            Self::Upright => size,
            Self::Rotated90Cw => size.swapped(),
        }
    }
}

/// Half-open axis-aligned pixel rectangle `[x, x + w) × [y, y + h)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Left edge in pixels, inclusive.
    pub x: u32,
    /// Top edge in pixels, inclusive.
    pub y: u32,
    /// Width in pixels, possibly zero.
    pub w: u32,
    /// Height in pixels, possibly zero.
    pub h: u32,
}

impl Rect {
    /// Creates a rectangle from its top-left corner and dimensions, allowing empty rectangles.
    #[inline]
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    /// Places a positive extent at the given top-left pixel coordinate.
    #[inline]
    pub const fn from_extent(x: u32, y: u32, size: Extent) -> Self {
        Self {
            x,
            y,
            w: size.width(),
            h: size.height(),
        }
    }

    /// Returns the inclusive left edge.
    #[inline]
    pub const fn min_x(self) -> u32 {
        self.x
    }

    /// Returns the inclusive top edge.
    #[inline]
    pub const fn min_y(self) -> u32 {
        self.y
    }

    /// Exclusive right edge `x + w` in widened `u64` arithmetic.
    #[inline]
    pub const fn end_x(self) -> u64 {
        self.x as u64 + self.w as u64
    }

    /// Exclusive bottom edge `y + h` in widened `u64` arithmetic.
    #[inline]
    pub const fn end_y(self) -> u64 {
        self.y as u64 + self.h as u64
    }

    /// Exclusive right edge as `u32` if it fits without overflow.
    #[inline]
    pub const fn end_x_checked(self) -> Option<u32> {
        self.x.checked_add(self.w)
    }

    /// Exclusive bottom edge as `u32` if it fits without overflow.
    #[inline]
    pub const fn end_y_checked(self) -> Option<u32> {
        self.y.checked_add(self.h)
    }

    /// Returns the horizontal span in pixels.
    #[inline]
    pub const fn width(self) -> u32 {
        self.w
    }

    /// Returns the vertical span in pixels.
    #[inline]
    pub const fn height(self) -> u32 {
        self.h
    }

    /// Returns whether either dimension is zero.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// Returns the number of covered pixels in widened arithmetic.
    #[inline]
    pub const fn area(self) -> u128 {
        self.w as u128 * self.h as u128
    }

    /// Returns `true` if `inner` is non-empty and completely inside `self`.
    #[inline]
    pub const fn contains(self, inner: &Rect) -> bool {
        !self.is_empty()
            && !inner.is_empty()
            && inner.x >= self.x
            && inner.y >= self.y
            && inner.end_x() <= self.end_x()
            && inner.end_y() <= self.end_y()
    }

    /// Returns `true` if `self` and `other` have non-empty overlapping area.
    /// Touching edges do not intersect.
    #[inline]
    pub const fn intersects(self, other: &Rect) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && (self.x as u64) < other.end_x()
            && (other.x as u64) < self.end_x()
            && (self.y as u64) < other.end_y()
            && (other.y as u64) < self.end_y()
    }
}

/// Physical spacing and block-alignment reservation around packed sprites.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Spacing {
    /// Margin reserved around all four outer edges of every page.
    pub border: u32,
    /// Padding pixels reserved between neighboring allocations.
    pub gap: u32,
    /// Edge extrusion pixels reserved on every side of content.
    pub extrude: u32,
    /// Power/multiple alignment (in pixels) for allocation origins and sizes.
    /// Set to `1` for pixel alignment, `4` for BCn/ETC/ASTC 4×4 blocks, or `8` for 8×8 blocks.
    pub align: u32,
}

impl Default for Spacing {
    fn default() -> Self {
        Self {
            border: 0,
            gap: 2,
            extrude: 0,
            align: 1,
        }
    }
}

impl Spacing {
    /// No border, gap or extrusion, with single-pixel alignment.
    pub const ZERO: Self = Self {
        border: 0,
        gap: 0,
        extrude: 0,
        align: 1,
    };

    /// Validates spacing arithmetic and returns derived reservation values.
    pub(crate) fn validate(self) -> Result<ValidatedSpacing> {
        if self.align == 0 {
            return Err(LayoutError::InvalidSpacing {
                reason: "align must be at least 1",
            });
        }
        let extrude_twice = self
            .extrude
            .checked_mul(2)
            .ok_or(LayoutError::InvalidSpacing {
                reason: "extrude overflows u32",
            })?;
        let allocation_extra =
            extrude_twice
                .checked_add(self.gap)
                .ok_or(LayoutError::InvalidSpacing {
                    reason: "gap + 2*extrude overflows u32",
                })?;
        let leading_gap = self.gap / 2;
        let content_offset =
            self.extrude
                .checked_add(leading_gap)
                .ok_or(LayoutError::InvalidSpacing {
                    reason: "content offset overflows u32",
                })?;
        let origin_offset =
            align_up_checked(self.border, self.align).ok_or(LayoutError::InvalidSpacing {
                reason: "aligned border offset overflows u32",
            })?;
        let min_border_total =
            origin_offset
                .checked_add(self.border)
                .ok_or(LayoutError::InvalidSpacing {
                    reason: "border margins overflow u32",
                })?;
        Ok(ValidatedSpacing {
            border: self.border,
            align: self.align,
            origin_offset,
            min_border_total,
            allocation_extra,
            content_offset,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ValidatedSpacing {
    pub(crate) border: u32,
    pub(crate) align: u32,
    /// Aligned top-left origin inside a page (`>= border` and divisible by `align`).
    pub(crate) origin_offset: u32,
    /// Minimum total horizontal/vertical margin (`origin_offset + border`).
    pub(crate) min_border_total: u32,
    /// Extra pixels added around content before alignment rounding (`gap + 2*extrude`).
    pub(crate) allocation_extra: u32,
    /// Offset from `allocation.x/y` to `content.x/y` (`extrude + gap/2`).
    pub(crate) content_offset: u32,
}

impl ValidatedSpacing {
    /// Computes the usable grid dimensions (in units of `align`) inside a page of `page_size`.
    #[inline]
    pub(crate) fn usable_grid(self, page_size: Extent) -> Option<(u32, u32)> {
        let usable_w = page_size.width().checked_sub(self.min_border_total)?;
        let usable_h = page_size.height().checked_sub(self.min_border_total)?;
        let gw = usable_w / self.align;
        let gh = usable_h / self.align;
        if gw == 0 || gh == 0 {
            None
        } else {
            Some((gw, gh))
        }
    }

    /// Computes the reserved grid units `(rw, rh)` for an item of `content_size`.
    #[inline]
    pub(crate) fn reserve_grid(self, content_size: Extent) -> Option<(u32, u32)> {
        let raw_w = content_size.width().checked_add(self.allocation_extra)?;
        let raw_h = content_size.height().checked_add(self.allocation_extra)?;
        let gw = ceil_div_checked(raw_w, self.align)?;
        let gh = ceil_div_checked(raw_h, self.align)?;
        Some((gw, gh))
    }

    /// Converts a grid-space allocation back into pixel-space `(allocation, content)` rectangles.
    #[inline]
    pub(crate) fn materialize(
        self,
        gx: u32,
        gy: u32,
        gw: u32,
        gh: u32,
        content_size: Extent,
        orientation: Orientation,
    ) -> Option<(Rect, Rect)> {
        let ax = self
            .origin_offset
            .checked_add(gx.checked_mul(self.align)?)?;
        let ay = self
            .origin_offset
            .checked_add(gy.checked_mul(self.align)?)?;
        let aw = gw.checked_mul(self.align)?;
        let ah = gh.checked_mul(self.align)?;
        let allocation = Rect::new(ax, ay, aw, ah);
        let oriented = orientation.apply(content_size);
        let cx = ax.checked_add(self.content_offset)?;
        let cy = ay.checked_add(self.content_offset)?;
        let content = Rect::from_extent(cx, cy, oriented);
        debug_assert!(allocation.contains(&content));
        Some((allocation, content))
    }

    /// Computes minimal pixel page dimension required to hold allocations ending at `max_end_px`.
    #[inline]
    pub(crate) fn required_page_extent(self, max_end_x: u32, max_end_y: u32) -> Option<(u32, u32)> {
        Some((
            max_end_x.checked_add(self.border)?,
            max_end_y.checked_add(self.border)?,
        ))
    }
}

#[inline]
pub(crate) fn align_up_checked(value: u32, align: u32) -> Option<u32> {
    if align <= 1 {
        return Some(value);
    }
    let rem = value % align;
    if rem == 0 {
        Some(value)
    } else {
        value.checked_add(align - rem)
    }
}

#[inline]
pub(crate) fn ceil_div_checked(value: u32, divisor: u32) -> Option<u32> {
    if divisor == 0 {
        return None;
    }
    if value == 0 {
        return Some(0);
    }
    Some((value - 1) / divisor + 1)
}
