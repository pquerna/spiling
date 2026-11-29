// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Exact integer 2D separable Euclidean distance transform (Meijster 2000),
//! bit-parallel 32-cell-per-word closed-cell disk morphology, and
//! device-resident Z-column support sweep kernels. Every operation uses exact
//! 32-bit integer arithmetic, so CPU and Vulkan GPU backends produce
//! bit-identical results without emulated 64-bit integer division.

use cubecl::prelude::*;

use crate::{ComputeError, kernels::launch_shape};

/// Maximum grid dimension (columns or rows) supported by the exact integer EDT.
/// Keeps `q^2 - p^2 + gq - gp` inside `[-536_870_912, +536_870_912]` (fits
/// signed `i32` with 4x headroom) and `dx^2 + dy^2 < EDT_INF_SQ`.
pub const MAX_EDT_DIM: usize = 16_384;

/// Sentinel squared distance for unreachable cells during the two-pass EDT.
const EDT_INF_SQ: i64 = 0x3FFF_FFFF;

/// Maximum structuring-disk horizontal extent handled directly by the
/// zero-scratch 32-cell-per-word bit-parallel morphology kernel.
const MAX_WORD_EXTENT: u32 = 31;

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

/// Exact mathematical floor division `floor(num / den)` for `den > 0`, using
/// native 32-bit integer instructions (no software-emulated `i64` division).
#[cube]
fn floor_div_i32(num: i32, den: i32) -> i32 {
    let q = num / den;
    let r = num - q * den;
    if r < 0i32 { q - 1i32 } else { q }
}

/// Mask of valid columns in `u32` word `w` for a row of `cols` columns.
#[cube]
fn col_mask(w: usize, cols: usize) -> u32 {
    let start = w * 32;
    if start >= cols {
        u32::new(0)
    } else {
        let rem = cols - start;
        if rem >= 32 {
            u32::MAX
        } else {
            (1u32 << rem as u32) - 1u32
        }
    }
}

/// Load word `(r, w)` of a group's bitmask. For `erode == false`, out-of-bounds
/// cells are `0`. For `erode == true`, returns the complement (`!bits`), with
/// out-of-bounds cells set to `1` so De Morgan's law `erode(S) = !dilate(!S)`
/// holds identically at every border.
#[cube]
fn load_morph_word(
    bits: &[u32],
    base: usize,
    r: i32,
    w: i32,
    rows: i32,
    u32_wpr: i32,
    cols: usize,
    #[comptime] erode: bool,
) -> u32 {
    if r < 0i32 || r >= rows || w < 0i32 || w >= u32_wpr {
        if erode { !u32::new(0) } else { u32::new(0) }
    } else {
        let raw = bits[base + r as usize * u32_wpr as usize + w as usize];
        let cm = col_mask(w as usize, cols);
        if erode { (!raw) | (!cm) } else { raw & cm }
    }
}

/// Exact horizontal dilation of 32-bit word `mid` by `±extent` bits
/// (`0 <= extent <= 31`) pulling neighbors from `left` and `right` in
/// `O(log2(extent))` native `u32` shift/OR steps.
#[cube]
fn h_dilate_word(left: u32, mid: u32, right: u32, extent: u32) -> u32 {
    if extent == 0u32 {
        mid
    } else {
        let mut ml = left;
        let mut mm = mid;
        let mut cov = u32::new(0);
        let mut step = u32::new(1);
        while cov < extent {
            let s = step.min(extent - cov);
            let inv = 32u32 - s;
            let new_mm = mm | (mm << s) | (ml >> inv);
            let new_ml = ml | (ml << s);
            mm = new_mm;
            ml = new_ml;
            cov += s;
            step <<= 1u32;
        }
        let mut dr = right;
        let mut dm = mid;
        let mut cov2 = u32::new(0);
        let mut step2 = u32::new(1);
        while cov2 < extent {
            let s = step2.min(extent - cov2);
            let inv = 32u32 - s;
            let new_dm = dm | (dm >> s) | (dr << inv);
            let new_dr = dr | (dr >> s);
            dm = new_dm;
            dr = new_dr;
            cov2 += s;
            step2 <<= 1u32;
        }
        mm | dm
    }
}

