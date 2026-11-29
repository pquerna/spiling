// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Conservative integer grid for support area questions.
//!
//! Support asks set questions (where can a column stand, what does occupancy
//! exclude) that exact polygon Booleans answer slowly. Here every region is a
//! set of square cells in one fixed frame, stored as rows of `u64` words over
//! a tight row/word window. Every conversion rounds to a stated side:
//!
//! - [`Raster::outward`] marks every cell the region (or its dilation by an
//!   exact distance) touches: material, occupancy and voids;
//! - [`Raster::inward`] keeps only cells entirely inside: support space;
//! - [`Raster::contour`] returns polygons inside the cell set.
//!
//! Cells are closed squares. "Touches" includes boundary contact, so the
//! outward set is a superset of the exact cover and the inward set a subset.

use crate::{check_cancel, error};
use geo::{MultiPolygon, Polygon};
use spiling_contracts::manufacturing::{ManufacturingError, ManufacturingErrorCode};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Support grid cell edge in millimetres: the recorded ADR012 support
/// tolerance. Support domain, clearance and landing answers are computed on
/// cells of this size and always rounded to the safe side, so a support
/// boundary may sit up to a few cells inside the exact answer, never outside.
pub(super) const SUPPORT_CELL_MM: f64 = spiling_contracts::manufacturing::SUPPORT_GRID_CELL_MM;

/// Absolute guard against floating rounding in raster arithmetic. Outward
/// rasters widen by it and inward rasters lose it; it is far below a cell.
const GUARD_MM: f64 = 1.0e-7;
/// Integer ticks per support cell in the exact capsule raster.
const CAPSULE_TICKS: i64 = 128;

/// Cells of margin kept around the requested bounds.
const MARGIN_CELLS: f64 = 2.0;

/// Inward clip of every grid run end, and the distance within which a line
/// counts as lying on a cell boundary. It covers XYZ6 projection, so a
/// projected centreline point stays inside the closed cells it came from.
const RUN_CLIP_MM: f64 =
    2.0 * spiling_contracts::manufacturing::program_coordinates::XYZ6_QUANTUM_MM;

/// Fixed cell frame: cell `(col, row)` covers
/// `[ox + col·c, ox + (col + 1)·c] × [oy + row·c, oy + (row + 1)·c]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct CellFrame {
    origin: [f64; 2],
    cell: f64,
    cols: usize,
    rows: usize,
}

impl CellFrame {
    /// A frame over `bounds` plus a small margin, aligned to whole cells.
    pub(super) fn new(bounds: [[f64; 2]; 2], cell: f64) -> Result<Self, ManufacturingError> {
        let invalid = || {
            error(
                ManufacturingErrorCode::ResourceLimit,
                "support grid frame exceeds its integer cell range",
            )
        };
        if !(cell.is_finite() && cell > 0.0)
            || !bounds.iter().flatten().all(|v| v.is_finite())
            || bounds[0][0] > bounds[1][0]
            || bounds[0][1] > bounds[1][1]
        {
            return Err(error(
                ManufacturingErrorCode::NativeConditioningFailure,
                "support grid frame has non-finite or empty bounds",
            ));
        }
        let origin = [0, 1].map(|axis| ((bounds[0][axis] / cell).floor() - MARGIN_CELLS) * cell);
        let count = |axis: usize| -> Result<usize, ManufacturingError> {
            let span = ((bounds[1][axis] - origin[axis]) / cell).ceil() + MARGIN_CELLS;
            // Corner keys pack (col, row) into 32 bits each.
            if !(span.is_finite() && span >= 1.0 && span < f64::from(i32::MAX) - 2.0) {
                return Err(invalid());
            }
            Ok(span as usize)
        };
        Ok(Self {
            origin,
            cell,
            cols: count(0)?,
            rows: count(1)?,
        })
    }

    pub(super) fn bounds(&self) -> [[f64; 2]; 2] {
        [
            self.origin,
            [
                self.origin[0] + self.cols as f64 * self.cell,
                self.origin[1] + self.rows as f64 * self.cell,
            ],
        ]
    }

    /// Cell edge in millimetres.
    pub(super) fn cell(&self) -> f64 {
        self.cell
    }

    /// Bytes of one dense layer over the whole frame.
    pub(super) fn dense_bytes(&self) -> usize {
        self.cols
            .div_ceil(64)
            .saturating_mul(self.rows)
            .saturating_mul(8)
    }

    /// Columns and rows of the frame.
    pub(super) fn size(&self) -> [usize; 2] {
        [self.cols, self.rows]
    }

    /// Centre of cell `(col, row)` in millimetres.
    pub(super) fn centre(&self, col: usize, row: usize) -> [f64; 2] {
        [self.x(col as f64 + 0.5), self.y(row as f64 + 0.5)]
    }

    /// The cell holding `p` by floor, if inside the frame.
    pub(super) fn cell_of(&self, p: [f64; 2]) -> Option<[usize; 2]> {
        let u = (p[0] - self.origin[0]) / self.cell;
        let v = (p[1] - self.origin[1]) / self.cell;
        (u.is_finite()
            && v.is_finite()
            && u >= 0.0
            && v >= 0.0
            && u < self.cols as f64
            && v < self.rows as f64)
            .then_some([u as usize, v as usize])
    }

    fn x(&self, col: f64) -> f64 {
        self.origin[0] + col * self.cell
    }

    fn y(&self, row: f64) -> f64 {
        self.origin[1] + row * self.cell
    }

    /// Inclusive cell range whose closed cells meet `[lo, hi]` on one axis.
    fn touching(&self, axis: usize, lo: f64, hi: f64) -> Option<(usize, usize)> {
        let limit = if axis == 0 { self.cols } else { self.rows };
        let first = ((lo - GUARD_MM - self.origin[axis]) / self.cell).floor();
        let last = ((hi + GUARD_MM - self.origin[axis]) / self.cell).floor();
        if !(first.is_finite() && last.is_finite()) || last < 0.0 || first >= limit as f64 {
            return None;
        }
        Some((first.max(0.0) as usize, (last as usize).min(limit - 1)))
    }
}

/// A cell set over a tight `[row0, row0 + rows) × [word0, word0 + width)`
/// window. The empty set has no window, so equal sets compare equal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Bits {
    row0: usize,
    word0: usize,
    width: usize,
    data: Vec<u64>,
}

impl Bits {
    pub(super) fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub(super) fn bytes(&self) -> usize {
        self.data.capacity().saturating_mul(8)
    }

    fn rows(&self) -> usize {
        self.data.len().checked_div(self.width).unwrap_or(0)
    }

    fn row(&self, row: usize) -> Option<&[u64]> {
        let local = row.checked_sub(self.row0)?;
        (local < self.rows()).then(|| &self.data[local * self.width..(local + 1) * self.width])
    }

    /// Word `word` (frame index) of `row`, zero outside the window.
    fn word(&self, row: usize, word: usize) -> u64 {
        match (self.row(row), word.checked_sub(self.word0)) {
            (Some(bits), Some(local)) if local < self.width => bits[local],
            _ => 0,
        }
    }

    #[cfg(test)]
    pub(super) fn contains(&self, col: usize, row: usize) -> bool {
        self.word(row, col / 64) >> (col % 64) & 1 == 1
    }

    /// Millimetre extent of the window on `axis` (0: x, 1: y), or `None`
    /// when empty.
    pub(super) fn extent(&self, frame: &CellFrame, axis: usize) -> Option<[f64; 2]> {
        if self.is_empty() {
            return None;
        }
        Some(if axis == 0 {
            [
                frame.x((self.word0 * 64) as f64),
                frame.x(((self.word0 + self.width) * 64) as f64),
            ]
        } else {
            [
                frame.y(self.row0 as f64),
                frame.y((self.row0 + self.rows()) as f64),
            ]
        })
    }

