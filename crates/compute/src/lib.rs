// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Bounded session-owned data-parallel kernels whose results are identical on every backend.

#[doc(hidden)]
pub mod capsule_cases;
mod edt;
mod kernels;
mod runtime;
mod scanline;

pub use edt::MAX_EDT_DIM;
pub use scanline::{MAX_SCANLINE_COORD_NM, ScanlineCrossings};

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

pub use runtime::{configure, status};
pub use spiling_contracts::compute::{
    ComputeBackend, ComputeDevice, ComputeSettings, ComputeStatus,
};

/// Output words one mask segment uploads and reads back at most, unless a
/// single row is wider. Larger masks run as several segments.
const MASK_SEGMENT_WORDS: usize = 1 << 20;
/// Encoded input words one mask segment uploads at most, unless a single
/// group is larger.
const MASK_SEGMENT_INPUT: usize = 1 << 22;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComputeError {
    Cancelled,
    InvalidInput(&'static str),
    AlreadyConfigured,
    Initialization(String),
    Execution(String),
    Allocation,
    Poisoned,
}

impl fmt::Display for ComputeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("compute batch cancelled"),
            Self::InvalidInput(message) => write!(formatter, "invalid compute input: {message}"),
            Self::AlreadyConfigured => {
                formatter.write_str("compute settings are immutable after initialization")
            }
            Self::Initialization(message) => {
                write!(formatter, "compute initialization failed: {message}")
            }
            Self::Execution(message) => write!(formatter, "compute execution failed: {message}"),
            Self::Allocation => formatter.write_str("compute buffer allocation failed"),
            Self::Poisoned => formatter.write_str("compute session lock is poisoned"),
        }
    }
}

impl std::error::Error for ComputeError {}

/// Row-major query × input mask. Padding bits are zero and cannot be addressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskRows {
    rows: usize,
    columns: usize,
    words_per_row: usize,
    words: Vec<u32>,
}

impl MaskRows {
    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn selected_columns(&self, row: usize) -> Option<impl Iterator<Item = usize> + '_> {
        if row >= self.rows {
            return None;
        }
        let start = row * self.words_per_row;
        Some(
            self.words[start..start + self.words_per_row]
                .iter()
                .copied()
                .enumerate()
                .flat_map(|(word_index, mut bits)| {
                    std::iter::from_fn(move || {
                        if bits == 0 {
                            return None;
                        }
                        let bit =
                            usize::try_from(bits.trailing_zeros()).expect("bit index fits usize");
                        bits &= bits - 1;
                        Some(word_index * 32 + bit)
                    })
                })
                .take_while(|column| *column < self.columns),
        )
    }

    pub fn get(&self, row: usize, column: usize) -> Option<bool> {
        if row >= self.rows || column >= self.columns {
            return None;
        }
        let word = self.words.get(row * self.words_per_row + column / 32)?;
        Some(word & (1 << (column % 32)) != 0)
    }
}

#[derive(Clone, Copy)]
struct Shape {
    rows: usize,
    columns: usize,
    words_per_row: usize,
    words: usize,
}

impl Shape {
    fn new(rows: usize, columns: usize) -> Result<Self, ComputeError> {
        let words_per_row = columns.div_ceil(32);
        let words = rows
            .checked_mul(words_per_row)
            .ok_or(ComputeError::InvalidInput("mask shape overflows"))?;
        if u32::try_from(columns).is_err() {
            return Err(ComputeError::InvalidInput("mask columns exceed u32"));
        }
        Ok(Self {
            rows,
            columns,
            words_per_row,
            words,
        })
    }

    fn empty(self) -> Result<MaskRows, ComputeError> {
        Ok(MaskRows {
            rows: self.rows,
            columns: self.columns,
            words_per_row: self.words_per_row,
            words: zeroed_words(self.words)?,
        })
    }
}

/// Exact half-open crossing, including reversed endpoints: `(a <= q && q < b) || (b <= q && q < a)`.
/// Rows are coordinates and columns are ranges; any size runs.
pub fn row_crossings(
    edge_ranges: &[[f64; 2]],
    coordinates: &[f64],
    cancel: &AtomicBool,
) -> Result<MaskRows, ComputeError> {
    intervals(edge_ranges, coordinates, cancel, 0)
}