/// Zero-scratch, bit-parallel 32-cell-per-thread closed-cell disk morphology.
///
/// `meta` holds 7 `u32`s per group:
/// `[in_base, out_base, cols, rows, u32_wpr, reach_base, reach_len]`.
/// `word_starts` holds `group_count + 1` prefix sums of `rows * u32_wpr`.
/// Every thread computes one output `u32` word (32 cells) in pure `u32` bitwise
/// arithmetic with coalesced memory reads.
#[cube(launch)]
fn morph_disk_word(
    in_bits: &[u32],
    meta: &[u32],
    reach_table: &[u32],
    word_starts: &[u32],
    out_bits: &mut [u32],
    group_count: u32,
    total_words: u32,
    #[comptime] erode: bool,
) {
    for position in range_stepped(
        ABSOLUTE_POS,
        total_words as usize,
        CUBE_DIM as usize * CUBE_COUNT,
    ) {
        let g = group_of(word_starts, group_count, position as u32) as usize;
        let local = (position as u32 - word_starts[g]) as usize;
        let m = g * 7;
        let in_base = meta[m] as usize;
        let out_base = meta[m + 1] as usize;
        let cols = meta[m + 2] as usize;
        let rows = meta[m + 3] as usize;
        let u32_wpr = meta[m + 4] as usize;
        let reach_base = meta[m + 5] as usize;
        let reach_len = meta[m + 6] as usize;

        let r = local / u32_wpr;
        let w = local % u32_wpr;
        let ri = r as i32;
        let wi = w as i32;
        let rows_i = rows as i32;
        let wpr_i = u32_wpr as i32;

        let mut acc = u32::new(0);
        for k in 0..reach_len {
            let ext = reach_table[reach_base + k];
            let ki = k as i32;
            let r_lo = ri - ki;
            let l0 = load_morph_word(
                in_bits,
                in_base,
                r_lo,
                wi - 1i32,
                rows_i,
                wpr_i,
                cols,
                erode,
            );
            let m0 = load_morph_word(in_bits, in_base, r_lo, wi, rows_i, wpr_i, cols, erode);
            let r0 = load_morph_word(
                in_bits,
                in_base,
                r_lo,
                wi + 1i32,
                rows_i,
                wpr_i,
                cols,
                erode,
            );
            acc |= h_dilate_word(l0, m0, r0, ext);
            if k > 0 {
                let r_hi = ri + ki;
                let l1 = load_morph_word(
                    in_bits,
                    in_base,
                    r_hi,
                    wi - 1i32,
                    rows_i,
                    wpr_i,
                    cols,
                    erode,
                );
                let m1 = load_morph_word(in_bits, in_base, r_hi, wi, rows_i, wpr_i, cols, erode);
                let r1 = load_morph_word(
                    in_bits,
                    in_base,
                    r_hi,
                    wi + 1i32,
                    rows_i,
                    wpr_i,
                    cols,
                    erode,
                );
                acc |= h_dilate_word(l1, m1, r1, ext);
            }
        }
        let cm = col_mask(w, cols);
        out_bits[out_base + local] = if erode { (!acc) & cm } else { acc & cm };
    }
}

/// Bit at `(c, r)` in a group's packed 32-bit-word grid, returning `0` outside.
#[cube]
fn bit_at(bits: &[u32], base: usize, u32_wpr: usize, cols: i32, rows: i32, c: i32, r: i32) -> u32 {
    if c < 0i32 || r < 0i32 || c >= cols || r >= rows {
        u32::new(0)
    } else {
        let cu = c as usize;
        let ru = r as usize;
        (bits[base + ru * u32_wpr + (cu / 32)] >> (cu as u32 % 32)) & 1u32
    }
}

/// Whether cell `(c, r)` is a zero-distance seed under `mode`:
/// - `mode == 0`: exact foreground (`bit == 1`), for ordinary 2D EDT.
/// - `mode == 1`: closed-cell dilation (any 3x3 neighbor has `bit == 1`, outside = 0).
/// - `mode == 2`: closed-cell erosion (any 3x3 neighbor has `bit == 0`, outside = 0).
#[cube]
fn is_seed(
    bits: &[u32],
    base: usize,
    u32_wpr: usize,
    cols: i32,
    rows: i32,
    c: i32,
    r: i32,
    #[comptime] mode: u32,
) -> bool {
    if mode == 0 {
        bit_at(bits, base, u32_wpr, cols, rows, c, r) != 0u32
    } else if mode == 1 {
        let mut hit = false;
        #[unroll]
        for dr in 0..3i32 {
            #[unroll]
            for dc in 0..3i32 {
                if bit_at(
                    bits,
                    base,
                    u32_wpr,
                    cols,
                    rows,
                    c + dc - 1i32,
                    r + dr - 1i32,
                ) != 0u32
                {
                    hit = true;
                }
            }
        }
        hit
    } else {
        let mut hit = false;
        #[unroll]
        for dr in 0..3i32 {
            #[unroll]
            for dc in 0..3i32 {
                if bit_at(
                    bits,
                    base,
                    u32_wpr,
                    cols,
                    rows,
                    c + dc - 1i32,
                    r + dr - 1i32,
                ) == 0u32
                {
                    hit = true;
                }
            }
        }
        hit
    }
}

