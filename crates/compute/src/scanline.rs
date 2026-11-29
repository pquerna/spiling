// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Exact `1 nm` integer-native CubeCL scanline crossing and winding-number
//! operators.
//!
//! Every arithmetic operation uses portable 32-bit unsigned/signed primitives
//! (`u32_mul_wide` and 32-step restoring `u64_div_u32_round_even`) with zero
//! emulated 64-bit GPU division or floating-point rounding, guaranteeing
//! bit-identical results across CPU LLVM and Vulkan SPIR-V backends.

use cubecl::prelude::*;

use crate::{ComputeError, kernels::launch_shape};

/// Maximum absolute coordinate (in `1 nm` ticks) admitted by integer scanline
/// and winding kernels (`±1,073.74` m). Guarantees `|dx|, |dy| <= 2^31 - 2`
/// so all differences fit in `i32`/`u32` without signed overflow.
pub const MAX_SCANLINE_COORD_NM: i32 = 1 << 30;

/// Compact CSR result of exact `1 nm` integer scanline crossings.
///
/// Row `r` owns `x_nm[row_offsets[r]..row_offsets[r + 1]]` in edge order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanlineCrossings {
    pub row_offsets: Vec<u32>,
    pub x_nm: Vec<i32>,
}

impl ScanlineCrossings {
    pub fn empty(rows: usize) -> Result<Self, ComputeError> {
        let len = rows
            .checked_add(1)
            .ok_or(ComputeError::InvalidInput("scanline row count overflows"))?;
        let mut row_offsets = Vec::new();
        row_offsets
            .try_reserve_exact(len)
            .map_err(|_| ComputeError::Allocation)?;
        row_offsets.resize(len, 0);
        Ok(Self {
            row_offsets,
            x_nm: Vec::new(),
        })
    }

    pub fn rows(&self) -> usize {
        self.row_offsets.len().saturating_sub(1)
    }

    pub fn row(&self, row: usize) -> Option<&[i32]> {
        let start = *self.row_offsets.get(row)? as usize;
        let end = *self.row_offsets.get(row + 1)? as usize;
        self.x_nm.get(start..end)
    }

    pub fn total_crossings(&self) -> usize {
        self.x_nm.len()
    }

    pub fn allocated_bytes(&self) -> usize {
        self.row_offsets.capacity() * std::mem::size_of::<u32>()
            + self.x_nm.capacity() * std::mem::size_of::<i32>()
    }
}

/// Binary search for the last group whose prefix start is `<= position`.
#[cube]
fn group_of(starts: &[u32], group_count: u32, position: u32) -> u32 {
    let mut first = u32::new(0);
    let mut last = group_count - 1;
    while first < last {
        let middle = (first + last).div_ceil(2);
        if starts[middle as usize] <= position {
            first = middle;
        } else {
            last = middle - 1;
        }
    }
    first
}

/// Exact widening 32×32 → 64-bit unsigned product `(hi, lo)` using pure 32-bit
/// operations so every backend produces identical bits without `u64` ops.
#[cube]
fn u32_mul_wide(a: u32, b: u32) -> (u32, u32) {
    let a0 = a & 0xFFFFu32;
    let a1 = a >> 16u32;
    let b0 = b & 0xFFFFu32;
    let b1 = b >> 16u32;

    let p00 = a0 * b0;
    let p01 = a0 * b1;
    let p10 = a1 * b0;
    let p11 = a1 * b1;

    let mid = (p00 >> 16u32) + (p01 & 0xFFFFu32) + (p10 & 0xFFFFu32);
    let lo = (p00 & 0xFFFFu32) | ((mid & 0xFFFFu32) << 16u32);
    let hi = p11 + (p01 >> 16u32) + (p10 >> 16u32) + (mid >> 16u32);
    (hi, lo)
}

/// Exact 64÷32 restoring binary division for `0 <= hi < d <= 2^31 - 1`,
/// returning `round_half_to_even((hi * 2^32 + lo) / d)`.
#[cube]
fn u64_div_u32_round_even(hi: u32, lo: u32, d: u32) -> u32 {
    let mut rem = hi;
    let mut quot = u32::new(0);
    let mut lo_shift = lo;
    for _ in 0..32u32 {
        let msb = rem >> 31u32;
        rem = (rem << 1u32) | (lo_shift >> 31u32);
        lo_shift <<= 1u32;
        quot <<= 1u32;
        if msb != 0u32 || rem >= d {
            rem -= d;
            quot |= 1u32;
        }
    }
    let half_rem = d - rem;
    if rem > half_rem || (rem == half_rem && (quot & 1u32) != 0u32) {
        quot += 1u32;
    }
    quot
}

