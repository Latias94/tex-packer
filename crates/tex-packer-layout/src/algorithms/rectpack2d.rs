use alloc::vec::Vec;

use super::{RawPlacement, WorkItem};
use crate::geometry::Rect;

/// `rectpack2D`-style reverse-stack empty-space splitting packer.
///
/// Maintains a flat `Vec<Rect>` of disjoint empty spaces. Scans backwards from the
/// smallest/tightest recently created holes, splits the chosen space along the
/// longer leftover axis, and pushes the larger remainder before the smaller one so
/// the tail of the vector naturally holds the tightest spaces. Zero global pruning
/// or merging is needed, making this extremely cache-friendly and fast.
#[derive(Clone)]
pub(crate) struct RectPack2D {
    spaces: Vec<Rect>,
    remaining_area: u64,
}

impl RectPack2D {
    pub(crate) fn new(gw: u32, gh: u32) -> Self {
        let mut spaces = Vec::with_capacity(64);
        spaces.push(Rect::new(0, 0, gw, gh));
        Self {
            spaces,
            remaining_area: gw as u64 * gh as u64,
        }
    }

    #[inline]
    pub(crate) fn remaining_area(&self) -> u64 {
        self.remaining_area
    }

    #[inline]
    pub(crate) fn is_full(&self) -> bool {
        self.spaces.is_empty() || self.remaining_area == 0
    }

    pub(crate) fn try_place(&mut self, item: &WorkItem, work_idx: usize) -> Option<RawPlacement> {
        if item.grid_area() > self.remaining_area {
            return None;
        }
        // Scan backwards from the tail (tightest spaces first).
        for idx in (0..self.spaces.len()).rev() {
            let sp = self.spaces[idx];
            let upright = sp.w >= item.rw && sp.h >= item.rh;
            let rotated =
                item.allow_rot && item.rw != item.rh && sp.w >= item.rh && sp.h >= item.rw;

            let (pw, ph, is_rot) = match (upright, rotated) {
                (false, false) => continue,
                (true, false) => (item.rw, item.rh, false),
                (false, true) => (item.rh, item.rw, true),
                (true, true) => {
                    // Prefer exact fit or smaller short-side leftover.
                    let u_short = (sp.w - item.rw).min(sp.h - item.rh);
                    let r_short = (sp.w - item.rh).min(sp.h - item.rw);
                    if r_short < u_short {
                        (item.rh, item.rw, true)
                    } else {
                        (item.rw, item.rh, false)
                    }
                }
            };

            let gx = sp.x;
            let gy = sp.y;
            self.spaces.swap_remove(idx);

            let dw = sp.w - pw;
            let dh = sp.h - ph;

            match (dw > 0, dh > 0) {
                (false, false) => {}
                (true, false) => {
                    self.spaces.push(Rect::new(gx + pw, gy, dw, sp.h));
                }
                (false, true) => {
                    self.spaces.push(Rect::new(gx, gy + ph, sp.w, dh));
                }
                (true, true) => {
                    // Split along the longer leftover axis: push larger child first,
                    // smaller child second so smaller holes stay near the vector tail.
                    if dw > dh {
                        let bigger = Rect::new(gx + pw, gy, dw, sp.h);
                        let smaller = Rect::new(gx, gy + ph, pw, dh);
                        self.spaces.push(bigger);
                        self.spaces.push(smaller);
                    } else {
                        let bigger = Rect::new(gx, gy + ph, sp.w, dh);
                        let smaller = Rect::new(gx + pw, gy, dw, ph);
                        self.spaces.push(bigger);
                        self.spaces.push(smaller);
                    }
                }
            }

            self.remaining_area -= pw as u64 * ph as u64;
            return Some(RawPlacement {
                work_idx,
                gx,
                gy,
                gw: pw,
                gh: ph,
                rotated: is_rot,
            });
        }
        None
    }
}