/// Pass 1 of separable 2D EDT: one work item per `(group, col)` scans top-down
/// and bottom-up to compute exact squared vertical distance `dy^2` (or
/// `EDT_INF_SQ` if the column contains no seed).
#[cube(launch)]
fn edt_vertical(
    bits: &[u32],
    meta: &[u32],
    col_starts: &[u32],
    col_dist: &mut [u32],
    group_count: u32,
    total_cols: u32,
    #[comptime] mode: u32,
) {
    let inf = u32::new(EDT_INF_SQ);
    for position in range_stepped(
        ABSOLUTE_POS,
        total_cols as usize,
        CUBE_DIM as usize * CUBE_COUNT,
    ) {
        let g = group_of(col_starts, group_count, position as u32) as usize;
        let c = (position as u32 - col_starts[g]) as usize;
        let m = g * 6;
        let bits_base = meta[m] as usize;
        let cell_base = meta[m + 1] as usize;
        let cols = meta[m + 2] as usize;
        let rows = meta[m + 3] as usize;
        let u32_wpr = meta[m + 4] as usize;
        let cols_i = cols as i32;
        let rows_i = rows as i32;
        let ci = c as i32;

        let mut d = inf;
        for r in 0..rows {
            if is_seed(bits, bits_base, u32_wpr, cols_i, rows_i, ci, r as i32, mode) {
                d = u32::new(0);
            } else if d < inf {
                d += 1u32;
            }
            col_dist[cell_base + r * cols + c] = d;
        }
        let mut d_up = inf;
        for rev in 0..rows {
            let r = rows - 1 - rev;
            let idx = cell_base + r * cols + c;
            let cur = col_dist[idx];
            if cur == 0u32 {
                d_up = u32::new(0);
            } else if d_up < inf {
                d_up += 1u32;
            }
            let best = cur.min(d_up);
            col_dist[idx] = if best >= inf { inf } else { best * best };
        }
    }
}

/// Pass 2 (distance output): one work item per `(group, row)` computes the
/// exact Meijster 1D parabolic lower envelope in native 32-bit integers and
/// writes squared Euclidean distance (`u32::MAX` if no seed exists).
#[cube(launch)]
fn edt_horizontal_dist(
    col_dist: &[u32],
    meta: &[u32],
    row_starts: &[u32],
    scratch_v: &mut [i32],
    scratch_t: &mut [i32],
    out_dist2: &mut [u32],
    group_count: u32,
    total_rows: u32,
) {
    let inf = u32::new(EDT_INF_SQ);
    for position in range_stepped(
        ABSOLUTE_POS,
        total_rows as usize,
        CUBE_DIM as usize * CUBE_COUNT,
    ) {
        let g = group_of(row_starts, group_count, position as u32) as usize;
        let r = (position as u32 - row_starts[g]) as usize;
        let m = g * 6;
        let cell_base = meta[m + 1] as usize;
        let cols = meta[m + 2] as usize;
        let row_base = cell_base + r * cols;
        let cols_i = cols as i32;

        let mut count = 0usize;
        for u in 0..cols {
            let gq_u = col_dist[row_base + u];
            if gq_u < inf {
                let q = u as i32;
                let gq = gq_u as i32;
                while count > 0 {
                    let p = scratch_v[row_base + count - 1];
                    let gp = col_dist[row_base + p as usize] as i32;
                    let sep = floor_div_i32(q * q - p * p + gq - gp, 2i32 * (q - p)) + 1i32;
                    if sep <= scratch_t[row_base + count - 1] {
                        count -= 1;
                    } else {
                        break;
                    }
                }
                if count == 0 {
                    scratch_v[row_base] = q;
                    scratch_t[row_base] = 0i32;
                    count = 1;
                } else {
                    let p = scratch_v[row_base + count - 1];
                    let gp = col_dist[row_base + p as usize] as i32;
                    let sep = floor_div_i32(q * q - p * p + gq - gp, 2i32 * (q - p)) + 1i32;
                    if sep < cols_i {
                        scratch_v[row_base + count] = q;
                        scratch_t[row_base + count] = sep;
                        count += 1;
                    }
                }
            }
        }

        if count == 0 {
            for u in 0..cols {
                out_dist2[row_base + u] = u32::MAX;
            }
        } else {
            let mut k = 0usize;
            for u in 0..cols {
                let ui = u as i32;
                while k + 1 < count && scratch_t[row_base + k + 1] <= ui {
                    k += 1;
                }
                let p = scratch_v[row_base + k] as usize;
                let dx = ui - p as i32;
                out_dist2[row_base + u] = (dx * dx) as u32 + col_dist[row_base + p];
            }
        }
    }
}

