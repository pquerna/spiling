// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Flat CSR integer polygon region arena at `1 nm` (`10^-6 mm`) spacing.
//!
//! Preserves full polygon→hole hierarchy without nested `Vec<Vec<...>>` heap
//! graphs, tracks `i_overlay::Overlay<i32>`'s `[-2^30, 2^30 - 1]` safe input
//! envelope explicitly (`safe_i30`), and falls back seamlessly to `xy_wide`
//! (`[i64; 2]` absolute `Nm`) for multi-metre builds.

use super::{ManufacturingError, ManufacturingErrorCode, invalid, resource};
use crate::units::{
    DispNm, LocalNm, MAX_NM, NM_PER_MM, Nm, OVERLAY_I30_MAX, OVERLAY_I30_MIN, UnitsError,
};
use std::ops::Range;

/// Flat CSR storage for a 2D multi-polygon (outer contours + holes) at `1 nm`.
///
/// For polygon `p` in `0..polygon_count()`:
/// - `ring_range = poly_ring_offsets[p] as usize .. poly_ring_offsets[p + 1] as usize`
/// - `ring_range.start` is the exterior ring (CCW in standard convention).
/// - `(ring_range.start + 1)..ring_range.end` are interior holes (CW).
///
/// Rings are stored as open vertex lists (no duplicated closing vertex) of at
/// least 3 points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionArena {
    /// Local frame origin in absolute plate-frame `Nm`.
    pub origin: [Nm; 2],
    /// `true` iff `xy_wide` is empty AND every `(x, y)` in `xy` lies inside
    /// `i_overlay::Overlay<i32>`'s safe interval `[-2^30, 2^30 - 1]`.
    pub safe_i30: bool,
    /// CSR offsets into `ring_point_offsets` (`len == polygon_count + 1`).
    pub poly_ring_offsets: Vec<u32>,
    /// CSR offsets into `xy` (narrow) or `xy_wide` (wide) (`len == ring_count + 1`).
    pub ring_point_offsets: Vec<u32>,
    /// Page-local `[dx, dy]` nanometre vertices relative to `origin` (8 bytes/point).
    pub xy: Vec<[i32; 2]>,
    /// Absolute `[x, y]` nanometre vertices when span exceeds `i32` (16 bytes/point).
    pub xy_wide: Vec<[i64; 2]>,
    /// Exact `[min_xy, max_xy]` bounding box in absolute `Nm`, or `None` when empty.
    pub bounds_nm: Option<[[Nm; 2]; 2]>,
}

impl Default for RegionArena {
    fn default() -> Self {
        Self::empty()
    }
}

impl RegionArena {
    /// Empty region with zero polygons, rings, and vertices.
    pub fn empty() -> Self {
        Self {
            origin: [Nm::ZERO; 2],
            safe_i30: true,
            poly_ring_offsets: vec![0],
            ring_point_offsets: vec![0],
            xy: Vec::new(),
            xy_wide: Vec::new(),
            bounds_nm: None,
        }
    }

    #[inline]
    pub fn polygon_count(&self) -> usize {
        self.poly_ring_offsets.len().saturating_sub(1)
    }

    #[inline]
    pub fn ring_count(&self) -> usize {
        self.ring_point_offsets.len().saturating_sub(1)
    }