/// `row_crossings` for many independent `(edge_ranges, coordinates)` groups
/// in one request: one stage's worth of work shares one launch.
pub fn row_crossings_groups(
    groups: &[(&[[f64; 2]], &[f64])],
    cancel: &AtomicBool,
) -> Result<Vec<MaskRows>, ComputeError> {
    check_cancel(cancel)?;
    let mut encoded = Vec::new();
    encoded
        .try_reserve_exact(groups.len())
        .map_err(|_| ComputeError::Allocation)?;
    for (ranges, coordinates) in groups {
        validate_finite(ranges.iter().flatten().chain(coordinates.iter()), cancel)?;
        let shape = Shape::new(coordinates.len(), ranges.len())?;
        encoded.push(runtime::interval_group(
            shape,
            ranges,
            coordinates,
            cancel,
            0,
        )?);
    }
    let masks = runtime::execute_masks(encoded, cancel)?;
    if masks.len() != groups.len() {
        return Err(ComputeError::Execution(
            "mask round returned the wrong group count".into(),
        ));
    }
    Ok(masks)
}

/// Exact closed interval membership. Endpoints may be reversed; zero-width intervals include their point.
pub fn interval_membership(
    ranges: &[[f64; 2]],
    coordinates: &[f64],
    cancel: &AtomicBool,
) -> Result<MaskRows, ComputeError> {
    intervals(ranges, coordinates, cancel, 2)
}

fn intervals(
    ranges: &[[f64; 2]],
    coordinates: &[f64],
    cancel: &AtomicBool,
    kind: u32,
) -> Result<MaskRows, ComputeError> {
    check_cancel(cancel)?;
    validate_finite(ranges.iter().flatten().chain(coordinates), cancel)?;
    let shape = Shape::new(coordinates.len(), ranges.len())?;
    if shape.words == 0 {
        return shape.empty();
    }
    let group = runtime::interval_group(shape, ranges, coordinates, cancel, kind)?;
    single(runtime::execute_masks(vec![group], cancel)?)
}

fn single(mut masks: Vec<MaskRows>) -> Result<MaskRows, ComputeError> {
    match (masks.pop(), masks.is_empty()) {
        (Some(mask), true) => Ok(mask),
        _ => Err(ComputeError::Execution(
            "mask round returned the wrong group count".into(),
        )),
    }
}

/// Exact closed overlap of `[min_x, min_y, max_x, max_y]` boxes. Inverted boxes are invalid.
/// Rows are queries and columns are boxes; any size runs.
pub fn box_overlaps(
    boxes: &[[f64; 4]],
    queries: &[[f64; 4]],
    cancel: &AtomicBool,
) -> Result<MaskRows, ComputeError> {
    check_cancel(cancel)?;
    validate_finite(
        boxes.iter().flatten().chain(queries.iter().flatten()),
        cancel,
    )?;
    if boxes
        .iter()
        .chain(queries)
        .any(|bounds| bounds[0] > bounds[2] || bounds[1] > bounds[3])
    {
        return Err(ComputeError::InvalidInput("box minima exceed maxima"));
    }
    let shape = Shape::new(queries.len(), boxes.len())?;
    if shape.words == 0 {
        return shape.empty();
    }
    let group = runtime::box_group(shape, boxes, queries, cancel)?;
    single(runtime::execute_masks(vec![group], cancel)?)
}

/// Largest capsule coordinate or radius, in ticks: keeps every product the
/// exact capsule test forms inside `i64`.
pub const MAX_CAPSULE_TICKS: i64 = 1 << 30;
/// Longest capsule segment, in ticks, the exact test admits.
pub const MAX_CAPSULE_SEGMENT_TICKS: i64 = 1 << 12;
/// Largest capsule radius, in ticks, the exact test admits.
pub const MAX_CAPSULE_RADIUS_TICKS: i64 = 1 << 17;

/// One group's cells as a dense row-major window of 64-cell words: rows
/// `row0..row0 + rows`, word columns `word0..word0 + width`; bit `b` of word
/// `w` is column `64 w + b`. An empty group has an empty window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CellMask {
    pub row0: u32,
    pub rows: u32,
    pub word0: u32,
    pub width: u32,
    pub words: Vec<u64>,
}