    /// Number of set cells.
    pub(super) fn count(&self) -> usize {
        self.data.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Remove every cell of `other`.
    pub(super) fn subtract(&mut self, other: &Self) {
        if self.is_empty() || other.is_empty() {
            return;
        }
        let rows =
            self.row0.max(other.row0)..(self.row0 + self.rows()).min(other.row0 + other.rows());
        let words =
            self.word0.max(other.word0)..(self.word0 + self.width).min(other.word0 + other.width);
        if rows.is_empty() || words.is_empty() {
            return;
        }
        for row in rows {
            let from = (row - self.row0) * self.width;
            let theirs = (row - other.row0) * other.width;
            for word in words.clone() {
                self.data[from + word - self.word0] &= !other.data[theirs + word - other.word0];
            }
        }
        self.shrink();
    }

    /// Whether the two sets share a cell.
    pub(super) fn intersects(&self, other: &Self) -> bool {
        let rows =
            self.row0.max(other.row0)..(self.row0 + self.rows()).min(other.row0 + other.rows());
        let words =
            self.word0.max(other.word0)..(self.word0 + self.width).min(other.word0 + other.width);
        rows.into_iter().any(|row| {
            words
                .clone()
                .any(|word| self.word(row, word) & other.word(row, word) != 0)
        })
    }

    /// Whether any cell meets the closed millimetre rectangle.
    pub(super) fn meets_rect(&self, frame: &CellFrame, rect: [[f64; 2]; 2]) -> bool {
        if self.is_empty() {
            return false;
        }
        let (Some((c0, c1)), Some((r0, r1))) = (
            frame.touching(0, rect[0][0], rect[1][0]),
            frame.touching(1, rect[0][1], rect[1][1]),
        ) else {
            return false;
        };
        let rows = r0.max(self.row0)..=r1.min(self.row0 + self.rows() - 1);
        let (w0, w1) = (c0 / 64, c1 / 64);
        for row in rows {
            for word in w0.max(self.word0)..=w1.min(self.word0 + self.width - 1) {
                let mut mask = !0u64;
                if word == w0 {
                    mask &= !0u64 << (c0 % 64);
                }
                if word == w1 {
                    mask &= !0u64 >> (63 - c1 % 64);
                }
                if self.word(row, word) & mask != 0 {
                    return true;
                }
            }
        }
        false
    }

    /// Visit every set cell as `(col, row)`, row-major.
    pub(super) fn for_each_cell(&self, mut visit: impl FnMut(usize, usize)) {
        for r in 0..self.rows() {
            for (w, &word) in self.data[r * self.width..(r + 1) * self.width]
                .iter()
                .enumerate()
            {
                for_bits(word, |bit| {
                    visit((self.word0 + w) * 64 + bit, self.row0 + r)
                });
            }
        }
    }

    /// Whether any set cell `(col, row)` satisfies `predicate`.
    pub(super) fn any_cell(&self, mut predicate: impl FnMut(usize, usize) -> bool) -> bool {
        for r in 0..self.rows() {
            for (w, &word) in self.data[r * self.width..(r + 1) * self.width]
                .iter()
                .enumerate()
            {
                let mut bits = word;
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    if predicate((self.word0 + w) * 64 + bit, self.row0 + r) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Restore the tight window after cells were removed.
    fn shrink(&mut self) {
        let rows = self.rows();
        let width = self.width;
        let live_row = |r: usize| {
            self.data[r * width..(r + 1) * width]
                .iter()
                .any(|w| *w != 0)
        };
        let Some(first) = (0..rows).find(|&r| live_row(r)) else {
            *self = Self::default();
            return;
        };
        let last = (first..rows).rev().find(|&r| live_row(r)).unwrap_or(first);
        let column = |w: usize| (first..=last).any(|r| self.data[r * width + w] != 0);
        let left = (0..width).find(|&w| column(w)).unwrap_or(0);
        let right = (left..width).rev().find(|&w| column(w)).unwrap_or(left);
        let new_width = right - left + 1;
        if first == 0 && last + 1 == rows && new_width == width {
            return;
        }
        let mut at = 0;
        for r in first..=last {
            for w in left..=right {
                self.data[at] = self.data[r * width + w];
                at += 1;
            }
        }
        self.data.truncate(at);
        self.data.shrink_to_fit();
        self.row0 += first;
        self.word0 += left;
        self.width = new_width;
    }
}

/// Cells of a closed capsule that lie outside a kept set: how many and the
/// closed millimetre box around them (widened by the raster guard). Cells
/// beyond the frame are never kept.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Escape {
    pub(super) cells: usize,
    pub(super) bounds: [[f64; 2]; 2],
}

impl CellFrame {
    /// Unclamped inclusive cell indexes whose closed cells meet `[lo, hi]`.
    fn cell_span(&self, axis: usize, lo: f64, hi: f64) -> Option<(i64, i64)> {
        let first = ((lo - GUARD_MM - self.origin[axis]) / self.cell).floor();
        let last = ((hi + GUARD_MM - self.origin[axis]) / self.cell).floor();
        let limit = f64::from(i32::MAX);
        (first.is_finite() && last.is_finite() && first.abs() < limit && last.abs() < limit)
            .then_some((first as i64, last as i64))
    }

    /// Every cell meeting the closed capsule of `ab` and `radius` that is not
    /// in `kept`, rasterized outward exactly as [`Raster::capsules`] does but
    /// without clipping to the frame. Returns the escape, if any, and the
    /// rows and words inspected.
    pub(super) fn escaped(
        &self,
        kept: &Bits,
        a: [f64; 2],
        b: [f64; 2],
        radius: f64,
    ) -> Result<(Option<Escape>, usize), ManufacturingError> {
        let invalid = || {
            error(
                ManufacturingErrorCode::NativeConditioningFailure,
                "support grid capsule has non-finite coordinates",
            )
        };
        if !(a.iter().chain(&b).all(|v| v.is_finite()) && radius.is_finite() && radius >= 0.0) {
            return Err(invalid());
        }
        let (r0, r1) = self
            .cell_span(1, a[1].min(b[1]) - radius, a[1].max(b[1]) + radius)
            .ok_or_else(invalid)?;
        let (cols, rows) = (self.cols as i64, self.rows as i64);
        let mut cells = 0usize;
        let mut work = 0usize;
        let mut lo = [i64::MAX; 2];
        let mut hi = [i64::MIN; 2];
        let mut mark = |count: usize, from: i64, to: i64, row: i64| {
            cells = cells.saturating_add(count);
            lo = [lo[0].min(from), lo[1].min(row)];
            hi = [hi[0].max(to), hi[1].max(row)];
        };
        let capsule = Capsule::new(a, b, radius);
        for row in r0..=r1 {
            work = work.saturating_add(1);
            let band = [
                self.y(row as f64) - GUARD_MM,
                self.y(row as f64 + 1.0) + GUARD_MM,
            ];
            let Some((x0, x1)) = capsule.band(band) else {
                continue;
            };
            let (c0, c1) = self.cell_span(0, x0, x1).ok_or_else(invalid)?;
            if row < 0 || row >= rows {
                mark((c1 - c0 + 1) as usize, c0, c1, row);
                continue;
            }
            if c0 < 0 {
                let to = c1.min(-1);
                mark((to - c0 + 1) as usize, c0, to, row);
            }
            if c1 >= cols {
                let from = c0.max(cols);
                mark((c1 - from + 1) as usize, from, c1, row);
            }
            let (from, to) = (c0.max(0), c1.min(cols - 1));
            if from > to {
                continue;
            }
            let (from, to) = (from as usize, to as usize);
            for word in from / 64..=to / 64 {
                work = work.saturating_add(1);
                let mut mask = !0u64;
                if word == from / 64 {
                    mask &= !0u64 << (from % 64);
                }
                if word == to / 64 {
                    mask &= !0u64 >> (63 - to % 64);
                }
                let missing = mask & !kept.word(row as usize, word);
                if missing != 0 {
                    let first = (word * 64) as i64 + i64::from(missing.trailing_zeros());
                    let last = (word * 64 + 63) as i64 - i64::from(missing.leading_zeros());
                    mark(missing.count_ones() as usize, first, last, row);
                }
            }
        }
        let escape = (cells > 0).then(|| Escape {
            cells,
            bounds: [
                [
                    (self.x(lo[0] as f64) - GUARD_MM).next_down(),
                    (self.y(lo[1] as f64) - GUARD_MM).next_down(),
                ],
                [
                    (self.x(hi[0] as f64 + 1.0) + GUARD_MM).next_up(),
                    (self.y(hi[1] as f64 + 1.0) + GUARD_MM).next_up(),
                ],
            ],
        });
        Ok((escape, work))
    }
}

/// One horizontal run of cells, `to` exclusive.
#[derive(Clone, Copy)]
struct Span {
    row: u32,
    from: u32,
    to: u32,
}

/// Result of one GPU down-sweep chunk: per-channel per-layer active cells and
/// per-channel outgoing carry.
pub(super) type DownSweepResult = (Vec<Vec<Option<Bits>>>, Vec<Bits>);

/// One group's capsules in kernel ticks and the rows `[first, count]` each
/// can reach.
type KernelPieces = (Vec<[i64; 5]>, Vec<[u32; 2]>);

/// One capsule of a raster batch: segment `a`–`b` grown by `radius`.
#[derive(Clone, Copy)]
pub(super) struct CapsuleInput {
    pub(super) a: [f64; 2],
    pub(super) b: [f64; 2],
    pub(super) radius: f64,
}

/// Rasterizer and set algebra in one frame, with shared byte admission,
/// work counting and cancellation.
pub(super) struct Raster<'a> {
    pub(super) frame: CellFrame,
    pub(super) cancel: &'a AtomicBool,
    /// Admits `bytes` of additional live grid allocation or refuses.
    pub(super) admit: &'a (dyn Fn(usize) -> Result<(), ManufacturingError> + Sync),
    pub(super) work: AtomicUsize,
}

impl Raster<'_> {
    pub(super) fn charge(&self, amount: usize) {
        self.work.fetch_add(amount, Ordering::Relaxed);
    }

    /// Work counted since the last call.
    pub(super) fn take_work(&self) -> usize {
        self.work.swap(0, Ordering::Relaxed)
    }

    pub(super) fn reserve<T>(
        &self,
        values: &mut Vec<T>,
        additional: usize,
    ) -> Result<(), ManufacturingError> {
        let needed = values.len().saturating_add(additional);
        if needed <= values.capacity() {
            return Ok(());
        }
        let capacity = needed.max(values.capacity().saturating_mul(2)).max(16);
        (self.admit)(capacity.saturating_mul(std::mem::size_of::<T>()))?;
        values
            .try_reserve_exact(capacity - values.len())
            .map_err(|_| {
                error(
                    ManufacturingErrorCode::ResourceLimit,
                    "support grid allocation refused",
                )
            })
    }

    fn zeroed(&self, words: usize) -> Result<Vec<u64>, ManufacturingError> {
        let mut data = Vec::new();
        self.reserve(&mut data, words)?;
        data.resize(words, 0);
        self.charge(words);
        Ok(data)
    }

    pub(super) fn union(&self, a: &Bits, b: &Bits) -> Result<Bits, ManufacturingError> {
        if a.is_empty() {
            return Ok(b.clone());
        }
        if b.is_empty() {
            return Ok(a.clone());
        }
        let row0 = a.row0.min(b.row0);
        let row1 = (a.row0 + a.rows()).max(b.row0 + b.rows());
        let word0 = a.word0.min(b.word0);
        let width = (a.word0 + a.width).max(b.word0 + b.width) - word0;
        let mut data = self.zeroed((row1 - row0) * width)?;
        for source in [a, b] {
            for r in 0..source.rows() {
                let to = (source.row0 + r - row0) * width + source.word0 - word0;
                for (dst, src) in data[to..to + source.width]
                    .iter_mut()
                    .zip(&source.data[r * source.width..(r + 1) * source.width])
                {
                    *dst |= src;
                }
            }
        }
        Ok(Bits {
            row0,
            word0,
            width,
            data,
        })
    }

    pub(super) fn intersection(&self, a: &Bits, b: &Bits) -> Result<Bits, ManufacturingError> {
        let row0 = a.row0.max(b.row0);
        let row1 = (a.row0 + a.rows()).min(b.row0 + b.rows());
        let word0 = a.word0.max(b.word0);
        let word1 = (a.word0 + a.width).min(b.word0 + b.width);
        if a.is_empty() || b.is_empty() || row0 >= row1 || word0 >= word1 {
            return Ok(Bits::default());
        }
        let width = word1 - word0;
        let mut data = self.zeroed((row1 - row0) * width)?;
        for row in row0..row1 {
            for word in word0..word1 {
                data[(row - row0) * width + word - word0] = a.word(row, word) & b.word(row, word);
            }
        }
        let mut bits = Bits {
            row0,
            word0,
            width,
            data,
        };
        bits.shrink();
        Ok(bits)
    }

    /// Cells of `a` not in `b`.
    pub(super) fn difference(&self, a: &Bits, b: &Bits) -> Result<Bits, ManufacturingError> {
        let mut data = self.zeroed(a.data.len())?;
        data.copy_from_slice(&a.data);
        let mut bits = Bits { data, ..*a };
        bits.subtract(b);
        Ok(bits)
    }

    fn bits_of(&self, spans: &[Span]) -> Result<Bits, ManufacturingError> {
        let Some(first) = spans.first() else {
            return Ok(Bits::default());
        };
        let (mut row0, mut row1, mut col0, mut col1) = (first.row, first.row, first.from, first.to);
        for span in spans {
            row0 = row0.min(span.row);
            row1 = row1.max(span.row);
            col0 = col0.min(span.from);
            col1 = col1.max(span.to);
        }
        let (row0, rows) = (row0 as usize, (row1 - row0) as usize + 1);
        let word0 = col0 as usize / 64;
        let width = (col1 as usize - 1) / 64 + 1 - word0;
        let mut data = self.zeroed(rows * width)?;
        for span in spans {
            let row = &mut data[(span.row as usize - row0) * width..][..width];
            set_range(
                row,
                span.from as usize - word0 * 64,
                span.to as usize - word0 * 64,
            );
        }
        self.charge(spans.len());
        let mut bits = Bits {
            row0,
            word0,
            width,
            data,
        };
        bits.shrink();
        Ok(bits)
    }

    /// Every cell touching any polygon at zero radius (`interior` plus exact
    /// cell-segment intersections), writing directly into one pre-sized bitmap
    /// without capsule splitting or intermediate span buffering.
    pub(super) fn outward_zero(
        &self,
        polygons: &[&Polygon<f64>],
    ) -> Result<Bits, ManufacturingError> {
        if polygons.is_empty() {
            return Ok(Bits::default());
        }
        let frame = &self.frame;
        let mut r_min = frame.rows;
        let mut r_max = 0usize;
        let mut c_min = frame.cols;
        let mut c_max = 0usize;
        let mut any = false;
        for polygon in polygons {
            let (mut x0, mut y0, mut x1, mut y1) = (
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            );
            for coord in std::iter::once(polygon.exterior())
                .chain(polygon.interiors())
                .flat_map(|ring| ring.0.iter())
            {
                if !(coord.x.is_finite() && coord.y.is_finite()) {
                    return Err(error(
                        ManufacturingErrorCode::NativeConditioningFailure,
                        "support grid polygon has non-finite coordinates",
                    ));
                }
                x0 = x0.min(coord.x);
                y0 = y0.min(coord.y);
                x1 = x1.max(coord.x);
                y1 = y1.max(coord.y);
            }
            if x0 <= x1
                && let (Some((cr0, cr1)), Some((cc0, cc1))) =
                    (frame.touching(1, y0, y1), frame.touching(0, x0, x1))
            {
                r_min = r_min.min(cr0);
                r_max = r_max.max(cr1);
                c_min = c_min.min(cc0);
                c_max = c_max.max(cc1);
                any = true;
            }
        }
        if !any {
            return Ok(Bits::default());
        }
        let row0 = r_min;
        let rows = r_max - r_min + 1;
        let word0 = c_min / 64;
        let width = c_max / 64 + 1 - word0;
        let col_origin = word0 * 64;
        let col_limit = col_origin + width * 64;
        let mut data = self.zeroed(rows * width)?;
        let mut crossings: Vec<(u32, f64)> = Vec::new();
        let mut row_counts: Vec<u32> = Vec::new();
        let mut bucketed: Vec<f64> = Vec::new();
        let mut total_work = 0usize;
        let ox = frame.origin[0];
        let oy = frame.origin[1];
        let cell = frame.cell;
        let inv_cell = 1.0 / cell;
        let cols_f = frame.cols as f64;
        let rows_f = frame.rows as f64;
        let centre = |x: f64| ((x - ox) * inv_cell - 0.5).ceil();
        for polygon in polygons {
            check_cancel(self.cancel)?;
            crossings.clear();
            for [a, b] in edges(polygon) {
                if a[1] != b[1] {
                    let (lo, hi) = (a[1].min(b[1]), a[1].max(b[1]));
                    let first = ((lo - oy) * inv_cell - 1.5).ceil().max(0.0);
                    let last = ((hi - oy) * inv_cell + 0.5).ceil().min(rows_f);
                    if !(first.is_finite() && last.is_finite()) {
                        return Err(error(
                            ManufacturingErrorCode::NativeConditioningFailure,
                            "support grid polygon has non-finite coordinates",
                        ));
                    }
                    let (first, last) = (first as usize, last.max(0.0) as usize);
                    if first < last {
                        self.reserve(&mut crossings, last - first)?;
                        total_work = total_work.saturating_add(last - first);
                        let dx_over_dy = (b[0] - a[0]) / (b[1] - a[1]);
                        for row in first..last {
                            let y = oy + (row as f64 + 0.5) * cell;
                            if (a[1] <= y) == (b[1] <= y) {
                                continue;
                            }
                            let x = a[0] + (y - a[1]) * dx_over_dy;
                            crossings.push((row as u32, x));
                        }
                    }
                }
                let Some((er0, er1)) = frame.touching(1, a[1].min(b[1]), a[1].max(b[1])) else {
                    continue;
                };
                let er0 = er0.max(row0);
                let er1 = er1.min(row0 + rows - 1);
                if er0 > er1 {
                    continue;
                }
                total_work = total_work.saturating_add(er1 - er0 + 1);
                if a[1] == b[1] {
                    let u0 = (a[0].min(b[0]) - GUARD_MM - ox) * inv_cell;
                    let u1 = (a[0].max(b[0]) + GUARD_MM - ox) * inv_cell;
                    if u1 >= 0.0 && u0 < cols_f {
                        let ec0 = if u0 <= 0.0 { 0 } else { u0 as usize };
                        let ec1 = (u1 as usize).min(frame.cols - 1);
                        let from = ec0.max(col_origin);
                        let to = (ec1 + 1).min(col_limit);
                        if from < to {
                            for row in er0..=er1 {
                                let slice = &mut data[(row - row0) * width..][..width];
                                set_range(slice, from - col_origin, to - col_origin);
                            }
                        }
                    }
                } else {
                    let (p, q) = if a[1] < b[1] { (a, b) } else { (b, a) };
                    let inv_dy = 1.0 / (q[1] - p[1]);
                    let dx = q[0] - p[0];
                    for row in er0..=er1 {
                        let sy0 = oy + row as f64 * cell - GUARD_MM;
                        let sy1 = oy + (row + 1) as f64 * cell + GUARD_MM;
                        let t0 = ((sy0 - p[1]) * inv_dy).clamp(0.0, 1.0);
                        let t1 = ((sy1 - p[1]) * inv_dy).clamp(0.0, 1.0);
                        let x0 = p[0] + dx * t0;
                        let x1 = p[0] + dx * t1;
                        let (lo_x, hi_x) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
                        let u0 = (lo_x - GUARD_MM - ox) * inv_cell;
                        let u1 = (hi_x + GUARD_MM - ox) * inv_cell;
                        if u1 >= 0.0 && u0 < cols_f {
                            let ec0 = if u0 <= 0.0 { 0 } else { u0 as usize };
                            let ec1 = (u1 as usize).min(frame.cols - 1);
                            let from = ec0.max(col_origin);
                            let to = (ec1 + 1).min(col_limit);
                            if from < to {
                                let slice = &mut data[(row - row0) * width..][..width];
                                set_range(slice, from - col_origin, to - col_origin);
                            }
                        }
                    }
                }
            }
            if crossings.len() > 64 && rows <= 65_536 {
                row_counts.clear();
                row_counts.resize(rows, 0);
                let mut total_in_window = 0usize;
                for &(r, _) in &crossings {
                    let r = r as usize;
                    if r >= row0 && r < row0 + rows {
                        row_counts[r - row0] += 1;
                        total_in_window += 1;
                    }
                }
                let mut odd_row = false;
                let mut offset = 0usize;
                for count in &mut row_counts {
                    let c = *count as usize;
                    if !c.is_multiple_of(2) {
                        odd_row = true;
                        break;
                    }
                    *count = offset as u32;
                    offset += c;
                }
                if odd_row || !crossings.len().is_multiple_of(2) {
                    return Err(error(
                        ManufacturingErrorCode::NativeConditioningFailure,
                        "support grid polygon ring is not closed",
                    ));
                }
                bucketed.resize(total_in_window, 0.0);
                let mut cursor = row_counts.clone();
                for &(r, x) in &crossings {
                    let r = r as usize;
                    if r >= row0 && r < row0 + rows {
                        let slot = &mut cursor[r - row0];
                        bucketed[*slot as usize] = x;
                        *slot += 1;
                    }
                }
                for rel in 0..rows {
                    let start = row_counts[rel] as usize;
                    let end = cursor[rel] as usize;
                    if start == end {
                        continue;
                    }
                    let xs = &mut bucketed[start..end];
                    if xs.len() == 2 {
                        if xs[0] > xs[1] {
                            xs.swap(0, 1);
                        }
                    } else {
                        xs.sort_unstable_by(f64::total_cmp);
                    }
                    let slice = &mut data[rel * width..][..width];
                    for &[from_x, to_x] in xs.as_chunks::<2>().0 {
                        let from = (centre(from_x).clamp(0.0, cols_f) as usize).max(col_origin);
                        let to = (centre(to_x).clamp(0.0, cols_f) as usize).min(col_limit);
                        if from < to {
                            set_range(slice, from - col_origin, to - col_origin);
                        }
                    }
                }
            } else {
                crossings.sort_unstable_by(|p, q| p.0.cmp(&q.0).then(p.1.total_cmp(&q.1)));
                let (pairs, odd) = crossings.as_chunks::<2>();
                for &[(row, from), (other, to)] in pairs {
                    if row != other || !odd.is_empty() {
                        return Err(error(
                            ManufacturingErrorCode::NativeConditioningFailure,
                            "support grid polygon ring is not closed",
                        ));
                    }
                    let row = row as usize;
                    if row < row0 || row >= row0 + rows {
                        continue;
                    }
                    let from = (centre(from).clamp(0.0, cols_f) as usize).max(col_origin);
                    let to = (centre(to).clamp(0.0, cols_f) as usize).min(col_limit);
                    if from < to {
                        let slice = &mut data[(row - row0) * width..][..width];
                        set_range(slice, from - col_origin, to - col_origin);
                    }
                }
            }
        }
        self.charge(total_work);
        let mut bits = Bits {
            row0,
            word0,
            width,
            data,
        };
        bits.shrink();
        Ok(bits)
    }

    fn union_many(&self, parts: &[Bits]) -> Result<Bits, ManufacturingError> {
        let mut iter = parts.iter().filter(|b| !b.is_empty());
        let Some(first) = iter.next() else {
            return Ok(Bits::default());
        };
        let mut row0 = first.row0;
        let mut row1 = first.row0 + first.rows();
        let mut word0 = first.word0;
        let mut word1 = first.word0 + first.width;
        let mut count = 1usize;
        for part in iter {
            row0 = row0.min(part.row0);
            row1 = row1.max(part.row0 + part.rows());
            word0 = word0.min(part.word0);
            word1 = word1.max(part.word0 + part.width);
            count += 1;
        }
        if count == 1 {
            return Ok(first.clone());
        }
        let width = word1 - word0;
        let mut data = self.zeroed((row1 - row0) * width)?;
        for part in parts.iter().filter(|b| !b.is_empty()) {
            for r in 0..part.rows() {
                let to = (part.row0 + r - row0) * width + part.word0 - word0;
                for (dst, src) in data[to..to + part.width]
                    .iter_mut()
                    .zip(&part.data[r * part.width..(r + 1) * part.width])
                {
                    *dst |= src;
                }
            }
        }
        Ok(Bits {
            row0,
            word0,
            width,
            data,
        })
    }

    /// [`Self::outward_zero`] over many polygon groups in parallel, splitting
    /// large groups across polygon chunks so assemblies with few active groups
    /// still saturate every worker thread.
    pub(super) fn outward_zero_groups<'p, G: AsRef<[&'p Polygon<f64>]> + Sync>(
        &self,
        groups: &[G],
    ) -> Result<Vec<Option<Bits>>, ManufacturingError> {
        use rayon::prelude::*;
        let working_set = crate::working_set::current();
        let non_empty_groups = groups.iter().filter(|g| !g.as_ref().is_empty()).count();
        let total_polys: usize = groups.iter().map(|g| g.as_ref().len()).sum();
        // When many groups already run in parallel across Rayon, keep each group
        // intact to avoid redundant full-frame bitmap allocations and union_many
        // merges; split large groups only when few groups are active.
        let poly_chunk = if non_empty_groups >= 16 {
            usize::MAX
        } else {
            (total_polys / 16).max(16)
        };
        let mut tasks: Vec<(usize, &[&'p Polygon<f64>])> = Vec::new();
        let mut group_task_counts = vec![0usize; groups.len()];
        for (group_idx, group) in groups.iter().enumerate() {
            let slice = group.as_ref();
            if slice.is_empty() {
                continue;
            }
            for chunk in slice.chunks(poly_chunk) {
                tasks.push((group_idx, chunk));
                group_task_counts[group_idx] += 1;
            }
        }
        if tasks.is_empty() {
            return Ok(vec![None; groups.len()]);
        }
        let built: Vec<Result<(usize, Bits), ManufacturingError>> = tasks
            .into_par_iter()
            .map(|(group_idx, slice)| {
                crate::working_set::scope(working_set, || {
                    Ok((group_idx, self.outward_zero(slice)?))
                })
            })
            .collect();
        let mut out: Vec<Option<Bits>> = vec![None; groups.len()];
        let mut multi: Vec<Vec<Bits>> = group_task_counts
            .iter()
            .map(|&n| {
                if n > 1 {
                    Vec::with_capacity(n)
                } else {
                    Vec::new()
                }
            })
            .collect();
        for item in built {
            let (group_idx, bits) = item?;
            if bits.is_empty() {
                continue;
            }
            if group_task_counts[group_idx] == 1 {
                out[group_idx] = Some(bits);
            } else {
                multi[group_idx].push(bits);
            }
        }
        let merged: Vec<Result<(usize, Bits), ManufacturingError>> = multi
            .into_par_iter()
            .enumerate()
            .filter(|(_, parts)| !parts.is_empty())
            .map(|(group_idx, mut parts)| {
                crate::working_set::scope(working_set, || {
                    let bits = if parts.len() == 1 {
                        parts.pop().unwrap_or_default()
                    } else {
                        self.union_many(&parts)?
                    };
                    Ok((group_idx, bits))
                })
            })
            .collect();
        for item in merged {
            let (group_idx, bits) = item?;
            out[group_idx] = (!bits.is_empty()).then_some(bits);
        }
        Ok(out)
    }

    /// Every cell touching any polygon or within `distance` of it.
    pub(super) fn outward<'p>(
        &self,
        polygons: impl IntoIterator<Item = &'p Polygon<f64>>,
        distance: f64,
    ) -> Result<Bits, ManufacturingError> {
        if distance == 0.0 {
            let polys: Vec<&Polygon<f64>> = polygons.into_iter().collect();
            return self.outward_zero(&polys);
        }
        self.dilated(polygons.into_iter().map(|polygon| (polygon, distance)))
    }

    /// Each group's interior spans (cells whose centre is inside one of its
    /// polygons) and the cells of its edge capsules of `radius`, as one
    /// raster stage: interiors build in parallel per group and every
    /// group's capsules run as one kernel batch, so the stage costs one
    /// dispatch however many groups it has.
    fn raster_groups<'p, G: AsRef<[&'p Polygon<f64>]> + Sync>(
        &self,
        groups: &[G],
        radius: f64,
    ) -> Result<Vec<(Vec<Span>, Bits)>, ManufacturingError> {
        let inputs = self.group_inputs(groups, radius)?;
        self.dispatch(inputs)
    }