    #[inline]
    pub fn point_count(&self) -> usize {
        if self.xy_wide.is_empty() {
            self.xy.len()
        } else {
            self.xy_wide.len()
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.polygon_count() == 0
    }

    #[inline]
    pub fn is_wide(&self) -> bool {
        !self.xy_wide.is_empty()
    }

    #[inline]
    pub fn is_safe_i30(&self) -> bool {
        self.safe_i30
    }

    #[inline]
    pub fn polygon_rings(&self, poly_idx: usize) -> Range<usize> {
        let start = self.poly_ring_offsets[poly_idx] as usize;
        let end = self.poly_ring_offsets[poly_idx + 1] as usize;
        start..end
    }

    #[inline]
    pub fn ring_points_range(&self, ring_idx: usize) -> Range<usize> {
        let start = self.ring_point_offsets[ring_idx] as usize;
        let end = self.ring_point_offsets[ring_idx + 1] as usize;
        start..end
    }

    /// Borrow a ring's narrow local vertices without copying (returns `None` in wide mode).
    #[inline]
    pub fn ring_xy_i32(&self, ring_idx: usize) -> Option<&[[i32; 2]]> {
        if !self.xy_wide.is_empty() {
            return None;
        }
        Some(&self.xy[self.ring_points_range(ring_idx)])
    }

    /// Absolute `Nm` coordinates of vertex `pt_idx`.
    #[inline]
    pub fn point_nm(&self, pt_idx: usize) -> [Nm; 2] {
        if self.xy_wide.is_empty() {
            let local = self.xy[pt_idx];
            [
                Nm(self.origin[0].0 + i64::from(local[0])),
                Nm(self.origin[1].0 + i64::from(local[1])),
            ]
        } else {
            let p = self.xy_wide[pt_idx];
            [Nm(p[0]), Nm(p[1])]
        }
    }

    /// Iterate absolute `Nm` coordinates of ring `ring_idx`.
    pub fn ring_points_nm(&self, ring_idx: usize) -> impl ExactSizeIterator<Item = [Nm; 2]> + '_ {
        let range = self.ring_points_range(ring_idx);
        range.map(move |idx| self.point_nm(idx))
    }

    /// Build a `RegionArena` from nested polygons (`polygons[p][0]` = exterior, `polygons[p][1..]` = holes).
    /// Drops consecutive duplicate vertices and trailing closing duplicates; rejects rings with `< 3` vertices.
    pub fn from_nm_polygons(polygons: &[Vec<Vec<[Nm; 2]>>]) -> Result<Self, ManufacturingError> {
        let mut min_x = i64::MAX;
        let mut min_y = i64::MAX;
        let mut max_x = i64::MIN;
        let mut max_y = i64::MIN;
        let mut total_rings = 0usize;
        let mut total_points = 0usize;

        for poly in polygons {
            if poly.is_empty() {
                continue;
            }
            for ring in poly {
                let len = open_ring_len(ring);
                if len < 3 {
                    return Err(invalid(
                        "region arena ring requires at least 3 distinct vertices",
                    ));
                }
                total_rings = total_rings
                    .checked_add(1)
                    .ok_or_else(|| resource("region arena ring count overflow"))?;
                total_points = total_points
                    .checked_add(len)
                    .ok_or_else(|| resource("region arena point count overflow"))?;
                for &[x, y] in &ring[..len] {
                    if x.0.abs() > MAX_NM || y.0.abs() > MAX_NM {
                        return Err(ManufacturingError::new(
                            ManufacturingErrorCode::ProgramCoordinateConditioningFailure,
                            "region vertex exceeds certified Nm range",
                        ));
                    }
                    min_x = min_x.min(x.0);
                    min_y = min_y.min(y.0);
                    max_x = max_x.max(x.0);
                    max_y = max_y.max(y.0);
                }
            }
        }

        if total_rings == 0 {
            return Ok(Self::empty());
        }
        let _ = u32::try_from(total_rings)
            .map_err(|_| resource("region arena ring count exceeds u32"))?;
        let _ = u32::try_from(total_points)
            .map_err(|_| resource("region arena point count exceeds u32"))?;

        // Choose origin at midpoint of exact bounding box to maximize centered local range.
        let origin_x = min_x + ((max_x - min_x) / 2);
        let origin_y = min_y + ((max_y - min_y) / 2);
        let origin = [Nm(origin_x), Nm(origin_y)];

        let min_dx = min_x - origin_x;
        let max_dx = max_x - origin_x;
        let min_dy = min_y - origin_y;
        let max_dy = max_y - origin_y;
        let fits_i32 = i32::try_from(min_dx).is_ok()
            && i32::try_from(max_dx).is_ok()
            && i32::try_from(min_dy).is_ok()
            && i32::try_from(max_dy).is_ok();
        let safe_i30 = fits_i32
            && min_dx >= i64::from(OVERLAY_I30_MIN)
            && max_dx <= i64::from(OVERLAY_I30_MAX)
            && min_dy >= i64::from(OVERLAY_I30_MIN)
            && max_dy <= i64::from(OVERLAY_I30_MAX);

        let mut poly_ring_offsets = Vec::with_capacity(polygons.len() + 1);
        poly_ring_offsets.push(0u32);
        let mut ring_point_offsets = Vec::with_capacity(total_rings + 1);
        ring_point_offsets.push(0u32);
        let mut xy = if fits_i32 {
            Vec::with_capacity(total_points)
        } else {
            Vec::new()
        };
        let mut xy_wide = if fits_i32 {
            Vec::new()
        } else {
            Vec::with_capacity(total_points)
        };

        for poly in polygons {
            if poly.is_empty() {
                continue;
            }
            for ring in poly {
                let len = open_ring_len(ring);
                if fits_i32 {
                    for &[x, y] in &ring[..len] {
                        xy.push([(x.0 - origin_x) as i32, (y.0 - origin_y) as i32]);
                    }
                    ring_point_offsets.push(xy.len() as u32);
                } else {
                    for &[x, y] in &ring[..len] {
                        xy_wide.push([x.0, y.0]);
                    }
                    ring_point_offsets.push(xy_wide.len() as u32);
                }
            }
            poly_ring_offsets.push((ring_point_offsets.len() - 1) as u32);
        }

        Ok(Self {
            origin,
            safe_i30,
            poly_ring_offsets,
            ring_point_offsets,
            xy,
            xy_wide,
            bounds_nm: Some([[Nm(min_x), Nm(min_y)], [Nm(max_x), Nm(max_y)]]),
        })
    }