/// Pass 2 (packed bitmask output for large radii `extent > 31`): thresholds
/// exact Meijster 2D squared distance in native `i32` arithmetic and packs the
/// result directly into `out_bits`.
#[cube(launch)]
fn edt_horizontal_pack(
    col_dist: &[u32],
    meta: &[u32],
    out_bases: &[u32],
    row_starts: &[u32],
    scratch_v: &mut [i32],
    scratch_t: &mut [i32],
    out_bits: &mut [u32],
    group_count: u32,
    total_rows: u32,
    #[comptime] erode: bool,
) {
    let inf = u32::new(EDT_INF_SQ);
    for position in range_stepped(
        ABSOLUTE_POS,
        total_rows as usize,
        CUBE_DIM as usize * CUBE_COUNT,
    ) {
        let g = group_of(row_starts, group_count, position as u32) as usize;
        let r = (position as u32 - row_starts[g]) as usize;
        let m = g * 6;
        let cell_base = meta[m + 1] as usize;
        let cols = meta[m + 2] as usize;
        let u32_wpr = meta[m + 4] as usize;
        let r2_max = meta[m + 5];
        let out_base = out_bases[g] as usize;
        let row_base = cell_base + r * cols;
        let out_row = out_base + r * u32_wpr;
        let cols_i = cols as i32;

        let mut count = 0usize;
        for u in 0..cols {
            let gq_u = col_dist[row_base + u];
            if gq_u < inf {
                let q = u as i32;
                let gq = gq_u as i32;
                while count > 0 {
                    let p = scratch_v[row_base + count - 1];
                    let gp = col_dist[row_base + p as usize] as i32;
                    let sep = floor_div_i32(q * q - p * p + gq - gp, 2i32 * (q - p)) + 1i32;
                    if sep <= scratch_t[row_base + count - 1] {
                        count -= 1;
                    } else {
                        break;
                    }
                }
                if count == 0 {
                    scratch_v[row_base] = q;
                    scratch_t[row_base] = 0i32;
                    count = 1;
                } else {
                    let p = scratch_v[row_base + count - 1];
                    let gp = col_dist[row_base + p as usize] as i32;
                    let sep = floor_div_i32(q * q - p * p + gq - gp, 2i32 * (q - p)) + 1i32;
                    if sep < cols_i {
                        scratch_v[row_base + count] = q;
                        scratch_t[row_base + count] = sep;
                        count += 1;
                    }
                }
            }
        }

        if count == 0 {
            for w in 0..u32_wpr {
                out_bits[out_row + w] = if erode {
                    col_mask(w, cols)
                } else {
                    u32::new(0)
                };
            }
        } else {
            let mut k = 0usize;
            for w in 0..u32_wpr {
                let start = w * 32;
                let end = (start + 32).min(cols);
                let mut mask = u32::new(0);
                for u in start..end {
                    let ui = u as i32;
                    while k + 1 < count && scratch_t[row_base + k + 1] <= ui {
                        k += 1;
                    }
                    let p = scratch_v[row_base + k] as usize;
                    let dx = ui - p as i32;
                    let d2 = (dx * dx) as u32 + col_dist[row_base + p];
                    let set = if erode { d2 > r2_max } else { d2 <= r2_max };
                    if set {
                        mask |= 1u32 << (u - start) as u32;
                    }
                }
                out_bits[out_row + w] = mask;
            }
        }
    }
}

/// Device-resident Z-column down-pass carry over a chunk of `layers` layers
/// and `channels` independent channels sharing one grid of `words_per_layer`
/// 32-bit words.
#[cube(launch)]
fn down_sweep_z_carry(
    dilated_buf: &[u32],
    materials: &[u32],
    seeds: &[u32],
    voids: &[u32],
    carry_in: &[u32],
    fresh_slots: &[u32],
    near_slots: &[u32],
    mat_slots: &[u32],
    seed_slots: &[u32],
    void_slots: &[u32],
    active_out: &mut [u32],
    layers: u32,
    channels: u32,
    words_per_layer: u32,
) {
    let wpl = words_per_layer as usize;
    let total_cols = channels as usize * wpl;
    let n_layers = layers as usize;
    let empty = u32::MAX;
    for pos in range_stepped(ABSOLUTE_POS, total_cols, CUBE_DIM as usize * CUBE_COUNT) {
        let c = pos / wpl;
        let rw = pos % wpl;
        let mut acc = carry_in[pos];
        let ch_layer_base = c * n_layers;
        for rev in 0..n_layers {
            let l = n_layers - 1 - rev;
            let f_slot = fresh_slots[l];
            if f_slot != empty {
                acc &= !dilated_buf[f_slot as usize * wpl + rw];
            }
            let s_slot = seed_slots[ch_layer_base + l];
            if s_slot != empty {
                let mut s = seeds[s_slot as usize * wpl + rw];
                let m_slot = mat_slots[l];
                if m_slot != empty {
                    s &= !materials[m_slot as usize * wpl + rw];
                }
                let n_slot = near_slots[l];
                if n_slot != empty {
                    s &= !dilated_buf[n_slot as usize * wpl + rw];
                }
                acc |= s;
            }
            let v_slot = void_slots[ch_layer_base + l];
            if v_slot != empty {
                acc &= !voids[v_slot as usize * wpl + rw];
            }
            active_out[(ch_layer_base + l) * wpl + rw] = acc;
        }
    }
}

/// Exact integer horizontal reach per vertical offset `k >= 0` for the
/// closed-cell disk `max(0, |dc| - 1)^2 + max(0, |dr| - 1)^2 <= r2_max`.
fn closed_disk_reach(r2_max: u32) -> Vec<u32> {
    let mut reach = Vec::new();
    for k in 0u32.. {
        let gap = k.saturating_sub(1);
        let gap2 = u64::from(gap) * u64::from(gap);
        if gap2 > u64::from(r2_max) {
            break;
        }
        let rem = u64::from(r2_max) - gap2;
        reach.push(1 + rem.isqrt() as u32);
    }
    reach
}