    /// Each group's interior spans and its edge capsules of `radius` in
    /// kernel ticks, built in parallel per group.
    fn group_inputs<'p, G: AsRef<[&'p Polygon<f64>]> + Sync>(
        &self,
        groups: &[G],
        radius: f64,
    ) -> Result<Vec<(Vec<Span>, KernelPieces)>, ManufacturingError> {
        use rayon::prelude::*;
        let working_set = crate::working_set::current();
        let prepared: Vec<Result<(Vec<Span>, KernelPieces), ManufacturingError>> = groups
            .par_iter()
            .map(|group| {
                crate::working_set::scope(working_set, || {
                    let mut spans = Vec::new();
                    let mut crossings = Vec::new();
                    let mut batch = Vec::new();
                    for polygon in group.as_ref() {
                        check_cancel(self.cancel)?;
                        self.interior(polygon, &mut crossings, &mut spans)?;
                        self.reserve(&mut batch, polygon.exterior().0.len())?;
                        for [a, b] in edges(polygon) {
                            self.reserve(&mut batch, 1)?;
                            batch.push(CapsuleInput { a, b, radius });
                        }
                    }
                    let pieces = self.capsule_pieces(&batch)?;
                    Ok((spans, pieces))
                })
            })
            .collect();
        prepared.into_iter().collect()
    }

    /// Run every group's kernel pieces as one batch, keeping each group's
    /// spans beside its cells.
    fn dispatch(
        &self,
        groups: Vec<(Vec<Span>, KernelPieces)>,
    ) -> Result<Vec<(Vec<Span>, Bits)>, ManufacturingError> {
        let mut spans = Vec::new();
        let mut pieces = Vec::new();
        self.reserve(&mut spans, groups.len())?;
        self.reserve(&mut pieces, groups.len())?;
        for (group_spans, group_pieces) in groups {
            spans.push(group_spans);
            pieces.push(group_pieces);
        }
        Ok(spans.into_iter().zip(self.mask_groups(pieces)?).collect())
    }

    /// `bits` with every span's cells added: in place when they fit its
    /// window, else as a union.
    fn with_spans(&self, mut bits: Bits, spans: &[Span]) -> Result<Bits, ManufacturingError> {
        let fits = |span: &Span| {
            let row = span.row as usize;
            span.from >= span.to
                || (row >= bits.row0
                    && row < bits.row0 + bits.rows()
                    && span.from as usize >= bits.word0 * 64
                    && (span.to as usize) <= (bits.word0 + bits.width) * 64)
        };
        if bits.is_empty() || !spans.iter().all(fits) {
            let added = self.bits_of(spans)?;
            return self.union(&bits, &added);
        }
        let origin = bits.word0 * 64;
        for span in spans {
            let row = span.row as usize - bits.row0;
            let width = bits.width;
            set_range(
                &mut bits.data[row * width..(row + 1) * width],
                span.from as usize - origin,
                span.to as usize - origin,
            );
        }
        self.charge(spans.len());
        Ok(bits)
    }

    /// [`Self::outward`] with a distance of its own for each polygon.
    pub(super) fn dilated<'p>(
        &self,
        polygons: impl IntoIterator<Item = (&'p Polygon<f64>, f64)>,
    ) -> Result<Bits, ManufacturingError> {
        let mut spans = Vec::new();
        let mut crossings = Vec::new();
        let mut batch = Vec::new();
        for (polygon, distance) in polygons {
            check_cancel(self.cancel)?;
            self.interior(polygon, &mut crossings, &mut spans)?;
            self.reserve(&mut batch, polygon.exterior().0.len())?;
            for [a, b] in edges(polygon) {
                self.reserve(&mut batch, 1)?;
                batch.push(CapsuleInput {
                    a,
                    b,
                    radius: distance,
                });
            }
        }
        let boundary = self.capsule_group(&batch)?;
        drop(batch);
        self.with_spans(boundary, &spans)
    }

    /// Every cell within `radius` of a segment: union of closed capsules.
    pub(super) fn capsules(
        &self,
        segments: impl IntoIterator<Item = ([f64; 2], [f64; 2], f64)>,
    ) -> Result<Bits, ManufacturingError> {
        let mut batch = Vec::new();
        for (a, b, radius) in segments {
            check_cancel(self.cancel)?;
            self.reserve(&mut batch, 1)?;
            batch.push(CapsuleInput { a, b, radius });
        }
        self.capsule_group(&batch)
    }

    /// [`Self::capsule_groups`] of one group.
    fn capsule_group(&self, capsules: &[CapsuleInput]) -> Result<Bits, ManufacturingError> {
        Ok(self.capsule_groups(&[capsules])?.pop().unwrap_or_default())
    }

    /// Cells entirely inside the polygons' union is not attempted: each kept
    /// cell lies entirely inside one polygon.
    pub(super) fn inward<'p>(
        &self,
        polygons: impl IntoIterator<Item = &'p Polygon<f64>>,
    ) -> Result<Bits, ManufacturingError> {
        let polygons: Vec<&Polygon<f64>> = polygons.into_iter().collect();
        Ok(self.inward_groups(&[polygons])?.pop().unwrap_or_default())
    }

    /// [`Self::inward`] of each group, in one raster stage.
    pub(super) fn inward_groups<'p, G: AsRef<[&'p Polygon<f64>]> + Sync>(
        &self,
        groups: &[G],
    ) -> Result<Vec<Bits>, ManufacturingError> {
        Ok(self
            .polygon_cell_groups(groups)?
            .into_iter()
            .map(|(mut inside, boundary)| {
                inside.subtract(&boundary);
                inside
            })
            .collect())
    }

    /// Landing proposals keep inward road cells and may recover a one-cell
    /// donor seam between opposing inward neighbours. The recovered cell
    /// must be wholly in the ledge and its centre must be inside the road
    /// footprint. Neither proposal grants contact to the emitted stroke.
    #[cfg(test)]
    pub(super) fn landing<'p>(
        &self,
        ledge: &Bits,
        roads: impl IntoIterator<Item = &'p Polygon<f64>>,
    ) -> Result<Bits, ManufacturingError> {
        let roads: Vec<&Polygon<f64>> = roads.into_iter().collect();
        let [(inside, boundary)] =
            <[(Bits, Bits); 1]>::try_from(self.polygon_cell_groups(&[roads])?).map_err(|_| {
                error(
                    ManufacturingErrorCode::NativeAnalysisIndeterminate,
                    "support landing raster lost its group",
                )
            })?;
        self.landing_cells(ledge, inside, boundary)
    }

    /// Direct landing proposal over exact road capsules restricted to `ledge`'s
    /// tight cell window: keeps closed cells wholly inside the union of road
    /// capsules (proven by single-capsule cover or exact 2x2 quadrant convex
    /// cover), plus a one-cell seam between opposing core neighbours whose
    /// centre is inside a road capsule.
    pub(super) fn landing_capsules(
        &self,
        ledge: &Bits,
        capsules: &[CapsuleInput],
    ) -> Result<Bits, ManufacturingError> {
        if ledge.is_empty() || capsules.is_empty() {
            return Ok(Bits::default());
        }
        let rows = ledge.rows();
        let width = ledge.width;
        let words = ledge.data.len();
        (self.admit)(ledge.bytes().saturating_mul(3))?;
        let mut eligible_data = self.zeroed(words)?;
        let mut core_data = self.zeroed(words)?;

        let frame = &self.frame;
        let cell = frame.cell;
        let inv = 1.0 / cell;
        let half_diag = cell * std::f64::consts::FRAC_1_SQRT_2;
        let row0 = ledge.row0;
        let row_last = row0 + rows - 1;
        let col_origin = ledge.word0 * 64;
        let col_last = (col_origin + width * 64).min(frame.cols) - 1;
        let ledge_x0 = frame.x(col_origin as f64);
        let ledge_x1 = frame.x((col_last + 1) as f64);
        let ledge_y0 = frame.y(row0 as f64);
        let ledge_y1 = frame.y((row_last + 1) as f64);

        let stamp_capsule = |data: &mut [u64], a: [f64; 2], b: [f64; 2], radius: f64| {
            if radius <= 0.0 {
                return;
            }
            if a[0].max(b[0]) + radius < ledge_x0 || a[0].min(b[0]) - radius > ledge_x1 {
                return;
            }
            let r_lo = ((a[1].min(b[1]) - radius - frame.origin[1]) * inv - 0.5).ceil();
            let r_hi = ((a[1].max(b[1]) + radius - frame.origin[1]) * inv - 0.5).floor();
            if r_lo > r_hi || r_hi < row0 as f64 || r_lo > row_last as f64 {
                return;
            }
            let r_lo = (r_lo.max(row0 as f64) as usize).max(row0);
            let r_hi = (r_hi.min(row_last as f64) as usize).min(row_last);
            let cap = Capsule::new(a, b, radius);
            for row in r_lo..=r_hi {
                let local_row = row - row0;
                // Skip rows where the ledge itself has zero bits set.
                let ledge_row = &ledge.data[local_row * width..(local_row + 1) * width];
                if ledge_row.iter().all(|&w| w == 0) {
                    continue;
                }
                let my = frame.y(row as f64 + 0.5);
                let Some((x_lo, x_hi)) = cap.band([my, my]) else {
                    continue;
                };
                let c_lo = ((x_lo - frame.origin[0]) * inv - 0.5).ceil();
                let c_hi = ((x_hi - frame.origin[0]) * inv - 0.5).floor();
                if c_lo > c_hi || c_hi < col_origin as f64 || c_lo > col_last as f64 {
                    continue;
                }
                let c_lo = (c_lo.max(col_origin as f64) as usize).max(col_origin);
                let c_hi = (c_hi.min(col_last as f64) as usize).min(col_last);
                if c_lo <= c_hi {
                    let row_slice = &mut data[local_row * width..(local_row + 1) * width];
                    set_range(row_slice, c_lo - col_origin, c_hi - col_origin + 1);
                }
            }
        };

        let stamp_rect = |data: &mut [u64], x0: f64, y0: f64, x1: f64, y1: f64| {
            if x1 <= x0 || y1 <= y0 {
                return;
            }
            let r_lo = ((y0 - frame.origin[1]) * inv).ceil();
            let r_hi = ((y1 - frame.origin[1]) * inv).floor() - 1.0;
            let c_lo = ((x0 - frame.origin[0]) * inv).ceil();
            let c_hi = ((x1 - frame.origin[0]) * inv).floor() - 1.0;
            if r_lo > r_hi
                || c_lo > c_hi
                || r_hi < row0 as f64
                || r_lo > row_last as f64
                || c_hi < col_origin as f64
                || c_lo > col_last as f64
            {
                return;
            }
            let r_lo = (r_lo.max(row0 as f64) as usize).max(row0);
            let r_hi = (r_hi.min(row_last as f64) as usize).min(row_last);
            let c_lo = (c_lo.max(col_origin as f64) as usize).max(col_origin);
            let c_hi = (c_hi.min(col_last as f64) as usize).min(col_last);
            if r_lo > r_hi || c_lo > c_hi {
                return;
            }
            for row in r_lo..=r_hi {
                let row_slice = &mut data[(row - row0) * width..(row - row0 + 1) * width];
                set_range(row_slice, c_lo - col_origin, c_hi - col_origin + 1);
            }
        };

        let mut max_radius = 0.0_f64;
        for (idx, capsule) in capsules.iter().enumerate() {
            if idx & 255 == 0 {
                check_cancel(self.cancel)?;
            }
            let CapsuleInput { a, b, radius } = *capsule;
            if !(a.iter().chain(&b).all(|v| v.is_finite()) && radius.is_finite() && radius > 0.0) {
                continue;
            }
            if a[0].max(b[0]) + radius < ledge_x0
                || a[0].min(b[0]) - radius > ledge_x1
                || a[1].max(b[1]) + radius < ledge_y0
                || a[1].min(b[1]) - radius > ledge_y1
            {
                continue;
            }
            max_radius = max_radius.max(radius);
            stamp_capsule(&mut eligible_data, a, b, radius);
            let r_axial = radius - GUARD_MM;
            let r_core = radius - half_diag - GUARD_MM;
            if a[1] == b[1] {
                if r_axial > 0.0 {
                    stamp_rect(
                        &mut core_data,
                        a[0].min(b[0]),
                        a[1] - r_axial,
                        a[0].max(b[0]),
                        a[1] + r_axial,
                    );
                }
                if r_core > 0.0 {
                    stamp_capsule(&mut core_data, a, a, r_core);
                    stamp_capsule(&mut core_data, b, b, r_core);
                }
            } else if a[0] == b[0] {
                if r_axial > 0.0 {
                    stamp_rect(
                        &mut core_data,
                        a[0] - r_axial,
                        a[1].min(b[1]),
                        a[0] + r_axial,
                        a[1].max(b[1]),
                    );
                }
                if r_core > 0.0 {
                    stamp_capsule(&mut core_data, a, a, r_core);
                    stamp_capsule(&mut core_data, b, b, r_core);
                }
            } else if r_core > 0.0 {
                stamp_capsule(&mut core_data, a, b, r_core);
            }
        }
        self.charge(capsules.len());

        let mut any_eligible = false;
        let mut any_boundary = false;
        for i in 0..words {
            let mask = ledge.data[i];
            eligible_data[i] &= mask;
            core_data[i] &= mask;
            any_eligible |= eligible_data[i] != 0;
            any_boundary |= (eligible_data[i] & !core_data[i]) != 0;
        }
        if !any_eligible {
            return Ok(Bits::default());
        }

        // Exact 2x2 quadrant union-core upgrade for cells straddling the seam
        // between multiple overlapping capsules (T-junctions, diagonal joins).
        if any_boundary {
            let ox = frame.x(col_origin as f64);
            let oy = frame.y(row0 as f64);
            let span_x = (col_last - col_origin + 1) as f64 * cell;
            let span_y = rows as f64 * cell;
            let mut bin = (max_radius * 2.0).max(0.5);
            let mut gx = (span_x / bin).ceil().max(1.0) as usize;
            let mut gy = (span_y / bin).ceil().max(1.0) as usize;
            while gx.saturating_mul(gy) > 4 * capsules.len() + 64 {
                bin *= 2.0;
                gx = (span_x / bin).ceil().max(1.0) as usize;
                gy = (span_y / bin).ceil().max(1.0) as usize;
            }
            let bins = gx * gy;
            let mut offsets = Vec::new();
            self.reserve(&mut offsets, bins + 1)?;
            offsets.resize(bins + 1, 0u32);
            let bin_span = |lo: f64, hi: f64, origin: f64, limit: usize| -> (usize, usize) {
                let first = ((lo - origin) / bin).floor().max(0.0) as usize;
                let last = ((hi - origin) / bin).floor().max(0.0) as usize;
                (first.min(limit - 1), last.min(limit - 1))
            };
            for cap in capsules {
                let r = cap.radius;
                if !(r.is_finite() && r > 0.0) {
                    continue;
                }
                let (bx0, bx1) = bin_span(
                    cap.a[0].min(cap.b[0]) - r,
                    cap.a[0].max(cap.b[0]) + r,
                    ox,
                    gx,
                );
                let (by0, by1) = bin_span(
                    cap.a[1].min(cap.b[1]) - r,
                    cap.a[1].max(cap.b[1]) + r,
                    oy,
                    gy,
                );
                for by in by0..=by1 {
                    for bx in bx0..=bx1 {
                        offsets[by * gx + bx + 1] = offsets[by * gx + bx + 1].saturating_add(1);
                    }
                }
            }
            for i in 0..bins {
                offsets[i + 1] = offsets[i + 1].saturating_add(offsets[i]);
            }
            let total_entries = offsets[bins] as usize;
            let mut entries = Vec::new();
            self.reserve(&mut entries, total_entries)?;
            entries.resize(total_entries, 0u32);
            let mut fill = offsets.clone();
            for (idx, cap) in capsules.iter().enumerate() {
                let r = cap.radius;
                if !(r.is_finite() && r > 0.0) {
                    continue;
                }
                let (bx0, bx1) = bin_span(
                    cap.a[0].min(cap.b[0]) - r,
                    cap.a[0].max(cap.b[0]) + r,
                    ox,
                    gx,
                );
                let (by0, by1) = bin_span(
                    cap.a[1].min(cap.b[1]) - r,
                    cap.a[1].max(cap.b[1]) + r,
                    oy,
                    gy,
                );
                for by in by0..=by1 {
                    for bx in bx0..=bx1 {
                        let slot = &mut fill[by * gx + bx];
                        entries[*slot as usize] = idx as u32;
                        *slot += 1;
                    }
                }
            }
            drop(fill);

            // Quadrant corner bitmasks over the 3x3 cell sample grid:
            // 0:(x0,y0) 1:(xm,y0) 2:(x1,y0)
            // 3:(x0,ym) 4:(xm,ym) 5:(x1,ym)
            // 6:(x0,y1) 7:(xm,y1) 8:(x1,y1)
            const Q00: u16 = (1 << 0) | (1 << 1) | (1 << 3) | (1 << 4);
            const Q10: u16 = (1 << 1) | (1 << 2) | (1 << 4) | (1 << 5);
            const Q01: u16 = (1 << 3) | (1 << 4) | (1 << 6) | (1 << 7);
            const Q11: u16 = (1 << 4) | (1 << 5) | (1 << 7) | (1 << 8);

            for local_row in 0..rows {
                check_cancel(self.cancel)?;
                let row = row0 + local_row;
                let y0 = frame.y(row as f64);
                let ym = y0 + cell * 0.5;
                let y1 = frame.y(row as f64 + 1.0);
                let by = (((ym - oy) / bin).floor().max(0.0) as usize).min(gy - 1);
                for local_word in 0..width {
                    let idx = local_row * width + local_word;
                    let mut diff = eligible_data[idx] & !core_data[idx];
                    if diff == 0 {
                        continue;
                    }
                    let mut promoted = 0u64;
                    while diff != 0 {
                        let bit = diff.trailing_zeros() as usize;
                        diff &= diff - 1;
                        let col = col_origin + local_word * 64 + bit;
                        let x0 = frame.x(col as f64);
                        let xm = x0 + cell * 0.5;
                        let x1 = frame.x(col as f64 + 1.0);
                        let bx = (((xm - ox) / bin).floor().max(0.0) as usize).min(gx - 1);
                        let b = by * gx + bx;
                        let range = offsets[b] as usize..offsets[b + 1] as usize;
                        let pts = [
                            [x0, y0],
                            [xm, y0],
                            [x1, y0],
                            [x0, ym],
                            [xm, ym],
                            [x1, ym],
                            [x0, y1],
                            [xm, y1],
                            [x1, y1],
                        ];
                        let mut quads = 0u8;
                        for &cap_idx in &entries[range] {
                            let cap = &capsules[cap_idx as usize];
                            let r = cap.radius - GUARD_MM;
                            if r <= 0.0 {
                                continue;
                            }
                            if x1 < cap.a[0].min(cap.b[0]) - r
                                || x0 > cap.a[0].max(cap.b[0]) + r
                                || y1 < cap.a[1].min(cap.b[1]) - r
                                || y0 > cap.a[1].max(cap.b[1]) + r
                            {
                                continue;
                            }
                            let r2 = r * r;
                            let (dx, dy) = (cap.b[0] - cap.a[0], cap.b[1] - cap.a[1]);
                            let len2 = dx * dx + dy * dy;
                            let mut mask = 0u16;
                            for (p_i, p) in pts.iter().enumerate() {
                                let t = if len2 == 0.0 {
                                    0.0
                                } else {
                                    (((p[0] - cap.a[0]) * dx + (p[1] - cap.a[1]) * dy) / len2)
                                        .clamp(0.0, 1.0)
                                };
                                let ex = p[0] - cap.a[0] - t * dx;
                                let ey = p[1] - cap.a[1] - t * dy;
                                if ex * ex + ey * ey <= r2 {
                                    mask |= 1 << p_i;
                                }
                            }
                            if mask & Q00 == Q00 {
                                quads |= 1;
                            }
                            if mask & Q10 == Q10 {
                                quads |= 2;
                            }
                            if mask & Q01 == Q01 {
                                quads |= 4;
                            }
                            if mask & Q11 == Q11 {
                                quads |= 8;
                            }
                            if quads == 0b1111 {
                                promoted |= 1u64 << bit;
                                break;
                            }
                        }
                    }
                    core_data[idx] |= promoted;
                }
            }
        }

        let core = Bits {
            row0,
            word0: ledge.word0,
            width,
            data: core_data,
        };
        let mut eligible = Bits {
            row0,
            word0: ledge.word0,
            width,
            data: eligible_data,
        };
        self.charge(eligible.data.len().saturating_mul(7));
        for (local, words) in eligible.data.chunks_mut(width.max(1)).enumerate() {
            check_cancel(self.cancel)?;
            let row = row0 + local;
            for (offset, value) in words.iter_mut().enumerate() {
                let word = ledge.word0 + offset;
                let middle = core.word(row, word);
                let left = middle << 1
                    | word
                        .checked_sub(1)
                        .map_or(0, |left| core.word(row, left) >> 63);
                let right = middle >> 1 | core.word(row, word + 1) << 63;
                let below = row.checked_sub(1).map_or(0, |below| core.word(below, word));
                let above = core.word(row + 1, word);
                *value = middle | (*value & ((left & right) | (below & above)));
            }
        }
        eligible.shrink();
        Ok(eligible)
    }

    #[cfg(test)]
    fn landing_cells(
        &self,
        ledge: &Bits,
        inside: Bits,
        boundary: Bits,
    ) -> Result<Bits, ManufacturingError> {
        (self.admit)(
            ledge
                .bytes()
                .saturating_add(inside.bytes().saturating_mul(3))
                .saturating_add(boundary.bytes()),
        )?;
        let mut eligible = self.intersection(ledge, &inside)?;
        drop(inside);
        let core = self.difference(&eligible, &boundary)?;
        drop(boundary);
        self.charge(eligible.data.len().saturating_mul(7));
        for (local, words) in eligible.data.chunks_mut(eligible.width.max(1)).enumerate() {
            check_cancel(self.cancel)?;
            let row = eligible.row0 + local;
            for (offset, value) in words.iter_mut().enumerate() {
                let word = eligible.word0 + offset;
                let middle = core.word(row, word);
                let left = middle << 1
                    | word
                        .checked_sub(1)
                        .map_or(0, |left| core.word(row, left) >> 63);
                let right = middle >> 1 | core.word(row, word + 1) << 63;
                let below = row.checked_sub(1).map_or(0, |below| core.word(below, word));
                let above = core.word(row + 1, word);
                *value = middle | (*value & ((left & right) | (below & above)));
            }
        }
        eligible.shrink();
        Ok(eligible)
    }

    /// `bits` closed by one cell along rows and along columns: a gap of at
    /// most two cells between set cells on one row or column is filled.
    /// Adjacent landing ledges tile the part top, but each rasterizes inward
    /// on its own, so the cells on their shared seam belong to neither.
    pub(super) fn close_seams(&self, bits: &Bits) -> Result<Bits, ManufacturingError> {
        if bits.is_empty() {
            return Ok(Bits::default());
        }
        let row0 = bits.row0.saturating_sub(1);
        let word0 = bits.word0.saturating_sub(1);
        let rows = bits.row0 + bits.rows() + 1 - row0;
        let width = bits.word0 + bits.width + 1 - word0;
        let mut data = self.zeroed(rows * width)?;
        self.charge(data.len().saturating_mul(6));
        let at = |row: Option<usize>, word: Option<usize>| -> u64 {
            row.zip(word).map_or(0, |(row, word)| bits.word(row, word))
        };
        // One cell either side along the row, carrying across words.
        let dilated = |row: Option<usize>, word: usize| -> u64 {
            let middle = at(row, Some(word));
            middle
                | middle << 1
                | middle >> 1
                | at(row, word.checked_sub(1)) >> 63
                | at(row, Some(word + 1)) << 63
        };
        for local_row in 0..rows {
            check_cancel(self.cancel)?;
            let row = row0 + local_row;
            for local_word in 0..width {
                let word = word0 + local_word;
                let middle = bits.word(row, word);
                let centre = dilated(Some(row), word);
                let left = word
                    .checked_sub(1)
                    .map_or(0, |left| dilated(Some(row), left));
                let right = dilated(Some(row), word + 1);
                let along_row = centre & (centre << 1 | left >> 63) & (centre >> 1 | right << 63);
                let column = |row: Option<usize>| {
                    let up = row.and_then(|row| row.checked_sub(1));
                    let down = row.map(|row| row + 1);
                    at(row, Some(word)) | at(up, Some(word)) | at(down, Some(word))
                };
                let along_column =
                    column(Some(row)) & column(row.checked_sub(1)) & column(Some(row + 1));
                data[local_row * width + local_word] = middle | along_row | along_column;
            }
        }
        let mut closed = Bits {
            row0,
            word0,
            width,
            data,
        };
        closed.shrink();
        Ok(closed)
    }

    /// Each group's cells whose centre is inside one of its polygons, and
    /// the cells meeting its edges, in one raster stage.
    fn polygon_cell_groups<'p, G: AsRef<[&'p Polygon<f64>]> + Sync>(
        &self,
        groups: &[G],
    ) -> Result<Vec<(Bits, Bits)>, ManufacturingError> {
        use rayon::prelude::*;
        let working_set = crate::working_set::current();
        let built: Vec<Result<(Bits, Bits), ManufacturingError>> = self
            .raster_groups(groups, 0.0)?
            .into_par_iter()
            .map(|(inside, boundary)| {
                crate::working_set::scope(working_set, || Ok((self.bits_of(&inside)?, boundary)))
            })
            .collect();
        built.into_iter().collect()
    }

    /// Cells whose centre lies inside one polygon (even-odd over its own
    /// exterior and holes), by midline scanline crossings.
    fn interior(
        &self,
        polygon: &Polygon<f64>,
        crossings: &mut Vec<(u32, f64)>,
        spans: &mut Vec<Span>,
    ) -> Result<(), ManufacturingError> {
        let frame = &self.frame;
        crossings.clear();
        let mut work = 0usize;
        for [a, b] in edges(polygon) {
            if a[1] == b[1] {
                continue;
            }
            let (lo, hi) = (a[1].min(b[1]), a[1].max(b[1]));
            // Midlines y = oy + (row + ½)c with lo <= y < hi; one spare row
            // each side absorbs rounding, the exact test below decides.
            let first = ((lo - frame.origin[1]) / frame.cell - 1.5).ceil().max(0.0);
            let last = ((hi - frame.origin[1]) / frame.cell + 0.5)
                .ceil()
                .min(frame.rows as f64);
            if !(first.is_finite() && last.is_finite()) {
                return Err(error(
                    ManufacturingErrorCode::NativeConditioningFailure,
                    "support grid polygon has non-finite coordinates",
                ));
            }
            let (first, last) = (first as usize, last.max(0.0) as usize);
            if first >= last {
                continue;
            }
            self.reserve(crossings, last - first)?;
            work = work.saturating_add(last - first);
            for row in first..last {
                let y = frame.y(row as f64 + 0.5);
                if (a[1] <= y) == (b[1] <= y) {
                    continue;
                }
                let x = a[0] + (y - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
                crossings.push((row as u32, x));
            }
        }
        self.charge(work);
        crossings.sort_unstable_by(|p, q| p.0.cmp(&q.0).then(p.1.total_cmp(&q.1)));
        let centre = |x: f64| ((x - frame.origin[0]) / frame.cell - 0.5).ceil();
        let (pairs, odd) = crossings.as_chunks::<2>();
        for &[(row, from), (other, to)] in pairs {
            if row != other || !odd.is_empty() {
                return Err(error(
                    ManufacturingErrorCode::NativeConditioningFailure,
                    "support grid polygon ring is not closed",
                ));
            }
            let from = centre(from).clamp(0.0, frame.cols as f64) as u32;
            let to = centre(to).clamp(0.0, frame.cols as f64) as u32;
            if from < to {
                self.reserve(spans, 1)?;
                spans.push(Span { row, from, to });
            }
        }
        Ok(())
    }

    /// Every cell within each capsule's radius of its segment, per group,
    /// decided by one exact integer kernel batch for all groups (identical
    /// on every compute backend) that writes each group's cells directly.
    /// Endpoints snap to [`CAPSULE_TICKS`] per cell; snapping moves the
    /// capsule's axis (its ends and the split points of long segments) by at
    /// most 0.71 tick, so the radius grows by one tick and cells can only be
    /// added, never lost.
    pub(super) fn capsule_groups(
        &self,
        groups: &[&[CapsuleInput]],
    ) -> Result<Vec<Bits>, ManufacturingError> {
        use rayon::prelude::*;
        let working_set = crate::working_set::current();
        let prepared: Vec<Result<KernelPieces, ManufacturingError>> = groups
            .par_iter()
            .map(|capsules| {
                crate::working_set::scope(working_set, || self.capsule_pieces(capsules))
            })
            .collect();
        let prepared = prepared.into_iter().collect::<Result<Vec<_>, _>>()?;
        self.mask_groups(prepared)
    }

    /// Each group's cells from its kernel pieces, in one batch.
    fn mask_groups(&self, prepared: Vec<KernelPieces>) -> Result<Vec<Bits>, ManufacturingError> {
        use rayon::prelude::*;
        let working_set = crate::working_set::current();
        let groups = prepared.len();
        let count: usize = prepared.iter().map(|(pieces, _)| pieces.len()).sum();
        let mut pieces = Vec::new();
        let mut rows = Vec::new();
        let mut ends = Vec::new();
        self.reserve(&mut pieces, count)?;
        self.reserve(&mut rows, count)?;
        self.reserve(&mut ends, groups)?;
        for (group_pieces, group_rows) in prepared {
            pieces.extend_from_slice(&group_pieces);
            rows.extend_from_slice(&group_rows);
            ends.push(pieces.len());
        }
        check_cancel(self.cancel)?;
        // Counted once per batch: a shared counter bumped for every capsule
        // serializes parallel rasters on one cache line.
        self.charge(rows.iter().map(|&[_, count]| count as usize).sum());
        let masks = spiling_compute::capsule_masks(
            &pieces,
            &rows,
            &ends,
            CAPSULE_TICKS,
            self.frame.cols as i64,
            self.cancel,
        )
        .map_err(|failure| match failure {
            spiling_compute::ComputeError::Cancelled => error(
                ManufacturingErrorCode::Cancelled,
                "support capsule raster cancelled",
            ),
            other => error(
                ManufacturingErrorCode::NativeConditioningFailure,
                format!("support capsule raster: {other}"),
            ),
        })?;
        drop((pieces, rows));
        let built: Vec<Result<Bits, ManufacturingError>> = masks
            .into_par_iter()
            .map(|mask| {
                crate::working_set::scope(working_set, || {
                    if mask.words.is_empty() {
                        return Ok(Bits::default());
                    }
                    (self.admit)(mask.words.len().saturating_mul(8))?;
                    let mut bits = Bits {
                        row0: mask.row0 as usize,
                        word0: mask.word0 as usize,
                        width: mask.width as usize,
                        data: mask.words,
                    };
                    bits.shrink();
                    Ok(bits)
                })
            })
            .collect();
        built.into_iter().collect()
    }

    /// One group's capsules in kernel ticks, long segments split, each with
    /// the frame rows `[first, count]` it can reach.
    fn capsule_pieces(
        &self,
        capsules: &[CapsuleInput],
    ) -> Result<KernelPieces, ManufacturingError> {
        let frame = &self.frame;
        let scale = CAPSULE_TICKS as f64 / frame.cell;
        let ticks = |p: [f64; 2]| {
            [
                ((p[0] - frame.origin[0]) * scale).round() as i64,
                ((p[1] - frame.origin[1]) * scale).round() as i64,
            ]
        };
        let last_row = frame.rows as i64 - 1;
        let mut pieces: Vec<[i64; 5]> = Vec::new();
        let mut rows: Vec<[u32; 2]> = Vec::new();
        self.reserve(&mut pieces, capsules.len())?;
        self.reserve(&mut rows, capsules.len())?;
        for (index, capsule) in capsules.iter().enumerate() {
            if index % 1_024 == 0 {
                check_cancel(self.cancel)?;
            }
            let CapsuleInput { a, b, radius } = *capsule;
            if !(a.iter().chain(&b).all(|v| v.is_finite()) && radius.is_finite() && radius >= 0.0) {
                return Err(error(
                    ManufacturingErrorCode::NativeConditioningFailure,
                    "support grid capsule has non-finite coordinates",
                ));
            }
            let radius = (radius * scale).ceil() as i64 + 1;
            let [ax, ay] = ticks(a);
            let [bx, by] = ticks(b);
            let span = (bx - ax).abs().max((by - ay).abs());
            let parts = (span / spiling_compute::MAX_CAPSULE_SEGMENT_TICKS + 1).max(1);
            let mut from = [ax, ay];
            for part in 1..=parts {
                let to = if part == parts {
                    [bx, by]
                } else {
                    let t = part as f64 / parts as f64;
                    ticks([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t])
                };
                let low = (from[1].min(to[1]) - radius - 1)
                    .div_euclid(CAPSULE_TICKS)
                    .max(0);
                let high = (from[1].max(to[1]) + radius)
                    .div_euclid(CAPSULE_TICKS)
                    .min(last_row);
                if low <= high {
                    // Merge consecutive strictly collinear snapped segments of
                    // the same radius when they stay within MAX_CAPSULE_SEGMENT_TICKS.
                    let merged = if let Some(prev) = pieces.last_mut()
                        && prev[4] == radius
                        && prev[2] == from[0]
                        && prev[3] == from[1]
                    {
                        let (dx1, dy1) = (prev[2] - prev[0], prev[3] - prev[1]);
                        let (dx2, dy2) = (to[0] - from[0], to[1] - from[1]);
                        let collinear =
                            i128::from(dx1) * i128::from(dy2) == i128::from(dy1) * i128::from(dx2);
                        let forward = i128::from(dx1) * i128::from(dx2)
                            + i128::from(dy1) * i128::from(dy2)
                            >= 0;
                        let combined_span = (to[0] - prev[0]).abs().max((to[1] - prev[1]).abs());
                        if collinear
                            && forward
                            && combined_span <= spiling_compute::MAX_CAPSULE_SEGMENT_TICKS
                        {
                            prev[2] = to[0];
                            prev[3] = to[1];
                            let new_low = (prev[1].min(prev[3]) - radius - 1)
                                .div_euclid(CAPSULE_TICKS)
                                .max(0);
                            let new_high = (prev[1].max(prev[3]) + radius)
                                .div_euclid(CAPSULE_TICKS)
                                .min(last_row);
                            if let Some(row_slot) = rows.last_mut() {
                                *row_slot = [new_low as u32, (new_high - new_low + 1) as u32];
                            }
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !merged {
                        self.reserve(&mut pieces, 1)?;
                        self.reserve(&mut rows, 1)?;
                        pieces.push([from[0], from[1], to[0], to[1], radius]);
                        rows.push([low as u32, (high - low + 1) as u32]);
                    }
                }
                from = to;
            }
        }
        Ok((pieces, rows))
    }

    /// The cell lines (rows when `fixed` is 1, columns when 0) holding the
    /// line at `coordinate`: one, or both neighbours when it lies within
    /// [`RUN_CLIP_MM`] of their shared boundary, so that a projected point
    /// on it stays inside whichever it lands in.
    fn lines(&self, fixed: usize, coordinate: f64) -> Option<[usize; 2]> {
        let frame = &self.frame;
        let limit = if fixed == 0 { frame.cols } else { frame.rows };
        let t = (coordinate - frame.origin[fixed]) / frame.cell;
        if !t.is_finite() {
            return None;
        }
        let nearest = t.round();
        let boundary = frame.origin[fixed] + nearest * frame.cell;
        let [lo, hi] = if (coordinate - boundary).abs() <= RUN_CLIP_MM {
            [nearest - 1.0, nearest]
        } else {
            [t.floor(), t.floor()]
        };
        (lo >= 0.0 && hi < limit as f64).then_some([lo as usize, hi as usize])
    }

    /// Runs of set cells along the line at `coordinate` on the `fixed`
    /// axis (1: constant y, runs along x; 0: constant x, runs along y), as
    /// millimetre `[start, end]` pairs pushed onto `hits` in increasing
    /// order. Run ends are cell edges clipped inward by [`RUN_CLIP_MM`].
    pub(super) fn line_runs(
        &self,
        bits: &Bits,
        fixed: usize,
        coordinate: f64,
        hits: &mut Vec<f64>,
    ) -> Result<(), ManufacturingError> {
        if bits.is_empty() {
            return Ok(());
        }
        let Some([first, second]) = self.lines(fixed, coordinate) else {
            return Ok(());
        };
        let frame = &self.frame;
        let mut push = |from: usize, to: usize| -> Result<(), ManufacturingError> {
            let (from, to) = if fixed == 1 {
                (frame.x(from as f64), frame.x(to as f64))
            } else {
                (frame.y(from as f64), frame.y(to as f64))
            };
            self.reserve(hits, 2)?;
            hits.push(from + RUN_CLIP_MM);
            hits.push(to - RUN_CLIP_MM);
            Ok(())
        };
        let mut start = None;
        if fixed == 1 {
            self.charge(bits.width);
            for w in bits.word0..bits.word0 + bits.width {
                let word = bits.word(first, w) & bits.word(second, w);
                let base = w * 64;
                let mut pos = 0u32;
                while pos < 64 {
                    let rest = word >> pos;
                    match start {
                        None => {
                            if rest == 0 {
                                break;
                            }
                            pos += rest.trailing_zeros();
                            start = Some(base + pos as usize);
                        }
                        Some(from) => {
                            let ones = rest.trailing_ones();
                            if pos + ones >= 64 {
                                break;
                            }
                            pos += ones;
                            push(from, base + pos as usize)?;
                            start = None;
                        }
                    }
                }
            }
            if let Some(from) = start {
                push(from, (bits.word0 + bits.width) * 64)?;
            }
        } else {
            self.charge(bits.rows());
            let set = |row: usize, col: usize| bits.word(row, col / 64) >> (col % 64) & 1 == 1;
            for row in bits.row0..bits.row0 + bits.rows() {
                match (start, set(row, first) && set(row, second)) {
                    (None, true) => start = Some(row),
                    (Some(from), false) => {
                        push(from, row)?;
                        start = None;
                    }
                    _ => {}
                }
            }
            if let Some(from) = start {
                push(from, bits.row0 + bits.rows())?;
            }
        }
        Ok(())
    }

    /// The closed cells holding point `p` (two or four on a cell line, within
    /// the raster guard), as frame columns and rows; cells beyond the frame
    /// are `None`.
    fn holding(&self, p: [f64; 2]) -> [[Option<usize>; 2]; 2] {
        let frame = &self.frame;
        [0, 1].map(|axis| {
            let limit = if axis == 0 { frame.cols } else { frame.rows };
            let u = (p[axis] - frame.origin[axis]) / frame.cell;
            let near = u.round();
            let pair = if (u - near).abs() <= GUARD_MM / frame.cell {
                [near - 1.0, near]
            } else {
                [u.floor(), u.floor()]
            };
            pair.map(|v| (v.is_finite() && v >= 0.0 && v < limit as f64).then_some(v as usize))
        })
    }

    /// Whether some closed cell holding `p` is set.
    pub(super) fn holds_any(&self, bits: &Bits, p: [f64; 2]) -> bool {
        let [cols, rows] = self.holding(p);
        cols.iter().flatten().any(|&col| {
            rows.iter()
                .flatten()
                .any(|&row| bits.word(row, col / 64) >> (col % 64) & 1 == 1)
        })
    }

    /// Whether every closed cell holding `p` is set (none beyond the frame).
    pub(super) fn holds_all(&self, bits: &Bits, p: [f64; 2]) -> bool {
        let [cols, rows] = self.holding(p);
        cols.iter().chain(&rows).all(Option::is_some)
            && cols.iter().flatten().all(|&col| {
                rows.iter()
                    .flatten()
                    .all(|&row| bits.word(row, col / 64) >> (col % 64) & 1 == 1)
            })
    }

    /// Membership of `bits` along segment `ab` as consecutive pieces
    /// `(end parameter, inside)`, equal neighbours merged, the last ending
    /// at 1. Pieces split at cell boundaries; each is judged by the cells
    /// holding its midpoint that lie in `within`.
    pub(super) fn along(
        &self,
        bits: &Bits,
        within: &Bits,
        a: [f64; 2],
        b: [f64; 2],
        pieces: &mut Vec<(f64, bool)>,
    ) -> Result<(), ManufacturingError> {
        pieces.clear();
        let frame = &self.frame;
        for axis in 0..2 {
            let (p, q) = (a[axis], b[axis]);
            if p == q {
                continue;
            }
            let first = ((p.min(q) - frame.origin[axis]) / frame.cell).ceil();
            let last = ((p.max(q) - frame.origin[axis]) / frame.cell).floor();
            if !(first.is_finite() && last.is_finite()) {
                return Err(error(
                    ManufacturingErrorCode::NativeConditioningFailure,
                    "support grid segment has non-finite coordinates",
                ));
            }
            if last < first {
                continue;
            }
            let count = (last - first) as usize + 1;
            self.reserve(pieces, count)?;
            self.charge(count);
            for m in 0..count {
                let line = frame.origin[axis] + (first + m as f64) * frame.cell;
                let t = (line - p) / (q - p);
                if t > 0.0 && t < 1.0 {
                    pieces.push((t, false));
                }
            }
        }
        pieces.sort_unstable_by(|l, r| l.0.total_cmp(&r.0));
        pieces.dedup_by(|l, r| l.0 == r.0);
        self.reserve(pieces, 1)?;
        pieces.push((1.0, false));
        let mut previous = 0.0;
        let mut out = 0;
        for k in 0..pieces.len() {
            let t = pieces[k].0;
            let mid = (previous + t) * 0.5;
            let point = [a[0] + (b[0] - a[0]) * mid, a[1] + (b[1] - a[1]) * mid];
            // A piece on a cell line belongs to the cells on both sides;
            // judge it by those inside `within`, the set it runs along.
            let [cols, rows] = [0, 1].map(|axis| {
                let u = (point[axis] - frame.origin[axis]) / frame.cell;
                let near = u.round();
                if (u - near).abs() <= GUARD_MM / frame.cell {
                    [near - 1.0, near]
                } else {
                    [u.floor(), u.floor()]
                }
            });
            let set = |bits: &Bits, col: f64, row: f64| {
                col >= 0.0
                    && row >= 0.0
                    && bits.word(row as usize, col as usize / 64) >> (col as usize % 64) & 1 == 1
            };
            let cells = cols
                .iter()
                .flat_map(|&col| rows.iter().map(move |&row| (col, row)));
            let owned = cells.clone().any(|(col, row)| set(within, col, row));
            let inside = cells
                .filter(|&(col, row)| !owned || set(within, col, row))
                .any(|(col, row)| set(bits, col, row));
            if out > 0 && pieces[out - 1].1 == inside {
                pieces[out - 1].0 = t;
            } else {
                pieces[out] = (t, inside);
                out += 1;
            }
            previous = t;
        }
        pieces.truncate(out);
        Ok(())
    }

    /// Cells whose closed distance to every cell outside the set exceeds
    /// `radius`, computed by exact integer 2D EDT on CubeCL (bit-identical on
    /// CPU and GPU).
    pub(super) fn erode(&self, bits: &Bits, radius: f64) -> Result<Bits, ManufacturingError> {
        if bits.is_empty() {
            return Ok(Bits::default());
        }
        let r_cells = (radius / self.frame.cell).max(0.0);
        let r2_max = (r_cells * r_cells).floor().min(f64::from(u32::MAX)) as u32;
        let rows = bits.rows();
        let cols = (bits.width * 64).min(self.frame.cols.saturating_sub(bits.word0 * 64));
        if rows == 0 || cols == 0 {
            return Ok(Bits::default());
        }
        if cols <= spiling_compute::MAX_EDT_DIM && rows <= spiling_compute::MAX_EDT_DIM {
            self.charge(bits.data.len());
            let mut out = spiling_compute::morph_closed_disk_groups(
                &[spiling_compute::MorphGrid {
                    cols,
                    rows,
                    words: &bits.data,
                    r2_max,
                }],
                true,
                self.cancel,
            )
            .map_err(map_compute_error)?;
            let data = out.pop().unwrap_or_default();
            (self.admit)(data.len().saturating_mul(8))?;
            let mut result = Bits {
                row0: bits.row0,
                word0: bits.word0,
                width: bits.width,
                data,
            };
            result.shrink();
            return Ok(result);
        }
        self.erode_host(bits, radius)
    }

    /// Batched closed-cell disk erosion of multiple optional grids by `radius`
    /// in one CubeCL exact integer 2D EDT stage batch.
    pub(super) fn erode_groups(
        &self,
        groups: &[Option<&Bits>],
        radius: f64,
    ) -> Result<Vec<Option<Bits>>, ManufacturingError> {
        use rayon::prelude::*;
        let working_set = crate::working_set::current();
        let r_cells = (radius / self.frame.cell).max(0.0);
        let r2_max = (r_cells * r_cells).floor().min(f64::from(u32::MAX)) as u32;
        struct Job<'a> {
            index: usize,
            bits: &'a Bits,
            rows: usize,
            cols: usize,
        }
        let mut out: Vec<Option<Bits>> = vec![None; groups.len()];
        let mut jobs: Vec<Job<'_>> = Vec::new();
        for (index, &maybe_bits) in groups.iter().enumerate() {
            let Some(bits) = maybe_bits else {
                continue;
            };
            if bits.is_empty() {
                continue;
            }
            let rows = bits.rows();
            let cols = (bits.width * 64).min(self.frame.cols.saturating_sub(bits.word0 * 64));
            if rows == 0 || cols == 0 {
                continue;
            }
            if cols > spiling_compute::MAX_EDT_DIM || rows > spiling_compute::MAX_EDT_DIM {
                let eroded = self.erode_host(bits, radius)?;
                out[index] = (!eroded.is_empty()).then_some(eroded);
                continue;
            }
            self.charge(bits.data.len());
            jobs.push(Job {
                index,
                bits,
                rows,
                cols,
            });
        }
        if jobs.is_empty() {
            return Ok(out);
        }
        let morphs: Vec<spiling_compute::MorphGrid<'_>> = jobs
            .iter()
            .map(|job| spiling_compute::MorphGrid {
                cols: job.cols,
                rows: job.rows,
                words: &job.bits.data,
                r2_max,
            })
            .collect();
        let eroded = spiling_compute::morph_closed_disk_groups(&morphs, true, self.cancel)
            .map_err(map_compute_error)?;
        let built: Vec<Result<(usize, Bits), ManufacturingError>> = jobs
            .into_par_iter()
            .zip(eroded)
            .map(|(job, data)| {
                crate::working_set::scope(working_set, || {
                    (self.admit)(data.len().saturating_mul(8))?;
                    let mut result = Bits {
                        row0: job.bits.row0,
                        word0: job.bits.word0,
                        width: job.bits.width,
                        data,
                    };
                    result.shrink();
                    Ok((job.index, result))
                })
            })
            .collect();
        for item in built {
            let (index, bits) = item?;
            out[index] = (!bits.is_empty()).then_some(bits);
        }
        Ok(out)
    }

    fn erode_host(&self, bits: &Bits, radius: f64) -> Result<Bits, ManufacturingError> {
        let reach = structuring(radius / self.frame.cell);
        let (width, rows) = (bits.width, bits.rows());
        let mut extents: Vec<usize> = reach.clone();
        extents.dedup();
        let mut horizontal: Vec<Vec<u64>> = Vec::new();
        for &extent in &extents {
            check_cancel(self.cancel)?;
            let mut eroded = self.zeroed(bits.data.len())?;
            for r in 0..rows {
                let source = &bits.data[r * width..(r + 1) * width];
                for (w, slot) in eroded[r * width..(r + 1) * width].iter_mut().enumerate() {
                    let mut word = !0u64;
                    for shift in -(extent as i64)..=extent as i64 {
                        word &= shifted(source, w, shift);
                    }
                    *slot = word;
                }
            }
            self.charge(bits.data.len() * (2 * extent + 1));
            horizontal.push(eroded);
        }
        let mut data = self.zeroed(bits.data.len())?;
        for r in 0..rows {
            check_cancel(self.cancel)?;
            let out = &mut data[r * width..(r + 1) * width];
            out.iter_mut().for_each(|w| *w = !0);
            for (k, extent) in reach.iter().enumerate() {
                let eroded = &horizontal[extents.iter().position(|e| e == extent).unwrap_or(0)];
                for neighbour in [r.checked_sub(k), (k > 0).then_some(r + k)] {
                    let Some(n) = neighbour.filter(|&n| n < rows) else {
                        if neighbour.is_some() || k > 0 {
                            out.iter_mut().for_each(|w| *w = 0);
                        }
                        continue;
                    };
                    for (o, s) in out.iter_mut().zip(&eroded[n * width..(n + 1) * width]) {
                        *o &= s;
                    }
                }
            }
            self.charge(width * (2 * reach.len()));
        }
        drop(horizontal);
        let mut result = Bits {
            row0: bits.row0,
            word0: bits.word0,
            width,
            data,
        };
        result.shrink();
        Ok(result)
    }

    /// Cells within `radius` of a set cell (the dual of [`Self::erode`] on
    /// the same structuring disc), kept inside the frame.
    pub(super) fn dilate(&self, bits: &Bits, radius: f64) -> Result<Bits, ManufacturingError> {
        if bits.is_empty() || radius <= 0.0 {
            return Ok(bits.clone());
        }
        Ok(self
            .dilate_groups_weighted(&[(Some(bits), radius)])?
            .pop()
            .flatten()
            .unwrap_or_default())
    }

    /// Batched closed-cell disk dilation of multiple optional grids in one
    /// CubeCL exact integer 2D EDT launch.
    pub(super) fn dilate_groups_weighted(
        &self,
        groups: &[(Option<&Bits>, f64)],
    ) -> Result<Vec<Option<Bits>>, ManufacturingError> {
        use rayon::prelude::*;
        let working_set = crate::working_set::current();
        let frame_words = self.frame.cols.div_ceil(64);
        struct Padded {
            index: usize,
            row0: usize,
            word0: usize,
            width: usize,
            rows: usize,
            cols: usize,
            r2_max: u32,
            source: Vec<u64>,
        }
        let mut out: Vec<Option<Bits>> = vec![None; groups.len()];
        let mut jobs: Vec<Padded> = Vec::new();
        for (index, &(bits, radius)) in groups.iter().enumerate() {
            let Some(bits) = bits else {
                continue;
            };
            if bits.is_empty() {
                continue;
            }
            if radius <= 0.0 {
                out[index] = Some(bits.clone());
                continue;
            }
            let r_cells = radius / self.frame.cell;
            let r2_max = (r_cells * r_cells).floor().min(f64::from(u32::MAX)) as u32;
            let pad = (r_cells.floor() as usize).saturating_add(1);
            let pad_words = pad.div_ceil(64);
            let row0 = bits.row0.saturating_sub(pad);
            let row1 = (bits.row0 + bits.rows() + pad).min(self.frame.rows);
            let word0 = bits.word0.saturating_sub(pad_words);
            let word1 = (bits.word0 + bits.width + pad_words).min(frame_words);
            let (rows, width) = (row1 - row0, word1 - word0);
            let cols = (word1 * 64).min(self.frame.cols) - word0 * 64;
            if cols > spiling_compute::MAX_EDT_DIM || rows > spiling_compute::MAX_EDT_DIM {
                out[index] = Some(self.dilate_host(bits, radius)?);
                continue;
            }
            let mut source = self.zeroed(rows * width)?;
            for r in 0..bits.rows() {
                let to = (bits.row0 + r - row0) * width + bits.word0 - word0;
                source[to..to + bits.width]
                    .copy_from_slice(&bits.data[r * bits.width..(r + 1) * bits.width]);
            }
            jobs.push(Padded {
                index,
                row0,
                word0,
                width,
                rows,
                cols,
                r2_max,
                source,
            });
        }
        if jobs.is_empty() {
            return Ok(out);
        }
        let morphs: Vec<spiling_compute::MorphGrid<'_>> = jobs
            .iter()
            .map(|job| spiling_compute::MorphGrid {
                cols: job.cols,
                rows: job.rows,
                words: &job.source,
                r2_max: job.r2_max,
            })
            .collect();
        let dilated = spiling_compute::morph_closed_disk_groups(&morphs, false, self.cancel)
            .map_err(map_compute_error)?;
        let built: Vec<Result<(usize, Bits), ManufacturingError>> = jobs
            .into_par_iter()
            .zip(dilated)
            .map(|(job, data)| {
                crate::working_set::scope(working_set, || {
                    (self.admit)(data.len().saturating_mul(8))?;
                    let mut result = Bits {
                        row0: job.row0,
                        word0: job.word0,
                        width: job.width,
                        data,
                    };
                    result.shrink();
                    Ok((job.index, result))
                })
            })
            .collect();
        for item in built {
            let (index, bits) = item?;
            out[index] = (!bits.is_empty()).then_some(bits);
        }
        Ok(out)
    }

    fn dilate_host(&self, bits: &Bits, radius: f64) -> Result<Bits, ManufacturingError> {
        let reach = structuring(radius / self.frame.cell);
        let extent = reach.iter().copied().max().unwrap_or(0);
        let frame_words = self.frame.cols.div_ceil(64);
        let pad_rows = reach.len().saturating_sub(1);
        let pad_words = extent.div_ceil(64);
        let row0 = bits.row0.saturating_sub(pad_rows);
        let row1 = (bits.row0 + bits.rows() + pad_rows).min(self.frame.rows);
        let word0 = bits.word0.saturating_sub(pad_words);
        let word1 = (bits.word0 + bits.width + pad_words).min(frame_words);
        let (rows, width) = (row1 - row0, word1 - word0);
        let mut source = self.zeroed(rows * width)?;
        for r in 0..bits.rows() {
            let to = (bits.row0 + r - row0) * width + bits.word0 - word0;
            source[to..to + bits.width]
                .copy_from_slice(&bits.data[r * bits.width..(r + 1) * bits.width]);
        }
        let mut extents: Vec<usize> = reach.clone();
        extents.sort_unstable();
        extents.dedup();
        let mut horizontal: Vec<Vec<u64>> = Vec::new();
        for &e in &extents {
            check_cancel(self.cancel)?;
            let mut grown = self.zeroed(source.len())?;
            for r in 0..rows {
                let row = &source[r * width..(r + 1) * width];
                for (w, slot) in grown[r * width..(r + 1) * width].iter_mut().enumerate() {
                    let mut word = 0u64;
                    for shift in -(e as i64)..=e as i64 {
                        word |= shifted(row, w, shift);
                    }
                    *slot = word;
                }
            }
            self.charge(source.len() * (2 * e + 1));
            horizontal.push(grown);
        }
        drop(source);
        let mut data = self.zeroed(rows * width)?;
        let tail = self.frame.cols % 64;
        for r in 0..rows {
            check_cancel(self.cancel)?;
            let out = &mut data[r * width..(r + 1) * width];
            for (k, e) in reach.iter().enumerate() {
                let grown = &horizontal[extents.binary_search(e).unwrap_or(0)];
                for n in [r.checked_sub(k), (k > 0).then_some(r + k)]
                    .into_iter()
                    .flatten()
                    .filter(|&n| n < rows)
                {
                    for (o, s) in out.iter_mut().zip(&grown[n * width..(n + 1) * width]) {
                        *o |= s;
                    }
                }
            }
            if tail != 0 && word1 == frame_words {
                out[width - 1] &= (1u64 << tail) - 1;
            }
            self.charge(width * (2 * reach.len()));
        }
        drop(horizontal);
        let mut result = Bits {
            row0,
            word0,
            width,
            data,
        };
        result.shrink();
        Ok(result)
    }

    /// Execute a non-tree support down-pass chunk completely on the compute
    /// device: dilates raw occupancy masks in VRAM via exact 2D integer EDT
    /// and carries every channel top-down across `layers` layers with one
    /// readback.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn down_sweep_chunk_gpu(
        &self,
        layers: usize,
        distance: f64,
        carried: &[Bits],
        fresh_raw: &[Option<Bits>],
        near_raw: &[Option<Bits>],
        near_for_layer: &[Option<usize>],
        materials: &[Bits],
        mat_slots: &[u32],
        seeds_by_ch_layer: &[Option<&Bits>],
        voids_unique: &[Bits],
        void_slots: &[u32],
    ) -> Result<Option<DownSweepResult>, ManufacturingError> {
        use rayon::prelude::*;
        let working_set = crate::working_set::current();
        let channels = carried.len();
        if layers == 0 || channels == 0 {
            return Ok(Some((vec![vec![None; layers]; channels], carried.to_vec())));
        }
        // Bounding window of cells that can possibly be active in this chunk:
        // carry_in union every entering seed.
        let mut win: Option<(usize, usize, usize, usize)> = None;
        let mut include = |bits: &Bits| {
            if bits.is_empty() {
                return;
            }
            let r0 = bits.row0;
            let r1 = bits.row0 + bits.rows();
            let w0 = bits.word0;
            let w1 = bits.word0 + bits.width;
            win = Some(match win {
                None => (r0, r1, w0, w1),
                Some((ar0, ar1, aw0, aw1)) => (ar0.min(r0), ar1.max(r1), aw0.min(w0), aw1.max(w1)),
            });
        };
        for c in carried {
            include(c);
        }
        for s in seeds_by_ch_layer.iter().flatten() {
            include(s);
        }
        let Some((r0, r1, w0, w1)) = win else {
            return Ok(Some((
                vec![vec![None; layers]; channels],
                vec![Bits::default(); channels],
            )));
        };
        let r_cells = (distance / self.frame.cell).max(0.0);
        let r2_max = (r_cells * r_cells).floor().min(f64::from(u32::MAX)) as u32;
        let pad = (r_cells.floor() as usize).saturating_add(1);
        let pad_words = pad.div_ceil(64);
        let frame_words = self.frame.cols.div_ceil(64);
        let row0 = r0.saturating_sub(pad);
        let row1 = (r1 + pad).min(self.frame.rows);
        let word0 = w0.saturating_sub(pad_words);
        let word1 = (w1 + pad_words).min(frame_words);
        let rows = row1 - row0;
        let width = word1 - word0;
        let cols = (word1 * 64).min(self.frame.cols) - word0 * 64;
        if cols > spiling_compute::MAX_EDT_DIM || rows > spiling_compute::MAX_EDT_DIM {
            return Ok(None);
        }
        let wpl = rows * width;

        let copy_into = |dst: &mut [u64], src: &Bits| {
            if src.is_empty() {
                return;
            }
            let sr0 = src.row0.max(row0);
            let sr1 = (src.row0 + src.rows()).min(row1);
            let sw0 = src.word0.max(word0);
            let sw1 = (src.word0 + src.width).min(word1);
            if sr0 >= sr1 || sw0 >= sw1 {
                return;
            }
            let span = sw1 - sw0;
            for r in sr0..sr1 {
                let d_off = (r - row0) * width + (sw0 - word0);
                let s_off = (r - src.row0) * src.width + (sw0 - src.word0);
                dst[d_off..d_off + span].copy_from_slice(&src.data[s_off..s_off + span]);
            }
        };

        // Pack unique non-empty raw occupancy slots (fresh + deduplicated near).
        let mut raw_occ_refs: Vec<&Bits> = Vec::new();
        let mut fresh_slots = vec![u32::MAX; layers];
        let mut near_slots = vec![u32::MAX; layers];
        for (l, bits) in fresh_raw.iter().enumerate() {
            if let Some(bits) = bits
                && !bits.is_empty()
            {
                fresh_slots[l] = raw_occ_refs.len() as u32;
                raw_occ_refs.push(bits);
            }
        }
        let mut near_occ_slot: Vec<u32> = vec![u32::MAX; near_raw.len()];
        for (idx, bits) in near_raw.iter().enumerate() {
            if let Some(bits) = bits
                && !bits.is_empty()
            {
                near_occ_slot[idx] = raw_occ_refs.len() as u32;
                raw_occ_refs.push(bits);
            }
        }
        for (l, &maybe_idx) in near_for_layer.iter().enumerate() {
            if let Some(idx) = maybe_idx {
                near_slots[l] = near_occ_slot[idx];
            }
        }
        let mut seed_refs: Vec<&Bits> = Vec::new();
        let mut seed_slots = vec![u32::MAX; channels * layers];
        for (idx, bits) in seeds_by_ch_layer.iter().enumerate() {
            if let Some(bits) = bits
                && !bits.is_empty()
            {
                seed_slots[idx] = seed_refs.len() as u32;
                seed_refs.push(bits);
            }
        }

        let total_stage_words = (raw_occ_refs.len()
            + materials.len()
            + seed_refs.len()
            + voids_unique.len()
            + channels
            + channels * layers)
            .saturating_mul(wpl);
        (self.admit)(total_stage_words.saturating_mul(8))?;
        self.charge(total_stage_words);

        let mut raw_occ_words = self.zeroed(raw_occ_refs.len() * wpl)?;
        for (slot, bits) in raw_occ_refs.iter().enumerate() {
            copy_into(&mut raw_occ_words[slot * wpl..(slot + 1) * wpl], bits);
        }
        let mut material_words = self.zeroed(materials.len() * wpl)?;
        for (slot, bits) in materials.iter().enumerate() {
            copy_into(&mut material_words[slot * wpl..(slot + 1) * wpl], bits);
        }
        let mut seed_words = self.zeroed(seed_refs.len() * wpl)?;
        for (slot, bits) in seed_refs.iter().enumerate() {
            copy_into(&mut seed_words[slot * wpl..(slot + 1) * wpl], bits);
        }
        let mut void_words = self.zeroed(voids_unique.len() * wpl)?;
        for (slot, bits) in voids_unique.iter().enumerate() {
            copy_into(&mut void_words[slot * wpl..(slot + 1) * wpl], bits);
        }
        let mut carry_in_words = self.zeroed(channels * wpl)?;
        for (c, bits) in carried.iter().enumerate() {
            copy_into(&mut carry_in_words[c * wpl..(c + 1) * wpl], bits);
        }

        let active_flat = spiling_compute::support_down_sweep_chunk(
            &spiling_compute::DownSweepChunk {
                cols,
                rows,
                layers,
                channels,
                dilate_r2_max: r2_max,
                raw_occ_count: raw_occ_refs.len(),
                raw_occ_words: &raw_occ_words,
                material_words: &material_words,
                seed_words: &seed_words,
                void_words: &void_words,
                carry_in_words: &carry_in_words,
                fresh_slots: &fresh_slots,
                near_slots: &near_slots,
                mat_slots,
                seed_slots: &seed_slots,
                void_slots,
            },
            self.cancel,
        )
        .map_err(map_compute_error)?;
        drop((
            raw_occ_words,
            material_words,
            seed_words,
            void_words,
            carry_in_words,
        ));

        let total_out = channels * layers;
        let unpacked: Vec<Result<Option<Bits>, ManufacturingError>> = (0..total_out)
            .into_par_iter()
            .map(|idx| {
                crate::working_set::scope(working_set, || {
                    let slice = &active_flat[idx * wpl..(idx + 1) * wpl];
                    if slice.iter().all(|&w| w == 0) {
                        return Ok(None);
                    }
                    // Find tight bounding rows and words before copying so we
                    // only allocate the live window.
                    let mut first_r = rows;
                    let mut last_r = 0usize;
                    let mut first_w = width;
                    let mut last_w = 0usize;
                    for r in 0..rows {
                        let row_slice = &slice[r * width..(r + 1) * width];
                        for (w, &val) in row_slice.iter().enumerate() {
                            if val != 0 {
                                first_r = first_r.min(r);
                                last_r = last_r.max(r);
                                first_w = first_w.min(w);
                                last_w = last_w.max(w);
                            }
                        }
                    }
                    let new_rows = last_r - first_r + 1;
                    let new_width = last_w - first_w + 1;
                    let len = new_rows * new_width;
                    let mut data = Vec::new();
                    self.reserve(&mut data, len)?;
                    for r in first_r..=last_r {
                        data.extend_from_slice(&slice[r * width + first_w..=r * width + last_w]);
                    }
                    Ok(Some(Bits {
                        row0: row0 + first_r,
                        word0: word0 + first_w,
                        width: new_width,
                        data,
                    }))
                })
            })
            .collect();

        let mut per_ch: Vec<Vec<Option<Bits>>> =
            (0..channels).map(|_| Vec::with_capacity(layers)).collect();
        let mut iter = unpacked.into_iter();
        for ch_layers in &mut per_ch {
            for _ in 0..layers {
                ch_layers.push(iter.next().expect("exact output count")?);
            }
        }
        let carry_out = per_ch
            .iter()
            .map(|ch_layers| ch_layers[0].clone().unwrap_or_default())
            .collect();
        Ok(Some((per_ch, carry_out)))
    }

    /// The cells of `bits` inside `other`'s window grown by `pad` (whole
    /// words across): what a dilation by at most `pad` can bring into it.
    pub(super) fn near_window(
        &self,
        bits: &Bits,
        other: &Bits,
        pad: f64,
    ) -> Result<Bits, ManufacturingError> {
        if bits.is_empty() || other.is_empty() {
            return Ok(Bits::default());
        }
        let cells = (pad / self.frame.cell).ceil() as usize + 1;
        let rows = other.row0.saturating_sub(cells)..other.row0 + other.rows() + cells;
        let words = other.word0.saturating_sub(cells.div_ceil(64))
            ..other.word0 + other.width + cells.div_ceil(64);
        let row0 = rows.start.max(bits.row0);
        let row1 = rows.end.min(bits.row0 + bits.rows());
        let word0 = words.start.max(bits.word0);
        let word1 = words.end.min(bits.word0 + bits.width);
        if row0 >= row1 || word0 >= word1 {
            return Ok(Bits::default());
        }
        let width = word1 - word0;
        let mut data = self.zeroed((row1 - row0) * width)?;
        for row in row0..row1 {
            for word in word0..word1 {
                data[(row - row0) * width + word - word0] = bits.word(row, word);
            }
        }
        let mut out = Bits {
            row0,
            word0,
            width,
            data,
        };
        out.shrink();
        Ok(out)
    }

    /// The cells of `bits` that satisfy `keep`, by frame column and row.
    pub(super) fn select(
        &self,
        bits: &Bits,
        mut keep: impl FnMut(usize, usize) -> bool,
    ) -> Result<Bits, ManufacturingError> {
        let mut spans: Vec<Span> = Vec::new();
        let mut open: Option<Span> = None;
        let mut failed = None;
        bits.for_each_cell(|c, r| {
            if failed.is_some() {
                return;
            }
            let (c32, r32) = (c as u32, r as u32);
            if !keep(c, r) {
                return;
            }
            match &mut open {
                Some(span) if span.row == r32 && span.to == c32 => span.to = c32 + 1,
                _ => {
                    if let Some(done) = open.take() {
                        if let Err(e) = self.reserve(&mut spans, 1) {
                            failed = Some(e);
                            return;
                        }
                        spans.push(done);
                    }
                    open = Some(Span {
                        row: r32,
                        from: c32,
                        to: c32 + 1,
                    });
                }
            }
        });
        if let Some(e) = failed {
            return Err(e);
        }
        if let Some(done) = open {
            self.reserve(&mut spans, 1)?;
            spans.push(done);
        }
        self.bits_of(&spans)
    }

    /// The 8-connected components of `bits`, in order of their first cell.
    pub(super) fn components(&self, bits: &Bits) -> Result<Vec<Bits>, ManufacturingError> {
        let mut spans: Vec<Span> = Vec::new();
        for r in 0..bits.rows() {
            check_cancel(self.cancel)?;
            let row = &bits.data[r * bits.width..(r + 1) * bits.width];
            let mut col = 0usize;
            let total = bits.width * 64;
            while col < total {
                let set = |c: usize| row[c / 64] >> (c % 64) & 1 == 1;
                if !set(col) {
                    col += 1;
                    continue;
                }
                let from = col;
                while col < total && set(col) {
                    col += 1;
                }
                self.reserve(&mut spans, 1)?;
                spans.push(Span {
                    row: (bits.row0 + r) as u32,
                    from: (bits.word0 * 64 + from) as u32,
                    to: (bits.word0 * 64 + col) as u32,
                });
            }
        }
        self.charge(spans.len());
        // Union-find over runs; runs on adjacent rows join when their
        // closed column ranges touch (8-connectivity).
        let mut parent: Vec<usize> = Vec::new();
        self.reserve(&mut parent, spans.len())?;
        parent.extend(0..spans.len());
        fn find(parent: &mut [usize], mut i: usize) -> usize {
            while parent[i] != i {
                parent[i] = parent[parent[i]];
                i = parent[i];
            }
            i
        }
        let mut previous = 0..0;
        let mut start = 0;
        while start < spans.len() {
            let row = spans[start].row;
            let mut end = start;
            while end < spans.len() && spans[end].row == row {
                end += 1;
            }
            if previous.end > previous.start && spans[previous.start].row + 1 == row {
                let mut j = previous.start;
                for i in start..end {
                    while j < previous.end && spans[j].to < spans[i].from {
                        j += 1;
                    }
                    let mut k = j;
                    while k < previous.end && spans[k].from <= spans[i].to {
                        let (a, b) = (find(&mut parent, i), find(&mut parent, k));
                        if a != b {
                            parent[a.max(b)] = a.min(b);
                        }
                        k += 1;
                    }
                }
            }
            previous = start..end;
            start = end;
        }
        let mut label: Vec<usize> = Vec::new();
        self.reserve(&mut label, spans.len())?;
        let mut groups: Vec<Vec<Span>> = Vec::new();
        for (i, span) in spans.iter().enumerate() {
            let root = find(&mut parent, i);
            let at = if root == i {
                self.reserve(&mut groups, 1)?;
                groups.push(Vec::new());
                groups.len() - 1
            } else {
                label[root]
            };
            label.push(at);
            self.reserve(&mut groups[at], 1)?;
            groups[at].push(*span);
        }
        groups.iter().map(|group| self.bits_of(group)).collect()
    }

    /// Polygons inside the cell set with few vertices: erode by one cell,
    /// trace cell-edge boundaries, Douglas–Peucker at one cell, and resolve
    /// any simplification crossing by even-odd overlay. Every output point is
    /// within one cell of the eroded set, hence inside the original set.
    pub(super) fn contour(&self, bits: &Bits) -> Result<MultiPolygon<f64>, ManufacturingError> {
        let core = self.erode(bits, self.frame.cell)?;
        self.polygons(&core, false, 1.0)
    }

    /// [`Self::contour`] from an already one-cell-eroded `core` grid, so
    /// callers can batch all erosions in one [`Self::erode_groups`] launch.
    pub(super) fn contour_from_eroded(
        &self,
        core: &Bits,
    ) -> Result<MultiPolygon<f64>, ManufacturingError> {
        self.polygons(core, false, 1.0)
    }

    /// Polygons on the boundary of the cell set itself: trace cell-edge
    /// boundaries and Douglas–Peucker within `tolerance_mm` (at least one
    /// cell), keeping only chords that stay inside the closed set cells, then
    /// resolve crossings by even-odd overlay. Every output point lies in a
    /// closed set cell.
    pub(super) fn boundary(
        &self,
        bits: &Bits,
        tolerance_mm: f64,
    ) -> Result<MultiPolygon<f64>, ManufacturingError> {
        self.polygons(bits, true, (tolerance_mm / self.frame.cell).max(1.0))
    }

    fn polygons(
        &self,
        core: &Bits,
        constrained: bool,
        tolerance_cells: f64,
    ) -> Result<MultiPolygon<f64>, ManufacturingError> {
        if core.is_empty() {
            return Ok(MultiPolygon(Vec::new()));
        }
        let rings = self.trace(core)?;
        let frame = &self.frame;
        let mut contours: Vec<Vec<[f64; 2]>> = Vec::new();
        self.reserve(&mut contours, rings.len())?;
        for ring in &rings {
            check_cancel(self.cancel)?;
            let simplified = simplify_ring(ring, tolerance_cells, |a, b| {
                if !constrained {
                    return true;
                }
                self.charge(
                    (a[0] - b[0]).unsigned_abs() as usize + (a[1] - b[1]).unsigned_abs() as usize,
                );
                chord_inside(core, a, b)
            });
            self.charge(ring.len());
            if simplified.len() >= 3 {
                contours.push(
                    simplified
                        .iter()
                        .map(|&[col, row]| [frame.x(col as f64), frame.y(row as f64)])
                        .collect(),
                );
            }
        }
        drop(rings);
        if contours.is_empty() {
            return Ok(MultiPolygon(Vec::new()));
        }
        use i_overlay::core::fill_rule::FillRule;
        let points: usize = contours.iter().map(Vec::len).sum();
        (self.admit)(points.saturating_mul(64))?;
        self.charge(points);
        crate::planner::boolean::int_overlay::overlay_rings_mm(&contours, FillRule::EvenOdd)
    }

    /// Closed boundary rings in corner coordinates, interior on the left
    /// (exteriors counterclockwise, holes clockwise). At a corner shared by
    /// two diagonal cells the ring turns left, so such cells stay separate.
    fn trace(&self, bits: &Bits) -> Result<Vec<Vec<[i64; 2]>>, ManufacturingError> {
        // (start corner key, direction): 0 +x, 1 +y, 2 −x, 3 −y.
        let mut edges: Vec<(u64, u8)> = Vec::new();
        let key = |col: usize, row: usize| ((row as u64) << 32) | col as u64;
        let width = bits.width;
        let zero = vec![0u64; width];
        for r in 0..=bits.rows() {
            check_cancel(self.cancel)?;
            let row = bits.row0 + r;
            let above = bits.row(row).unwrap_or(&zero);
            let below = row
                .checked_sub(1)
                .and_then(|n| bits.row(n))
                .unwrap_or(&zero);
            for w in 0..width {
                let base = (bits.word0 + w) * 64;
                let (up, down) = (above[w] & !below[w], below[w] & !above[w]);
                self.reserve(&mut edges, (up.count_ones() + down.count_ones()) as usize)?;
                for_bits(up, |b| edges.push((key(base + b, row), 0)));
                for_bits(down, |b| edges.push((key(base + b + 1, row), 2)));
            }
            if r == bits.rows() {
                break;
            }
            let mut previous = 0u64;
            for w in 0..=width {
                let current = above.get(w).copied().unwrap_or(0);
                let left = (current << 1) | (previous >> 63);
                let (rise, fall) = (current & !left, !current & left);
                previous = current;
                let base = (bits.word0 + w) * 64;
                self.reserve(&mut edges, (rise.count_ones() + fall.count_ones()) as usize)?;
                for_bits(rise, |b| edges.push((key(base + b, row + 1), 3)));
                for_bits(fall, |b| edges.push((key(base + b, row), 1)));
            }
            self.charge(width * 2);
        }
        edges.sort_unstable();
        let mut used = Vec::new();
        self.reserve(&mut used, edges.len())?;
        used.resize(edges.len(), false);
        let step = |k: u64, dir: u8| -> u64 {
            let (col, row) = ((k & 0xffff_ffff) as i64, (k >> 32) as i64);
            let (col, row) = match dir {
                0 => (col + 1, row),
                1 => (col, row + 1),
                2 => (col - 1, row),
                _ => (col, row - 1),
            };
            ((row as u64) << 32) | col as u64
        };
        let mut rings = Vec::new();
        let mut walk: Vec<(u64, u8)> = Vec::new();
        for start in 0..edges.len() {
            if used[start] {
                continue;
            }
            check_cancel(self.cancel)?;
            walk.clear();
            let mut at = start;
            loop {
                used[at] = true;
                let (corner, dir) = edges[at];
                self.reserve(&mut walk, 1)?;
                walk.push((corner, dir));
                let end = step(corner, dir);
                let from = edges.partition_point(|e| e.0 < end);
                let candidates = &edges[from..edges[from..].partition_point(|e| e.0 == end) + from];
                let next = match candidates {
                    [only] => only.1,
                    [_, _] => (dir + 1) % 4,
                    _ => {
                        return Err(error(
                            ManufacturingErrorCode::NativeConditioningFailure,
                            "support grid boundary is not a closed ring",
                        ));
                    }
                };
                let Some(offset) = candidates.iter().position(|e| e.1 == next) else {
                    return Err(error(
                        ManufacturingErrorCode::NativeConditioningFailure,
                        "support grid boundary turn is not available",
                    ));
                };
                at = from + offset;
                if used[at] {
                    break;
                }
            }
            self.charge(walk.len());
            let n = walk.len();
            let mut ring = Vec::new();
            self.reserve(&mut ring, n)?;
            for i in 0..n {
                if walk[(i + n - 1) % n].1 != walk[i].1 {
                    let k = walk[i].0;
                    ring.push([(k & 0xffff_ffff) as i64, (k >> 32) as i64]);
                }
            }
            rings.push(ring);
        }
        Ok(rings)
    }
}