    /// Build a `RegionArena` from nested `f64` millimetre polygons via exact `Nm::from_mm`.
    pub fn from_mm_polygons(polygons: &[Vec<Vec<[f64; 2]>>]) -> Result<Self, ManufacturingError> {
        let mut nm_polys = Vec::with_capacity(polygons.len());
        for poly in polygons {
            let mut nm_rings = Vec::with_capacity(poly.len());
            for ring in poly {
                let mut nm_pts = Vec::with_capacity(ring.len());
                for &[x, y] in ring {
                    nm_pts.push([
                        Nm::from_mm(x).map_err(UnitsError::into_manufacturing_error)?,
                        Nm::from_mm(y).map_err(UnitsError::into_manufacturing_error)?,
                    ]);
                }
                nm_rings.push(nm_pts);
            }
            nm_polys.push(nm_rings);
        }
        Self::from_nm_polygons(&nm_polys)
    }

    /// Pack local `i32` polygons directly (e.g. from `i_overlay::Overlay<i32>` output)
    /// against an existing `origin` with zero float conversion.
    pub fn from_local_i32_polygons(
        origin: [Nm; 2],
        polygons: &[Vec<Vec<[i32; 2]>>],
    ) -> Result<Self, ManufacturingError> {
        let mut min_dx = i32::MAX;
        let mut min_dy = i32::MAX;
        let mut max_dx = i32::MIN;
        let mut max_dy = i32::MIN;
        let mut total_rings = 0usize;
        let mut total_points = 0usize;

        for poly in polygons {
            if poly.is_empty() {
                continue;
            }
            for ring in poly {
                let len = open_ring_len(ring);
                if len < 3 {
                    return Err(invalid(
                        "local i32 region ring requires at least 3 vertices",
                    ));
                }
                total_rings = total_rings
                    .checked_add(1)
                    .ok_or_else(|| resource("region arena ring count overflow"))?;
                total_points = total_points
                    .checked_add(len)
                    .ok_or_else(|| resource("region arena point count overflow"))?;
                for &[x, y] in &ring[..len] {
                    min_dx = min_dx.min(x);
                    min_dy = min_dy.min(y);
                    max_dx = max_dx.max(x);
                    max_dy = max_dy.max(y);
                }
            }
        }

        if total_rings == 0 {
            return Ok(Self::empty());
        }
        let _ = u32::try_from(total_rings)
            .map_err(|_| resource("region arena ring count exceeds u32"))?;
        let _ = u32::try_from(total_points)
            .map_err(|_| resource("region arena point count exceeds u32"))?;

        let min_x = origin[0]
            .checked_add_local(LocalNm(min_dx))
            .ok_or_else(|| invalid("region arena local X underflow"))?;
        let max_x = origin[0]
            .checked_add_local(LocalNm(max_dx))
            .ok_or_else(|| invalid("region arena local X overflow"))?;
        let min_y = origin[1]
            .checked_add_local(LocalNm(min_dy))
            .ok_or_else(|| invalid("region arena local Y underflow"))?;
        let max_y = origin[1]
            .checked_add_local(LocalNm(max_dy))
            .ok_or_else(|| invalid("region arena local Y overflow"))?;

        let safe_i30 = min_dx >= OVERLAY_I30_MIN
            && max_dx <= OVERLAY_I30_MAX
            && min_dy >= OVERLAY_I30_MIN
            && max_dy <= OVERLAY_I30_MAX;

        let mut poly_ring_offsets = Vec::with_capacity(polygons.len() + 1);
        poly_ring_offsets.push(0u32);
        let mut ring_point_offsets = Vec::with_capacity(total_rings + 1);
        ring_point_offsets.push(0u32);
        let mut xy = Vec::with_capacity(total_points);

        for poly in polygons {
            if poly.is_empty() {
                continue;
            }
            for ring in poly {
                let len = open_ring_len(ring);
                xy.extend_from_slice(&ring[..len]);
                ring_point_offsets.push(xy.len() as u32);
            }
            poly_ring_offsets.push((ring_point_offsets.len() - 1) as u32);
        }

        Ok(Self {
            origin,
            safe_i30,
            poly_ring_offsets,
            ring_point_offsets,
            xy,
            xy_wide: Vec::new(),
            bounds_nm: Some([[min_x, min_y], [max_x, max_y]]),
        })
    }