/// Exact `1 nm` integer scanline intersection `round_half_to_even(ax + (row_y - ay) * (bx - ax) / (by - ay))`.
///
/// Precondition: `(ay <= row_y && row_y < by) || (by <= row_y && row_y < ay)` and all
/// coordinates satisfy `|v| <= MAX_SCANLINE_COORD_NM`.
#[cube]
fn interp_x_nm(ax: i32, ay: i32, bx: i32, by: i32, row_y: i32) -> i32 {
    let mut sx = ax;
    let mut sy = ay;
    let mut ex = bx;
    let mut ey = by;
    if ay > by {
        sx = bx;
        sy = by;
        ex = ax;
        ey = ay;
    }
    let dy = (ey - sy) as u32;
    let t = (row_y - sy) as u32;
    let dx_neg = ex < sx;
    let abs_dx = if dx_neg {
        (sx - ex) as u32
    } else {
        (ex - sx) as u32
    };
    let (hi, lo) = u32_mul_wide(t, abs_dx);
    let step = u64_div_u32_round_even(hi, lo, dy) as i32;
    if dx_neg { sx - step } else { sx + step }
}

/// Exact test for whether `(qx, qy)` lies strictly to the left of directed
/// upward edge `(ax, ay) -> (bx, by)` (`ay <= qy < by`), i.e.,
/// `(bx - ax) * (qy - ay) > (by - ay) * (qx - ax)` using pure `u32` 2-limb math.
#[cube]
fn is_strictly_left(ax: i32, ay: i32, bx: i32, by: i32, qx: i32, qy: i32) -> bool {
    let dx = bx - ax;
    let dy = (by - ay) as u32;
    let tx = qx - ax;
    let ty = (qy - ay) as u32;
    let dx_neg = dx < 0i32;
    let tx_neg = tx < 0i32;

    if !dx_neg && tx_neg {
        true
    } else if dx_neg && !tx_neg {
        false
    } else {
        let abs_dx = if dx_neg { -dx } else { dx } as u32;
        let abs_tx = if tx_neg { -tx } else { tx } as u32;
        let (hi1, lo1) = u32_mul_wide(abs_dx, ty);
        let (hi2, lo2) = u32_mul_wide(dy, abs_tx);
        if !dx_neg {
            hi1 > hi2 || (hi1 == hi2 && lo1 > lo2)
        } else {
            hi1 < hi2 || (hi1 == hi2 && lo1 < lo2)
        }
    }
}

/// Pass 1: count half-open edge crossings for every row across all groups.
#[cube(launch)]
fn scanline_count_grouped(
    edges: &[i32],
    row_ys: &[i32],
    row_starts: &[u32],
    edge_meta: &[u32],
    counts: &mut [u32],
    group_count: u32,
    total_rows: u32,
) {
    let total = total_rows as usize;
    for pos in range_stepped(ABSOLUTE_POS, total, CUBE_DIM as usize * CUBE_COUNT) {
        let g = group_of(row_starts, group_count, pos as u32) as usize;
        let e_start = edge_meta[g * 2] as usize;
        let e_count = edge_meta[g * 2 + 1] as usize;
        let qy = row_ys[pos];
        let mut count = u32::new(0);
        for i in 0..e_count {
            let base = (e_start + i) * 4;
            let ay = edges[base + 1];
            let by = edges[base + 3];
            if (ay <= qy && qy < by) || (by <= qy && qy < ay) {
                count += 1u32;
            }
        }
        counts[pos] = count;
    }
}