fn map_compute_error(failure: spiling_compute::ComputeError) -> ManufacturingError {
    match failure {
        spiling_compute::ComputeError::Cancelled => error(
            ManufacturingErrorCode::Cancelled,
            "support compute batch cancelled",
        ),
        other => error(
            ManufacturingErrorCode::NativeConditioningFailure,
            format!("support compute batch: {other}"),
        ),
    }
}

/// Polygon edges as coordinate pairs, closing each ring.
fn edges(polygon: &Polygon<f64>) -> impl Iterator<Item = [[f64; 2]; 2]> + '_ {
    std::iter::once(polygon.exterior())
        .chain(polygon.interiors())
        .flat_map(|ring| {
            let n = ring.0.len();
            (0..n).filter_map(move |i| {
                let (p, q) = (ring.0[i], ring.0[(i + 1) % n]);
                (p != q).then_some([[p.x, p.y], [q.x, q.y]])
            })
        })
}

fn for_bits(mut word: u64, mut visit: impl FnMut(usize)) {
    while word != 0 {
        let bit = word.trailing_zeros() as usize;
        visit(bit);
        word &= word - 1;
    }
}

/// Set columns `[from, to)` of one row slice.
fn set_range(row: &mut [u64], from: usize, to: usize) {
    if from >= to {
        return;
    }
    let (first, last) = (from / 64, (to - 1) / 64);
    for (w, word) in row.iter_mut().enumerate().take(last + 1).skip(first) {
        let mut mask = !0u64;
        if w == first {
            mask &= !0u64 << (from % 64);
        }
        if w == last {
            mask &= !0u64 >> (63 - (to - 1) % 64);
        }
        *word |= mask;
    }
}