    /// Exact twice-signed-area of one ring in `nm^2` (`i128`, zero overflow, zero float).
    /// Positive for CCW rings, negative for CW rings.
    pub fn ring_signed_area_2x(&self, ring_idx: usize) -> i128 {
        let range = self.ring_points_range(ring_idx);
        let n = range.len();
        if n < 3 {
            return 0;
        }
        let mut sum: i128 = 0;
        if self.xy_wide.is_empty() {
            let pts = &self.xy[range];
            let mut prev = pts[n - 1];
            for &curr in pts {
                sum += i128::from(prev[0]) * i128::from(curr[1])
                    - i128::from(curr[0]) * i128::from(prev[1]);
                prev = curr;
            }
        } else {
            let pts = &self.xy_wide[range];
            let ox = self.origin[0].0;
            let oy = self.origin[1].0;
            let mut prev = [
                i128::from(pts[n - 1][0] - ox),
                i128::from(pts[n - 1][1] - oy),
            ];
            for &p in pts {
                let curr = [i128::from(p[0] - ox), i128::from(p[1] - oy)];
                sum += prev[0] * curr[1] - curr[0] * prev[1];
                prev = curr;
            }
        }
        sum
    }

    /// Exact net twice-signed-area across all polygons in `nm^2` (`i128`).
    /// Exterior rings contribute `+|2A|` and holes contribute `-|2A|`.
    pub fn net_area_2x_nm2(&self) -> i128 {
        let mut total = 0i128;
        for poly in 0..self.polygon_count() {
            let rings = self.polygon_rings(poly);
            for (local_idx, ring_idx) in rings.enumerate() {
                let a2 = self.ring_signed_area_2x(ring_idx).abs();
                if local_idx == 0 {
                    total += a2;
                } else {
                    total -= a2;
                }
            }
        }
        total
    }