/// Dispatch exact integer 2D squared EDT for one packed segment of groups.
#[allow(clippy::too_many_arguments)]
pub(crate) fn edt_squared_dispatch(
    client: &Client,
    cpu: bool,
    bits: &[u32],
    meta: &[u32],
    col_starts: &[u32],
    row_starts: &[u32],
    total_cells: usize,
) -> Result<Vec<u32>, ComputeError> {
    let group_count = meta.len() / 6;
    let total_cols = col_starts.last().copied().unwrap_or(0) as usize;
    let total_rows = row_starts.last().copied().unwrap_or(0) as usize;
    if group_count == 0
        || !meta.len().is_multiple_of(6)
        || col_starts.len() != group_count + 1
        || row_starts.len() != group_count + 1
        || total_cells == 0
        || total_cols == 0
        || total_rows == 0
        || bits.is_empty()
    {
        return Err(ComputeError::Execution("invalid internal EDT batch".into()));
    }
    let bits_handle = client.create_from_slice(u32::as_bytes(bits));
    let meta_handle = client.create_from_slice(u32::as_bytes(meta));
    let col_starts_handle = client.create_from_slice(u32::as_bytes(col_starts));
    let row_starts_handle = client.create_from_slice(u32::as_bytes(row_starts));
    let col_dist_handle = client.empty(total_cells * size_of::<u32>());
    let scratch_v_handle = client.empty(total_cells * size_of::<i32>());
    let scratch_t_handle = client.empty(total_cells * size_of::<i32>());
    let out_handle = client.empty(total_cells * size_of::<u32>());

    let (v_cubes, v_units) = launch_shape(client, cpu, total_cols);
    unsafe {
        edt_vertical::launch(
            client,
            v_cubes,
            v_units,
            BufferArg::from_raw_parts(bits_handle, bits.len()),
            BufferArg::from_raw_parts(meta_handle.clone(), meta.len()),
            BufferArg::from_raw_parts(col_starts_handle, col_starts.len()),
            BufferArg::from_raw_parts(col_dist_handle.clone(), total_cells),
            group_count as u32,
            total_cols as u32,
            0u32,
        );
    }
    let (h_cubes, h_units) = launch_shape(client, cpu, total_rows);
    unsafe {
        edt_horizontal_dist::launch(
            client,
            h_cubes,
            h_units,
            BufferArg::from_raw_parts(col_dist_handle, total_cells),
            BufferArg::from_raw_parts(meta_handle, meta.len()),
            BufferArg::from_raw_parts(row_starts_handle, row_starts.len()),
            BufferArg::from_raw_parts(scratch_v_handle, total_cells),
            BufferArg::from_raw_parts(scratch_t_handle, total_cells),
            BufferArg::from_raw_parts(out_handle.clone(), total_cells),
            group_count as u32,
            total_rows as u32,
        );
    }
    let bytes = client
        .read_one(out_handle)
        .map_err(|error| ComputeError::Execution(crate::runtime::bounded_message(error)))?;
    if bytes.len() != total_cells * size_of::<u32>() {
        return Err(ComputeError::Execution(
            "EDT readback length differs from the dispatch".into(),
        ));
    }
    let mut output = crate::zeroed_words(total_cells)?;
    for (dst, src) in output.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *dst = u32::from_ne_bytes(*src);
    }
    Ok(output)
}