/// Word `w` of a row whose bit `b` is the source bit `64w + b + shift`.
fn shifted(source: &[u64], w: usize, shift: i64) -> u64 {
    let bit = w as i64 * 64 + shift;
    let (q, off) = (bit.div_euclid(64), bit.rem_euclid(64) as u32);
    let get = |i: i64| {
        usize::try_from(i)
            .ok()
            .and_then(|i| source.get(i))
            .copied()
            .unwrap_or(0)
    };
    if off == 0 {
        get(q)
    } else {
        (get(q) >> off) | (get(q + 1) << (64 - off))
    }
}

/// Horizontal reach in cells for each row offset of the closed-distance
/// disk of `radius` cells: offset `(k, j)` is within reach when the gap
/// between the two closed cells is at most `radius`.
fn structuring(radius: f64) -> Vec<usize> {
    let mut reach = Vec::new();
    for k in 0usize.. {
        let gap = k.saturating_sub(1) as f64;
        if gap > radius {
            break;
        }
        reach.push(1 + (radius * radius - gap * gap).sqrt().floor() as usize);
    }
    reach
}

/// The left and right tangents of a closed capsule and its two end disks.
struct Capsule {
    ends: [[f64; 2]; 2],
    radius: f64,
    radius_squared: f64,
    tangents: Option<[[[f64; 2]; 2]; 2]>,
}