/// Pass 2: emit exact `1 nm` integer crossing X coordinates into compact CSR output.
#[cube(launch)]
fn scanline_emit_grouped(
    edges: &[i32],
    row_ys: &[i32],
    row_starts: &[u32],
    edge_meta: &[u32],
    row_offsets: &[u32],
    out_x: &mut [i32],
    group_count: u32,
    total_rows: u32,
) {
    let total = total_rows as usize;
    for pos in range_stepped(ABSOLUTE_POS, total, CUBE_DIM as usize * CUBE_COUNT) {
        let out_pos = row_offsets[pos] as usize;
        let out_end = row_offsets[pos + 1] as usize;
        if out_pos < out_end {
            let g = group_of(row_starts, group_count, pos as u32) as usize;
            let e_start = edge_meta[g * 2] as usize;
            let e_count = edge_meta[g * 2 + 1] as usize;
            let qy = row_ys[pos];
            let mut cursor = out_pos;
            for i in 0..e_count {
                let base = (e_start + i) * 4;
                let ay = edges[base + 1];
                let by = edges[base + 3];
                if (ay <= qy && qy < by) || (by <= qy && qy < ay) {
                    let ax = edges[base];
                    let bx = edges[base + 2];
                    out_x[cursor] = interp_x_nm(ax, ay, bx, by, qy);
                    cursor += 1;
                }
            }
        }
    }
}

/// Exact integer winding numbers for every `(qx, qy)` query across all groups.
#[cube(launch)]
fn winding_grouped(
    edges: &[i32],
    queries: &[i32],
    query_starts: &[u32],
    edge_meta: &[u32],
    out_winding: &mut [i32],
    group_count: u32,
    total_queries: u32,
) {
    let total = total_queries as usize;
    for pos in range_stepped(ABSOLUTE_POS, total, CUBE_DIM as usize * CUBE_COUNT) {
        let g = group_of(query_starts, group_count, pos as u32) as usize;
        let e_start = edge_meta[g * 2] as usize;
        let e_count = edge_meta[g * 2 + 1] as usize;
        let qx = queries[pos * 2];
        let qy = queries[pos * 2 + 1];
        let mut winding = i32::new(0);
        for i in 0..e_count {
            let base = (e_start + i) * 4;
            let ax = edges[base];
            let ay = edges[base + 1];
            let bx = edges[base + 2];
            let by = edges[base + 3];
            if ay <= qy && qy < by {
                if is_strictly_left(ax, ay, bx, by, qx, qy) {
                    winding += 1i32;
                }
            } else if by <= qy && qy < ay && is_strictly_left(bx, by, ax, ay, qx, qy) {
                winding -= 1i32;
            }
        }
        out_winding[pos] = winding;
    }
}

pub(crate) fn scanline_crossings_dispatch(
    client: &Client,
    cpu: bool,
    edges: &[i32],
    row_ys: &[i32],
    row_starts: &[u32],
    edge_meta: &[u32],
) -> Result<(Vec<u32>, Vec<i32>), ComputeError> {
    let group_count = row_starts
        .len()
        .checked_sub(1)
        .ok_or(ComputeError::InvalidInput("scanline row_starts empty"))?;
    let total_rows = row_ys.len();
    if group_count == 0 || total_rows == 0 || edges.is_empty() {
        return Ok((vec![0; total_rows + 1], Vec::new()));
    }
    if edge_meta.len() != group_count * 2 || !edges.len().is_multiple_of(4) {
        return Err(ComputeError::InvalidInput("scanline buffer shape mismatch"));
    }

    let edges_handle = client.create_from_slice(i32::as_bytes(edges));
    let row_ys_handle = client.create_from_slice(i32::as_bytes(row_ys));
    let row_starts_handle = client.create_from_slice(u32::as_bytes(row_starts));
    let edge_meta_handle = client.create_from_slice(u32::as_bytes(edge_meta));
    let counts_handle = client.empty(total_rows * std::mem::size_of::<u32>());

    let (cubes, units) = launch_shape(client, cpu, total_rows);
    unsafe {
        scanline_count_grouped::launch(
            client,
            cubes.clone(),
            units,
            BufferArg::from_raw_parts(edges_handle.clone(), edges.len()),
            BufferArg::from_raw_parts(row_ys_handle.clone(), row_ys.len()),
            BufferArg::from_raw_parts(row_starts_handle.clone(), row_starts.len()),
            BufferArg::from_raw_parts(edge_meta_handle.clone(), edge_meta.len()),
            BufferArg::from_raw_parts(counts_handle.clone(), total_rows),
            group_count as u32,
            total_rows as u32,
        );
    }

    let count_bytes = client
        .read_one(counts_handle)
        .map_err(|error| ComputeError::Execution(crate::runtime::bounded_message(error)))?;
    if count_bytes.len() != total_rows * std::mem::size_of::<u32>() {
        return Err(ComputeError::Execution(
            "scanline count readback length differs from dispatch".into(),
        ));
    }

    let mut row_offsets = Vec::new();
    row_offsets
        .try_reserve_exact(total_rows + 1)
        .map_err(|_| ComputeError::Allocation)?;
    row_offsets.push(0u32);
    let mut total_hits = 0u32;
    for chunk in count_bytes.as_chunks::<4>().0 {
        let count = u32::from_ne_bytes(*chunk);
        total_hits = total_hits
            .checked_add(count)
            .ok_or(ComputeError::InvalidInput(
                "scanline crossing count overflows u32",
            ))?;
        row_offsets.push(total_hits);
    }

    if total_hits == 0 {
        return Ok((row_offsets, Vec::new()));
    }

    let total_hits_usize = total_hits as usize;
    let offsets_handle = client.create_from_slice(u32::as_bytes(&row_offsets));
    let out_x_handle = client.empty(total_hits_usize * std::mem::size_of::<i32>());
    unsafe {
        scanline_emit_grouped::launch(
            client,
            cubes,
            units,
            BufferArg::from_raw_parts(edges_handle, edges.len()),
            BufferArg::from_raw_parts(row_ys_handle, row_ys.len()),
            BufferArg::from_raw_parts(row_starts_handle, row_starts.len()),
            BufferArg::from_raw_parts(edge_meta_handle, edge_meta.len()),
            BufferArg::from_raw_parts(offsets_handle, row_offsets.len()),
            BufferArg::from_raw_parts(out_x_handle.clone(), total_hits_usize),
            group_count as u32,
            total_rows as u32,
        );
    }

    let x_bytes = client
        .read_one(out_x_handle)
        .map_err(|error| ComputeError::Execution(crate::runtime::bounded_message(error)))?;
    if x_bytes.len() != total_hits_usize * std::mem::size_of::<i32>() {
        return Err(ComputeError::Execution(
            "scanline crossing readback length differs from dispatch".into(),
        ));
    }
    let mut out_x = Vec::new();
    out_x
        .try_reserve_exact(total_hits_usize)
        .map_err(|_| ComputeError::Allocation)?;
    out_x.extend(
        x_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| i32::from_ne_bytes(*chunk)),
    );
    Ok((row_offsets, out_x))
}