/// Every cell whose closed square meets a closed capsule `[ax, ay, bx, by,
/// radius]` (integer ticks, `cell` ticks per grid cell, a power of two; columns
/// `0..columns`), per group. Capsule `i` reaches `rows[i][1]` rows from
/// `rows[i][0]`; group `g` holds capsules `group_ends[g - 1]..group_ends[g]`.
/// Exact integer decisions: identical on every backend. Any batch size runs;
/// large batches are split into bounded segments of whole groups.
pub fn capsule_masks(
    capsules: &[[i64; 5]],
    rows: &[[u32; 2]],
    group_ends: &[usize],
    cell: i64,
    columns: i64,
    cancel: &AtomicBool,
) -> Result<Vec<CellMask>, ComputeError> {
    check_cancel(cancel)?;
    // A power-of-two cell lets the kernel divide by shifting.
    if !(1..=1 << 16).contains(&cell)
        || cell.count_ones() != 1
        || !(1..=i64::from(i32::MAX)).contains(&columns)
    {
        return Err(ComputeError::InvalidInput("capsule grid shape"));
    }
    if rows.len() != capsules.len()
        || group_ends.windows(2).any(|pair| pair[0] > pair[1])
        || group_ends.last().is_some_and(|&end| end != capsules.len())
        || (group_ends.is_empty() && !capsules.is_empty())
    {
        return Err(ComputeError::InvalidInput("capsule groups"));
    }
    // Each group's window holds every column and row its capsules can
    // reach, by the kernel's own bounds.
    let mut windows = Vec::new();
    windows
        .try_reserve_exact(group_ends.len())
        .map_err(|_| ComputeError::Allocation)?;
    let mut first = 0usize;
    for &end in group_ends {
        let mut bounds: Option<[i64; 4]> = None;
        for (index, (&[ax, ay, bx, by, radius], &[row, count])) in capsules[first..end]
            .iter()
            .zip(&rows[first..end])
            .enumerate()
        {
            if index % 1_024 == 0 {
                check_cancel(cancel)?;
            }
            if [ax, ay, bx, by].iter().any(|v| v.abs() > MAX_CAPSULE_TICKS)
                || !(0..=MAX_CAPSULE_RADIUS_TICKS).contains(&radius)
                || (bx - ax).abs().max((by - ay).abs()) > MAX_CAPSULE_SEGMENT_TICKS
            {
                return Err(ComputeError::InvalidInput(
                    "capsule outside the exact range",
                ));
            }
            if row.checked_add(count).is_none() {
                return Err(ComputeError::InvalidInput("capsule row range"));
            }
            if count == 0 {
                continue;
            }
            let first_column = ((ax.min(bx) - radius - 1).max(0) / cell).min(columns - 1);
            let last_column = ((ax.max(bx) + radius).max(0) / cell).min(columns - 1);
            let (row0, row1) = (i64::from(row), i64::from(row) + i64::from(count) - 1);
            bounds = Some(match bounds {
                None => [row0, row1, first_column, last_column],
                Some([r0, r1, c0, c1]) => [
                    r0.min(row0),
                    r1.max(row1),
                    c0.min(first_column),
                    c1.max(last_column),
                ],
            });
        }
        windows.push(bounds.map_or([0; 4], |[r0, r1, c0, c1]| {
            [
                r0 as u32,
                (r1 - r0 + 1) as u32,
                (c0 / 64) as u32,
                (c1 / 64 - c0 / 64 + 1) as u32,
            ]
        }));
        first = end;
    }
    runtime::execute_capsule_masks(capsules, rows, group_ends, &windows, cell, columns, cancel)
}

/// Dense packed 2D binary grid (`rows` × `cols`, row-major `u64` words with
/// `cols.div_ceil(64)` words per row) for exact integer 2D EDT.
#[derive(Clone, Copy)]
pub struct BinaryGrid<'a> {
    pub cols: usize,
    pub rows: usize,
    pub words: &'a [u64],
}

/// Dense packed 2D binary grid plus exact squared closed-cell radius threshold
/// `r2_max = floor(radius_cells^2)` for closed-cell disk dilation or erosion.
#[derive(Clone, Copy)]
pub struct MorphGrid<'a> {
    pub cols: usize,
    pub rows: usize,
    pub words: &'a [u64],
    pub r2_max: u32,
}

/// Inputs for one device-resident support down-pass chunk (`layers` layers ×
/// `channels` channels on one shared `rows × cols` packed grid).
/// Slot tables use `u32::MAX` to indicate an empty mask.
pub struct DownSweepChunk<'a> {
    pub cols: usize,
    pub rows: usize,
    pub layers: usize,
    pub channels: usize,
    pub dilate_r2_max: u32,
    pub raw_occ_count: usize,
    pub raw_occ_words: &'a [u64],
    pub material_words: &'a [u64],
    pub seed_words: &'a [u64],
    pub void_words: &'a [u64],
    pub carry_in_words: &'a [u64],
    pub fresh_slots: &'a [u32],
    pub near_slots: &'a [u32],
    pub mat_slots: &'a [u32],
    pub seed_slots: &'a [u32],
    pub void_slots: &'a [u32],
}