impl Capsule {
    #[inline]
    fn new(a: [f64; 2], b: [f64; 2], radius: f64) -> Self {
        let ends = if a[0] <= b[0] { [a, b] } else { [b, a] };
        let [a, b] = ends;
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let length = dx.hypot(dy);
        let tangents = (length > 0.0).then(|| {
            let nx = (dy.abs() / length) * radius;
            let ny = (dx / length).copysign(dy) * radius;
            [
                [[a[0] - nx, a[1] + ny], [b[0] - nx, b[1] + ny]],
                [[a[0] + nx, a[1] - ny], [b[0] + nx, b[1] - ny]],
            ]
        });
        Self {
            ends,
            radius,
            radius_squared: radius * radius,
            tangents,
        }
    }

    /// X extent within the horizontal band `[y0, y1]`. Each disk reaches
    /// farthest at the ordinate closest to its center. Between the disks
    /// only the left tangent can extend the left bound (and vice versa).
    #[inline]
    fn band(&self, [bottom, top]: [f64; 2]) -> Option<(f64, f64)> {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for [x, y] in self.ends {
            let distance = (bottom - y).max(y - top).max(0.0);
            if distance <= self.radius {
                let half = (self.radius_squared - distance * distance).max(0.0).sqrt();
                lo = lo.min(x - half);
                hi = hi.max(x + half);
            }
        }
        if let Some([left, right]) = &self.tangents {
            if let Some(x) = tangent_extent(left[0], left[1], bottom, top) {
                lo = lo.min(x);
            }
            if let Some(x) = tangent_extent(right[1], right[0], bottom, top) {
                hi = hi.max(x);
            }
        }
        (lo <= hi).then_some((lo, hi))
    }
}