/// Dispatch closed-cell disk dilation (`erode = false`) or erosion
/// (`erode = true`) for one packed segment of groups. Uses the zero-scratch
/// 32-cell-per-word bit-parallel kernel whenever every group's disk extent fits
/// in `<= 31` cells (`r2_max <= 900`), and the exact `i32` 2D EDT otherwise.
#[allow(clippy::too_many_arguments)]
pub(crate) fn morph_closed_disk_dispatch(
    client: &Client,
    cpu: bool,
    erode: bool,
    bits: &[u32],
    meta: &[u32],
    out_bases: &[u32],
    col_starts: &[u32],
    row_starts: &[u32],
    total_cells: usize,
    total_out_u32: usize,
) -> Result<Vec<u64>, ComputeError> {
    let group_count = meta.len() / 6;
    let total_cols = col_starts.last().copied().unwrap_or(0) as usize;
    let total_rows = row_starts.last().copied().unwrap_or(0) as usize;
    if group_count == 0
        || !meta.len().is_multiple_of(6)
        || out_bases.len() != group_count
        || col_starts.len() != group_count + 1
        || row_starts.len() != group_count + 1
        || total_cells == 0
        || total_out_u32 == 0
        || !total_out_u32.is_multiple_of(2)
        || bits.is_empty()
    {
        return Err(ComputeError::Execution(
            "invalid internal morphology batch".into(),
        ));
    }
    let max_r2 = (0..group_count).map(|g| meta[g * 6 + 5]).max().unwrap_or(0);
    let use_word_kernel = (1 + u64::from(max_r2).isqrt()) <= u64::from(MAX_WORD_EXTENT);

    let bits_handle = client.create_from_slice(u32::as_bytes(bits));
    let out_handle = client.empty(total_out_u32 * size_of::<u32>());

    if use_word_kernel {
        let mut word_meta = Vec::with_capacity(group_count * 7);
        let mut reach_table = Vec::new();
        let mut word_starts = Vec::with_capacity(group_count + 1);
        word_starts.push(0u32);
        let mut total_words = 0usize;
        for (g, &out_base) in out_bases.iter().enumerate() {
            let m = g * 6;
            let in_base = meta[m];
            let cols = meta[m + 2];
            let rows = meta[m + 3];
            let u32_wpr = meta[m + 4];
            let r2_max = meta[m + 5];
            let reach = closed_disk_reach(r2_max);
            let reach_base = reach_table.len() as u32;
            let reach_len = reach.len() as u32;
            reach_table.extend_from_slice(&reach);
            word_meta.extend_from_slice(&[
                in_base, out_base, cols, rows, u32_wpr, reach_base, reach_len,
            ]);
            total_words += rows as usize * u32_wpr as usize;
            word_starts.push(total_words as u32);
        }
        let meta_handle = client.create_from_slice(u32::as_bytes(&word_meta));
        let reach_handle = client.create_from_slice(u32::as_bytes(&reach_table));
        let starts_handle = client.create_from_slice(u32::as_bytes(&word_starts));
        let (cubes, units) = launch_shape(client, cpu, total_words);
        unsafe {
            morph_disk_word::launch(
                client,
                cubes,
                units,
                BufferArg::from_raw_parts(bits_handle, bits.len()),
                BufferArg::from_raw_parts(meta_handle, word_meta.len()),
                BufferArg::from_raw_parts(reach_handle, reach_table.len()),
                BufferArg::from_raw_parts(starts_handle, word_starts.len()),
                BufferArg::from_raw_parts(out_handle.clone(), total_out_u32),
                group_count as u32,
                total_words as u32,
                erode,
            );
        }
    } else {
        let meta_handle = client.create_from_slice(u32::as_bytes(meta));
        let out_bases_handle = client.create_from_slice(u32::as_bytes(out_bases));
        let col_starts_handle = client.create_from_slice(u32::as_bytes(col_starts));
        let row_starts_handle = client.create_from_slice(u32::as_bytes(row_starts));
        let col_dist_handle = client.empty(total_cells * size_of::<u32>());
        let scratch_v_handle = client.empty(total_cells * size_of::<i32>());
        let scratch_t_handle = client.empty(total_cells * size_of::<i32>());
        let mode = if erode { 2u32 } else { 1u32 };
        let (v_cubes, v_units) = launch_shape(client, cpu, total_cols);
        unsafe {
            edt_vertical::launch(
                client,
                v_cubes,
                v_units,
                BufferArg::from_raw_parts(bits_handle, bits.len()),
                BufferArg::from_raw_parts(meta_handle.clone(), meta.len()),
                BufferArg::from_raw_parts(col_starts_handle, col_starts.len()),
                BufferArg::from_raw_parts(col_dist_handle.clone(), total_cells),
                group_count as u32,
                total_cols as u32,
                mode,
            );
        }
        let (h_cubes, h_units) = launch_shape(client, cpu, total_rows);
        unsafe {
            edt_horizontal_pack::launch(
                client,
                h_cubes,
                h_units,
                BufferArg::from_raw_parts(col_dist_handle, total_cells),
                BufferArg::from_raw_parts(meta_handle, meta.len()),
                BufferArg::from_raw_parts(out_bases_handle, out_bases.len()),
                BufferArg::from_raw_parts(row_starts_handle, row_starts.len()),
                BufferArg::from_raw_parts(scratch_v_handle, total_cells),
                BufferArg::from_raw_parts(scratch_t_handle, total_cells),
                BufferArg::from_raw_parts(out_handle.clone(), total_out_u32),
                group_count as u32,
                total_rows as u32,
                erode,
            );
        }
    }

    let bytes = client
        .read_one(out_handle)
        .map_err(|error| ComputeError::Execution(crate::runtime::bounded_message(error)))?;
    if bytes.len() != total_out_u32 * size_of::<u32>() {
        return Err(ComputeError::Execution(
            "morphology readback length differs from the dispatch".into(),
        ));
    }
    let mut values = Vec::new();
    values
        .try_reserve_exact(total_out_u32 / 2)
        .map_err(|_| ComputeError::Allocation)?;
    values.extend(bytes.as_chunks::<8>().0.iter().map(|pair| {
        let low = u32::from_ne_bytes([pair[0], pair[1], pair[2], pair[3]]);
        let high = u32::from_ne_bytes([pair[4], pair[5], pair[6], pair[7]]);
        u64::from(low) | (u64::from(high) << 32)
    }));
    Ok(values)
}

/// Maximum temporary EDT cells held in device scratch per dilation wave when
/// `dilate_r2_max` exceeds the zero-scratch word kernel range.
const EDT_WAVE_CELLS: usize = 1 << 23;