/// Exact integer squared Euclidean distance (`dc^2 + dr^2`, or `u32::MAX` when
/// no foreground cell is set) for every cell of every grid in `grids`.
/// Uses separable exact integer Meijster 2D EDT; bit-identical across CPU and GPU.
pub fn edt_2d_squared_groups(
    grids: &[BinaryGrid<'_>],
    cancel: &AtomicBool,
) -> Result<Vec<Vec<u32>>, ComputeError> {
    check_cancel(cancel)?;
    for g in grids {
        if g.cols > MAX_EDT_DIM || g.rows > MAX_EDT_DIM {
            return Err(ComputeError::InvalidInput(
                "EDT grid dimension exceeds limit",
            ));
        }
        let expected = g
            .rows
            .checked_mul(g.cols.div_ceil(64))
            .ok_or(ComputeError::InvalidInput("EDT grid size overflows"))?;
        if g.words.len() != expected {
            return Err(ComputeError::InvalidInput(
                "EDT word length differs from grid shape",
            ));
        }
    }
    runtime::execute_edt_2d_squared(grids, cancel)
}

/// Closed-cell disk dilation (`erode = false`) or erosion (`erode = true`) of
/// each packed binary grid using exact integer 2D EDT. Matches
/// `max(0, |dc| - 1)^2 + max(0, |dr| - 1)^2 <= r2_max` bit-identically across
/// CPU and GPU backends.
pub fn morph_closed_disk_groups(
    grids: &[MorphGrid<'_>],
    erode: bool,
    cancel: &AtomicBool,
) -> Result<Vec<Vec<u64>>, ComputeError> {
    check_cancel(cancel)?;
    for g in grids {
        if g.cols > MAX_EDT_DIM || g.rows > MAX_EDT_DIM {
            return Err(ComputeError::InvalidInput(
                "morphology grid dimension exceeds limit",
            ));
        }
        let expected = g
            .rows
            .checked_mul(g.cols.div_ceil(64))
            .ok_or(ComputeError::InvalidInput("morphology grid size overflows"))?;
        if g.words.len() != expected {
            return Err(ComputeError::InvalidInput(
                "morphology word length differs from grid shape",
            ));
        }
    }
    runtime::execute_morph_closed_disk(grids, erode, cancel)
}

/// Device-resident support down-pass chunk: dilates `raw_occ_words` on the
/// compute device via exact 2D integer EDT and immediately carries every
/// channel top-down across `layers` layers, returning `active_out` packed as
/// `[channel][layer][row * words_per_row + word]` (`u64` words). The outgoing
/// carry for channel `c` is layer `0` (`active_out[c * layers + 0]`).
pub fn support_down_sweep_chunk(
    chunk: &DownSweepChunk<'_>,
    cancel: &AtomicBool,
) -> Result<Vec<u64>, ComputeError> {
    check_cancel(cancel)?;
    if chunk.cols == 0
        || chunk.rows == 0
        || chunk.cols > MAX_EDT_DIM
        || chunk.rows > MAX_EDT_DIM
        || chunk.layers == 0
        || chunk.channels == 0
    {
        return Err(ComputeError::InvalidInput("invalid down-sweep chunk shape"));
    }
    let wpl = chunk
        .rows
        .checked_mul(chunk.cols.div_ceil(64))
        .ok_or(ComputeError::InvalidInput(
            "down-sweep layer size overflows",
        ))?;
    let expected_occ = chunk
        .raw_occ_count
        .checked_mul(wpl)
        .ok_or(ComputeError::InvalidInput("down-sweep occupancy overflows"))?;
    if chunk.raw_occ_words.len() != expected_occ
        || !chunk.material_words.len().is_multiple_of(wpl)
        || !chunk.seed_words.len().is_multiple_of(wpl)
        || !chunk.void_words.len().is_multiple_of(wpl)
        || chunk.carry_in_words.len() != chunk.channels.saturating_mul(wpl)
        || chunk.fresh_slots.len() != chunk.layers
        || chunk.near_slots.len() != chunk.layers
        || chunk.mat_slots.len() != chunk.layers
        || chunk.seed_slots.len() != chunk.channels.saturating_mul(chunk.layers)
        || chunk.void_slots.len() != chunk.channels.saturating_mul(chunk.layers)
    {
        return Err(ComputeError::InvalidInput(
            "down-sweep chunk buffer length mismatch",
        ));
    }
    let mat_count = (chunk.material_words.len() / wpl) as u32;
    let seed_count = (chunk.seed_words.len() / wpl) as u32;
    let void_count = (chunk.void_words.len() / wpl) as u32;
    let occ_count = chunk.raw_occ_count as u32;
    let valid = |slots: &[u32], limit: u32| slots.iter().all(|&s| s == u32::MAX || s < limit);
    if !valid(chunk.fresh_slots, occ_count)
        || !valid(chunk.near_slots, occ_count)
        || !valid(chunk.mat_slots, mat_count)
        || !valid(chunk.seed_slots, seed_count)
        || !valid(chunk.void_slots, void_count)
    {
        return Err(ComputeError::InvalidInput(
            "down-sweep slot index out of bounds",
        ));
    }
    runtime::execute_down_sweep_chunk(chunk, cancel)
}

/// The exact capsule-row answer computed on the host, for reference checks.
pub fn capsule_rows_reference(capsule: [i64; 5], row: u32, cell: i64, columns: i64) -> [i32; 2] {
    let [ax, ay, bx, by, radius] = capsule;
    let r2 = radius * radius;
    let gap = |value: i64, low: i64, high: i64| (low - value).max(value - high).max(0);
    let within = |px: i64, py: i64| {
        let (dx, dy, wx, wy) = (bx - ax, by - ay, px - ax, py - ay);
        let along = wx * dx + wy * dy;
        let length2 = dx * dx + dy * dy;
        if along <= 0 {
            wx * wx + wy * wy <= r2
        } else if along >= length2 {
            (px - bx).pow(2) + (py - by).pow(2) <= r2
        } else {
            let cross = dx * wy - dy * wx;
            cross * cross <= r2 * length2
        }
    };
    let y0 = i64::from(row) * cell;
    let y1 = y0 + cell;
    let meets = |column: i64| {
        let (x0, x1) = (column * cell, column * cell + cell);
        if gap(ax, x0, x1).pow(2) + gap(ay, y0, y1).pow(2) <= r2
            || gap(bx, x0, x1).pow(2) + gap(by, y0, y1).pow(2) <= r2
        {
            return true;
        }
        if ax.max(bx) >= x0 && ax.min(bx) <= x1 && ay.max(by) >= y0 && ay.min(by) <= y1 {
            let (dx, dy) = (bx - ax, by - ay);
            let sides = [(x0, y0), (x1, y0), (x0, y1), (x1, y1)]
                .map(|(x, y)| dx * (y - ay) - dy * (x - ax));
            if !(sides.iter().all(|s| *s > 0) || sides.iter().all(|s| *s < 0)) {
                return true;
            }
        }
        within(x0, y0) || within(x1, y0) || within(x0, y1) || within(x1, y1)
    };
    // A column outside the capsule's bounding box, widened by two cells,
    // cannot meet it; the scan covers every other column.
    let first = ((ax.min(bx) - radius).div_euclid(cell) - 2).max(0);
    let last = ((ax.max(bx) + radius).div_euclid(cell) + 2).min(columns - 1);
    let hits: Vec<i64> = (first..=last).filter(|&column| meets(column)).collect();
    match (hits.first(), hits.last()) {
        (Some(&first), Some(&last)) => [first as i32, last as i32],
        _ => [-1, -2],
    }
}

/// Exact `1 nm` integer scanline crossings for a single `(edges, row_ys)` group.
///
/// Each edge is `[ax, ay, bx, by]` in `1 nm` ticks within
/// `[-MAX_SCANLINE_COORD_NM, MAX_SCANLINE_COORD_NM]`. Crossing test uses the
/// half-open vertical rule `(ay <= q && q < by) || (by <= q && q < ay)` and
/// returns compact CSR `x_nm` rounded half-to-even using portable pure-`u32`
/// 2-limb arithmetic (bit-identical across CPU and Vulkan backends).
pub fn scanline_crossings_nm(
    edges: &[[i32; 4]],
    row_ys: &[i32],
    cancel: &AtomicBool,
) -> Result<ScanlineCrossings, ComputeError> {
    let mut results = scanline_crossings_nm_groups(&[(edges, row_ys)], cancel)?;
    match (results.pop(), results.is_empty()) {
        (Some(crossings), true) => Ok(crossings),
        _ => Err(ComputeError::Execution(
            "scanline round returned the wrong group count".into(),
        )),
    }
}

/// Grouped `scanline_crossings_nm` executing many independent `(edges, row_ys)`
/// groups in shared two-pass CubeCL launches.
pub fn scanline_crossings_nm_groups(
    groups: &[(&[[i32; 4]], &[i32])],
    cancel: &AtomicBool,
) -> Result<Vec<ScanlineCrossings>, ComputeError> {
    check_cancel(cancel)?;
    for &(edges, row_ys) in groups {
        validate_scanline_coords(edges.iter().flatten().chain(row_ys.iter()), cancel)?;
    }
    runtime::execute_scanline_crossings_nm(groups, cancel)
}

/// Exact `1 nm` integer winding numbers for a single `(edges, queries)` group.
///
/// Uses exact portable pure-`u32` 2-limb cross products with the half-open
/// vertical crossing rule (bit-identical across CPU and Vulkan backends).
pub fn winding_numbers_nm(
    edges: &[[i32; 4]],
    queries: &[[i32; 2]],
    cancel: &AtomicBool,
) -> Result<Vec<i32>, ComputeError> {
    let mut results = winding_numbers_nm_groups(&[(edges, queries)], cancel)?;
    match (results.pop(), results.is_empty()) {
        (Some(windings), true) => Ok(windings),
        _ => Err(ComputeError::Execution(
            "winding round returned the wrong group count".into(),
        )),
    }
}

/// One `(edges, queries)` group for [`winding_numbers_nm_groups`].
pub type WindingGroup<'a> = (&'a [[i32; 4]], &'a [[i32; 2]]);

/// Grouped `winding_numbers_nm` executing many independent `(edges, queries)`
/// groups in shared CubeCL launches.
pub fn winding_numbers_nm_groups(
    groups: &[WindingGroup<'_>],
    cancel: &AtomicBool,
) -> Result<Vec<Vec<i32>>, ComputeError> {
    check_cancel(cancel)?;
    for &(edges, queries) in groups {
        validate_scanline_coords(
            edges.iter().flatten().chain(queries.iter().flatten()),
            cancel,
        )?;
    }
    runtime::execute_winding_numbers_nm(groups, cancel)
}

fn validate_scanline_coords<'value>(
    values: impl Iterator<Item = &'value i32>,
    cancel: &AtomicBool,
) -> Result<(), ComputeError> {
    for (index, &value) in values.enumerate() {
        if index % 1_024 == 0 {
            check_cancel(cancel)?;
        }
        if !(-MAX_SCANLINE_COORD_NM..=MAX_SCANLINE_COORD_NM).contains(&value) {
            return Err(ComputeError::InvalidInput(
                "integer scanline/winding coordinate outside [-2^30, 2^30]",
            ));
        }
    }
    check_cancel(cancel)
}

fn validate_finite<'value>(
    values: impl Iterator<Item = &'value f64>,
    cancel: &AtomicBool,
) -> Result<(), ComputeError> {
    for (index, value) in values.enumerate() {
        if index % 1_024 == 0 {
            check_cancel(cancel)?;
        }
        if !value.is_finite() {
            return Err(ComputeError::InvalidInput("all coordinates must be finite"));
        }
    }
    check_cancel(cancel)
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), ComputeError> {
    if cancel.load(Ordering::Relaxed) {
        Err(ComputeError::Cancelled)
    } else {
        Ok(())
    }
}

fn zeroed_words(length: usize) -> Result<Vec<u32>, ComputeError> {
    let mut words = Vec::new();
    words
        .try_reserve_exact(length)
        .map_err(|_| ComputeError::Allocation)?;
    words.resize(length, 0);
    Ok(words)
}

/// Finite IEEE-754 order as two unsigned keys; both zero signs have the same key.
fn ordered_key(value: f64) -> [u32; 2] {
    let bits = if value == 0.0 { 0 } else { value.to_bits() };
    let ordered = if bits & (1_u64 << 63) != 0 {
        !bits
    } else {
        bits ^ (1_u64 << 63)
    };
    [
        u32::try_from(ordered >> 32).expect("high half fits u32"),
        u32::try_from(ordered & u64::from(u32::MAX)).expect("low half fits u32"),
    ]
}

#[cfg(test)]
mod tests;