    /// Net area in `mm^2` (for reporting/metrics).
    pub fn area_mm2(&self) -> f64 {
        let nm2_per_mm2 = (NM_PER_MM as f64) * (NM_PER_MM as f64);
        (self.net_area_2x_nm2() as f64) / (2.0 * nm2_per_mm2)
    }

    /// Translate the entire region by `delta` (`O(1)` origin shift in narrow mode!).
    pub fn translated(&self, delta: [DispNm; 2]) -> Result<Self, ManufacturingError> {
        let new_origin = [
            self.origin[0]
                .checked_add(delta[0])
                .ok_or_else(|| invalid("region translation X overflow"))?,
            self.origin[1]
                .checked_add(delta[1])
                .ok_or_else(|| invalid("region translation Y overflow"))?,
        ];
        let new_bounds = match self.bounds_nm {
            Some([lo, hi]) => Some([
                [
                    lo[0]
                        .checked_add(delta[0])
                        .ok_or_else(|| invalid("region translation bounds overflow"))?,
                    lo[1]
                        .checked_add(delta[1])
                        .ok_or_else(|| invalid("region translation bounds overflow"))?,
                ],
                [
                    hi[0]
                        .checked_add(delta[0])
                        .ok_or_else(|| invalid("region translation bounds overflow"))?,
                    hi[1]
                        .checked_add(delta[1])
                        .ok_or_else(|| invalid("region translation bounds overflow"))?,
                ],
            ]),
            None => None,
        };
        if self.xy_wide.is_empty() {
            Ok(Self {
                origin: new_origin,
                safe_i30: self.safe_i30,
                poly_ring_offsets: self.poly_ring_offsets.clone(),
                ring_point_offsets: self.ring_point_offsets.clone(),
                xy: self.xy.clone(),
                xy_wide: Vec::new(),
                bounds_nm: new_bounds,
            })
        } else {
            let mut xy_wide = Vec::with_capacity(self.xy_wide.len());
            for &[x, y] in &self.xy_wide {
                let nx = Nm(x)
                    .checked_add(delta[0])
                    .ok_or_else(|| invalid("wide region translation X overflow"))?;
                let ny = Nm(y)
                    .checked_add(delta[1])
                    .ok_or_else(|| invalid("wide region translation Y overflow"))?;
                xy_wide.push([nx.0, ny.0]);
            }
            Ok(Self {
                origin: new_origin,
                safe_i30: false,
                poly_ring_offsets: self.poly_ring_offsets.clone(),
                ring_point_offsets: self.ring_point_offsets.clone(),
                xy: Vec::new(),
                xy_wide,
                bounds_nm: new_bounds,
            })
        }
    }

    /// Validate all CSR invariants, bounds, overflow safety, and `safe_i30` truthfulness.
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if !self.xy.is_empty() && !self.xy_wide.is_empty() {
            return Err(invalid(
                "region arena cannot populate both narrow and wide coordinates",
            ));
        }
        if self.poly_ring_offsets.first() != Some(&0) || self.ring_point_offsets.first() != Some(&0)
        {
            return Err(invalid("region arena CSR offsets must start at 0"));
        }
        let ring_count = self.ring_count() as u32;
        if self.poly_ring_offsets.last().copied() != Some(ring_count) {
            return Err(invalid("region arena poly_ring_offsets tail mismatch"));
        }
        for pair in self.poly_ring_offsets.windows(2) {
            if pair[1] <= pair[0] {
                return Err(invalid("region arena polygon must own at least one ring"));
            }
        }
        let pt_count = self.point_count() as u32;
        if self.ring_point_offsets.last().copied() != Some(pt_count) {
            return Err(invalid("region arena ring_point_offsets tail mismatch"));
        }
        for pair in self.ring_point_offsets.windows(2) {
            if pair[1] < pair[0] + 3 {
                return Err(invalid("region arena ring requires at least 3 vertices"));
            }
        }
        if self.is_wide() && self.safe_i30 {
            return Err(invalid("wide region arena cannot claim safe_i30"));
        }
        if self.safe_i30 {
            for &[x, y] in &self.xy {
                if !LocalNm(x).in_overlay_i30() || !LocalNm(y).in_overlay_i30() {
                    return Err(invalid("region arena safe_i30 flag violated by vertex"));
                }
            }
        }
        Ok(())
    }
}