/// Device-resident support down-pass chunk: dilates all raw occupancy slots on
/// the device (zero-scratch 32-cell-per-word kernel when extent <= 31, else
/// exact `i32` 2D EDT) and immediately executes the Z-column carry across every
/// channel in one readback (`active_out[c][0]` is the chunk's outgoing carry
/// for channel `c`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn down_sweep_chunk_dispatch(
    client: &Client,
    cpu: bool,
    cols: usize,
    rows: usize,
    u32_wpr: usize,
    layers: usize,
    channels: usize,
    dilate_r2_max: u32,
    raw_occ_bits: &[u32],
    raw_occ_count: usize,
    materials: &[u32],
    seeds: &[u32],
    voids: &[u32],
    carry_in: &[u32],
    fresh_slots: &[u32],
    near_slots: &[u32],
    mat_slots: &[u32],
    seed_slots: &[u32],
    void_slots: &[u32],
) -> Result<Vec<u64>, ComputeError> {
    let wpl = rows * u32_wpr;
    if cols == 0
        || rows == 0
        || u32_wpr == 0
        || !u32_wpr.is_multiple_of(2)
        || layers == 0
        || channels == 0
        || carry_in.len() != channels * wpl
        || fresh_slots.len() != layers
        || near_slots.len() != layers
        || mat_slots.len() != layers
        || seed_slots.len() != channels * layers
        || void_slots.len() != channels * layers
    {
        return Err(ComputeError::Execution(
            "invalid internal down-sweep chunk".into(),
        ));
    }

    // 1. Device-resident dilation of all raw occupancy slots.
    let dilated_words = (raw_occ_count * wpl).max(1);
    let dilated_handle = if raw_occ_count == 0 {
        client.create_from_slice(u32::as_bytes(&[0u32]))
    } else {
        if raw_occ_bits.len() != raw_occ_count * wpl {
            return Err(ComputeError::Execution(
                "raw occupancy buffer length mismatch".into(),
            ));
        }
        let raw_handle = client.create_from_slice(u32::as_bytes(raw_occ_bits));
        let dilated_handle = client.empty(dilated_words * size_of::<u32>());
        let use_word_kernel = (1 + u64::from(dilate_r2_max).isqrt()) <= u64::from(MAX_WORD_EXTENT);
        if use_word_kernel {
            let reach = closed_disk_reach(dilate_r2_max);
            let reach_len = reach.len() as u32;
            let mut word_meta = Vec::with_capacity(raw_occ_count * 7);
            let mut word_starts = Vec::with_capacity(raw_occ_count + 1);
            word_starts.push(0u32);
            for slot in 0..raw_occ_count {
                let base = (slot * wpl) as u32;
                word_meta.extend_from_slice(&[
                    base,
                    base,
                    cols as u32,
                    rows as u32,
                    u32_wpr as u32,
                    0u32,
                    reach_len,
                ]);
                word_starts.push(((slot + 1) * wpl) as u32);
            }
            let meta_handle = client.create_from_slice(u32::as_bytes(&word_meta));
            let reach_handle = client.create_from_slice(u32::as_bytes(&reach));
            let starts_handle = client.create_from_slice(u32::as_bytes(&word_starts));
            let total_words = raw_occ_count * wpl;
            let (cubes, units) = launch_shape(client, cpu, total_words);
            unsafe {
                morph_disk_word::launch(
                    client,
                    cubes,
                    units,
                    BufferArg::from_raw_parts(raw_handle, raw_occ_bits.len()),
                    BufferArg::from_raw_parts(meta_handle, word_meta.len()),
                    BufferArg::from_raw_parts(reach_handle, reach.len()),
                    BufferArg::from_raw_parts(starts_handle, word_starts.len()),
                    BufferArg::from_raw_parts(dilated_handle.clone(), dilated_words),
                    raw_occ_count as u32,
                    total_words as u32,
                    false,
                );
            }
        } else {
            let cells_per_slot = cols * rows;
            let max_wave = (EDT_WAVE_CELLS / cells_per_slot).max(1).min(raw_occ_count);
            let scratch_cells = max_wave * cells_per_slot;
            let col_dist_handle = client.empty(scratch_cells * size_of::<u32>());
            let scratch_v_handle = client.empty(scratch_cells * size_of::<i32>());
            let scratch_t_handle = client.empty(scratch_cells * size_of::<i32>());

            let mut start = 0usize;
            while start < raw_occ_count {
                let count = (raw_occ_count - start).min(max_wave);
                let wave_cells = count * cells_per_slot;
                let mut meta = Vec::with_capacity(count * 6);
                let mut out_bases = Vec::with_capacity(count);
                let mut col_starts = Vec::with_capacity(count + 1);
                let mut row_starts = Vec::with_capacity(count + 1);
                col_starts.push(0u32);
                row_starts.push(0u32);
                for local in 0..count {
                    let slot = start + local;
                    let b_base = (slot * wpl) as u32;
                    meta.extend_from_slice(&[
                        b_base,
                        (local * cells_per_slot) as u32,
                        cols as u32,
                        rows as u32,
                        u32_wpr as u32,
                        dilate_r2_max,
                    ]);
                    out_bases.push(b_base);
                    col_starts.push(((local + 1) * cols) as u32);
                    row_starts.push(((local + 1) * rows) as u32);
                }
                let meta_handle = client.create_from_slice(u32::as_bytes(&meta));
                let out_bases_handle = client.create_from_slice(u32::as_bytes(&out_bases));
                let col_starts_handle = client.create_from_slice(u32::as_bytes(&col_starts));
                let row_starts_handle = client.create_from_slice(u32::as_bytes(&row_starts));
                let total_cols = count * cols;
                let total_rows = count * rows;
                let (v_cubes, v_units) = launch_shape(client, cpu, total_cols);
                unsafe {
                    edt_vertical::launch(
                        client,
                        v_cubes,
                        v_units,
                        BufferArg::from_raw_parts(raw_handle.clone(), raw_occ_bits.len()),
                        BufferArg::from_raw_parts(meta_handle.clone(), meta.len()),
                        BufferArg::from_raw_parts(col_starts_handle, col_starts.len()),
                        BufferArg::from_raw_parts(col_dist_handle.clone(), wave_cells),
                        count as u32,
                        total_cols as u32,
                        1u32,
                    );
                }
                let (h_cubes, h_units) = launch_shape(client, cpu, total_rows);
                unsafe {
                    edt_horizontal_pack::launch(
                        client,
                        h_cubes,
                        h_units,
                        BufferArg::from_raw_parts(col_dist_handle.clone(), wave_cells),
                        BufferArg::from_raw_parts(meta_handle, meta.len()),
                        BufferArg::from_raw_parts(out_bases_handle, out_bases.len()),
                        BufferArg::from_raw_parts(row_starts_handle, row_starts.len()),
                        BufferArg::from_raw_parts(scratch_v_handle.clone(), wave_cells),
                        BufferArg::from_raw_parts(scratch_t_handle.clone(), wave_cells),
                        BufferArg::from_raw_parts(dilated_handle.clone(), dilated_words),
                        count as u32,
                        total_rows as u32,
                        false,
                    );
                }
                start += count;
            }
        }
        dilated_handle
    };

    // 2. Device-resident Z-column carry across all channels & layers.
    let dummy = [0u32];
    let mat_slice = if materials.is_empty() {
        &dummy[..]
    } else {
        materials
    };
    let seed_slice = if seeds.is_empty() { &dummy[..] } else { seeds };
    let void_slice = if voids.is_empty() { &dummy[..] } else { voids };
    let mat_handle = client.create_from_slice(u32::as_bytes(mat_slice));
    let seed_handle = client.create_from_slice(u32::as_bytes(seed_slice));
    let void_handle = client.create_from_slice(u32::as_bytes(void_slice));
    let carry_in_handle = client.create_from_slice(u32::as_bytes(carry_in));
    let fresh_slots_handle = client.create_from_slice(u32::as_bytes(fresh_slots));
    let near_slots_handle = client.create_from_slice(u32::as_bytes(near_slots));
    let mat_slots_handle = client.create_from_slice(u32::as_bytes(mat_slots));
    let seed_slots_handle = client.create_from_slice(u32::as_bytes(seed_slots));
    let void_slots_handle = client.create_from_slice(u32::as_bytes(void_slots));

    let active_words = channels * layers * wpl;
    let active_out_handle = client.empty(active_words * size_of::<u32>());

    let (z_cubes, z_units) = launch_shape(client, cpu, channels * wpl);
    unsafe {
        down_sweep_z_carry::launch(
            client,
            z_cubes,
            z_units,
            BufferArg::from_raw_parts(dilated_handle, dilated_words),
            BufferArg::from_raw_parts(mat_handle, mat_slice.len()),
            BufferArg::from_raw_parts(seed_handle, seed_slice.len()),
            BufferArg::from_raw_parts(void_handle, void_slice.len()),
            BufferArg::from_raw_parts(carry_in_handle, carry_in.len()),
            BufferArg::from_raw_parts(fresh_slots_handle, fresh_slots.len()),
            BufferArg::from_raw_parts(near_slots_handle, near_slots.len()),
            BufferArg::from_raw_parts(mat_slots_handle, mat_slots.len()),
            BufferArg::from_raw_parts(seed_slots_handle, seed_slots.len()),
            BufferArg::from_raw_parts(void_slots_handle, void_slots.len()),
            BufferArg::from_raw_parts(active_out_handle.clone(), active_words),
            layers as u32,
            channels as u32,
            wpl as u32,
        );
    }

    let bytes = client
        .read_one(active_out_handle)
        .map_err(|error| ComputeError::Execution(crate::runtime::bounded_message(error)))?;
    if bytes.len() != active_words * size_of::<u32>() {
        return Err(ComputeError::Execution(
            "down-sweep readback length differs from the dispatch".into(),
        ));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(active_words / 2)
        .map_err(|_| ComputeError::Allocation)?;
    out.extend(bytes.as_chunks::<8>().0.iter().map(|pair| {
        let low = u32::from_ne_bytes([pair[0], pair[1], pair[2], pair[3]]);
        let high = u32::from_ne_bytes([pair[4], pair[5], pair[6], pair[7]]);
        u64::from(low) | (u64::from(high) << 32)
    }));
    Ok(out)
}