/// X coordinate at the first point of the oriented tangent inside the band.
#[inline]
fn tangent_extent(from: [f64; 2], to: [f64; 2], bottom: f64, top: f64) -> Option<f64> {
    let boundary = if from[1] < bottom && to[1] >= bottom {
        bottom
    } else if from[1] > top && to[1] <= top {
        top
    } else {
        return (from[1] >= bottom && from[1] <= top).then_some(from[0]);
    };
    let fraction = (boundary - from[1]) / (to[1] - from[1]);
    Some(from[0] + (to[0] - from[0]) * fraction)
}

/// Douglas–Peucker on a closed ring of integer corners, splitting at the
/// vertex farthest from the first. Every dropped vertex lies within
/// `tolerance` of its replacing segment, and every replacing segment that
/// spans dropped vertices is one `accept` admits.
fn simplify_ring(
    ring: &[[i64; 2]],
    tolerance: f64,
    mut accept: impl FnMut([i64; 2], [i64; 2]) -> bool,
) -> Vec<[i64; 2]> {
    let n = ring.len();
    if n < 4 {
        return ring.to_vec();
    }
    let point = |i: usize| ring[i % n].map(|v| v as f64);
    let far = (1..n)
        .max_by(|&i, &j| {
            let d = |k: usize| {
                let p = point(k);
                let o = point(0);
                (p[0] - o[0]).hypot(p[1] - o[1])
            };
            d(i).total_cmp(&d(j)).then(j.cmp(&i))
        })
        .unwrap_or(1);
    let mut keep = vec![false; n];
    keep[0] = true;
    keep[far] = true;
    let mut stack = vec![(0usize, far), (far, n)];
    while let Some((i, j)) = stack.pop() {
        let (a, b) = (point(i), point(j));
        let mut best = (0.0f64, 0usize);
        for k in i + 1..j {
            let d = segment_distance(point(k), a, b);
            if d > best.0 {
                best = (d, k);
            }
        }
        if j > i + 1 && (best.0 > tolerance || !accept(ring[i], ring[j % n])) {
            let split = if best.1 > i { best.1 } else { (i + j) / 2 };
            keep[split] = true;
            stack.push((i, split));
            stack.push((split, j));
        }
    }
    (0..n).filter(|&i| keep[i]).map(|i| ring[i]).collect()
}