fn open_ring_len<T: PartialEq>(ring: &[T]) -> usize {
    let mut len = ring.len();
    while len >= 2 && ring[0] == ring[len - 1] {
        len -= 1;
    }
    len
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_polygon_with_hole_exact_area_and_i30_safe() {
        // 10mm x 10mm square with 4mm x 4mm hole -> net area = 84 mm^2 exact.
        let outer = vec![
            [0.0, 0.0],
            [10.0, 0.0],
            [10.0, 10.0],
            [0.0, 10.0],
            [0.0, 0.0], // explicit closing vertex stripped
        ];
        let hole = vec![[3.0, 3.0], [3.0, 7.0], [7.0, 7.0], [7.0, 3.0]];
        let arena = RegionArena::from_mm_polygons(&[vec![outer, hole]]).unwrap();
        arena.validate().unwrap();
        assert_eq!(arena.polygon_count(), 1);
        assert_eq!(arena.ring_count(), 2);
        assert_eq!(arena.point_count(), 8);
        assert!(!arena.is_wide());
        assert!(arena.is_safe_i30());
        assert_eq!(arena.net_area_2x_nm2(), 2 * 84 * 1_000_000_000_000i128);
        assert!((arena.area_mm2() - 84.0).abs() < 1e-12);

        // O(1) translation preserves area and shifts bounds exactly.
        let shifted = arena
            .translated([DispNm(5_000_000), DispNm(-2_000_000)])
            .unwrap();
        assert_eq!(shifted.net_area_2x_nm2(), arena.net_area_2x_nm2());
        assert_eq!(
            shifted.bounds_nm,
            Some([
                [Nm(5_000_000), Nm(-2_000_000)],
                [Nm(15_000_000), Nm(8_000_000)]
            ])
        );
    }

    #[test]
    fn span_between_i30_and_i32_marks_safe_i30_false() {
        // 2.5m square: half-span = 1.25m = 1_250_000_000 nm > 2^30 (1.0737m), < 2^31 (2.147m).
        let big = vec![
            [Nm(0), Nm(0)],
            [Nm(2_500_000_000), Nm(0)],
            [Nm(2_500_000_000), Nm(2_500_000_000)],
            [Nm(0), Nm(2_500_000_000)],
        ];
        let arena = RegionArena::from_nm_polygons(&[vec![big]]).unwrap();
        arena.validate().unwrap();
        assert!(!arena.is_wide());
        assert!(!arena.is_safe_i30());
    }

    #[test]
    fn multi_meter_span_uses_wide_i64_coordinates() {
        // 5m square: half-span = 2.5m > i32::MAX nm.
        let huge = vec![
            [Nm(0), Nm(0)],
            [Nm(5_000_000_000), Nm(0)],
            [Nm(5_000_000_000), Nm(5_000_000_000)],
            [Nm(0), Nm(5_000_000_000)],
        ];
        let arena = RegionArena::from_nm_polygons(&[vec![huge]]).unwrap();
        arena.validate().unwrap();
        assert!(arena.is_wide());
        assert!(!arena.is_safe_i30());
        assert_eq!(arena.point_nm(2), [Nm(5_000_000_000), Nm(5_000_000_000)]);
    }
}