pub(crate) fn winding_numbers_dispatch(
    client: &Client,
    cpu: bool,
    edges: &[i32],
    queries: &[i32],
    query_starts: &[u32],
    edge_meta: &[u32],
) -> Result<Vec<i32>, ComputeError> {
    let group_count = query_starts
        .len()
        .checked_sub(1)
        .ok_or(ComputeError::InvalidInput("winding query_starts empty"))?;
    let total_queries = queries.len() / 2;
    if group_count == 0 || total_queries == 0 || edges.is_empty() {
        return Ok(vec![0; total_queries]);
    }
    if edge_meta.len() != group_count * 2
        || !edges.len().is_multiple_of(4)
        || !queries.len().is_multiple_of(2)
    {
        return Err(ComputeError::InvalidInput("winding buffer shape mismatch"));
    }

    let edges_handle = client.create_from_slice(i32::as_bytes(edges));
    let queries_handle = client.create_from_slice(i32::as_bytes(queries));
    let query_starts_handle = client.create_from_slice(u32::as_bytes(query_starts));
    let edge_meta_handle = client.create_from_slice(u32::as_bytes(edge_meta));
    let out_handle = client.empty(total_queries * std::mem::size_of::<i32>());

    let (cubes, units) = launch_shape(client, cpu, total_queries);
    unsafe {
        winding_grouped::launch(
            client,
            cubes,
            units,
            BufferArg::from_raw_parts(edges_handle, edges.len()),
            BufferArg::from_raw_parts(queries_handle, queries.len()),
            BufferArg::from_raw_parts(query_starts_handle, query_starts.len()),
            BufferArg::from_raw_parts(edge_meta_handle, edge_meta.len()),
            BufferArg::from_raw_parts(out_handle.clone(), total_queries),
            group_count as u32,
            total_queries as u32,
        );
    }

    let bytes = client
        .read_one(out_handle)
        .map_err(|error| ComputeError::Execution(crate::runtime::bounded_message(error)))?;
    if bytes.len() != total_queries * std::mem::size_of::<i32>() {
        return Err(ComputeError::Execution(
            "winding readback length differs from dispatch".into(),
        ));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(total_queries)
        .map_err(|_| ComputeError::Allocation)?;
    out.extend(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| i32::from_ne_bytes(*chunk)),
    );
    Ok(out)
}