/// Whether segment `ab` (cell-corner coordinates) lies inside the closed
/// set cells: it is cut at every cell line, and each piece, lying in one
/// cell's closure, needs a set cell holding its midpoint.
fn chord_inside(bits: &Bits, a: [i64; 2], b: [i64; 2]) -> bool {
    let (p, q) = (a.map(|v| v as f64), b.map(|v| v as f64));
    let mut cuts = vec![0.0, 1.0];
    for axis in 0..2 {
        let (lo, hi) = (a[axis].min(b[axis]), a[axis].max(b[axis]));
        for line in lo + 1..hi {
            cuts.push((line as f64 - p[axis]) / (q[axis] - p[axis]));
        }
    }
    cuts.sort_unstable_by(f64::total_cmp);
    cuts.dedup();
    let candidates = |v: f64| {
        let f = v.floor();
        if f == v { [f - 1.0, f] } else { [f, f] }
    };
    cuts.windows(2).all(|w| {
        let t = (w[0] + w[1]) * 0.5;
        let m = [p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t];
        candidates(m[0]).iter().any(|&col| {
            candidates(m[1]).iter().any(|&row| {
                col >= 0.0
                    && row >= 0.0
                    && bits.word(row as usize, col as usize / 64) >> (col as usize % 64) & 1 == 1
            })
        })
    })
}

fn segment_distance(p: [f64; 2], a: [f64; 2], b: [f64; 2]) -> f64 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let length = dx * dx + dy * dy;
    let t = if length == 0.0 {
        0.0
    } else {
        (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / length).clamp(0.0, 1.0)
    };
    (p[0] - a[0] - t * dx).hypot(p[1] - a[1] - t * dy)
}

#[cfg(test)]
mod tests;
