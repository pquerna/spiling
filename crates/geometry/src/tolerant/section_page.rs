// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Integer `1 nm` geometry egress (`SectionPage` carrying a flat CSR `RegionArena`).
//!
//! Converts `TolerantSection` loops onto the authoritative `1 nm` (`10^-6 mm`)
//! lattice once at geometry egress, with deterministic lexicographic ring start,
//! exact `i128` Douglas-Peucker simplification within `profile_mm * 0.25`, and
//! exact `i128` hole nesting — preserving source face, join, sliver, and circle
//! witnesses.

use super::{SectionCircle, TolerantModel, TolerantSection};
use crate::{GeometryError, GeometryErrorCode};
use spiling_contracts::manufacturing::RegionArena;
use spiling_contracts::units::Nm;

/// Placed horizontal section at `z_nm` packed as an integer `1 nm` CSR `RegionArena`.
#[derive(Debug, Clone, PartialEq)]
pub struct SectionPage {
    pub z_nm: Nm,
    pub region: RegionArena,
    /// Open chain ends joined by proximity, and the largest such gap.
    pub joined_gaps: usize,
    pub max_gap_mm: f64,
    /// Loops dropped for having less than the profile tolerance squared of area.
    pub dropped_slivers: usize,
    /// Exact circles of the crossed vertical-axis surfaces of revolution.
    pub circles: Vec<SectionCircle>,
}

impl TolerantSection {
    /// Convert this tolerant section into an integer `1 nm` CSR [`RegionArena`]
    /// with deterministic lexicographic ring start and optional Douglas-Peucker
    /// simplification (`simplify_epsilon_nm = 0` skips simplification).
    pub fn to_region_arena(&self, simplify_epsilon_nm: i64) -> Result<RegionArena, GeometryError> {
        let eps = simplify_epsilon_nm.max(0) as i128;
        let eps_sq = eps * eps;
        let min_area_2x = 2 * eps_sq;

        // Convert every loop onto 1 nm integer coordinates, rotate to lexicographically
        // least vertex, and simplify collinear/sub-tolerance chords in exact i128.
        let mut outers: Vec<(Vec<[Nm; 2]>, i128)> = Vec::new();
        let mut raw_holes: Vec<Vec<[Nm; 2]>> = Vec::new();

        for lp in &self.loops {
            let mut ring = Vec::with_capacity(lp.points.len());
            for &[x, y] in &lp.points {
                let nx = Nm::from_mm(x).map_err(|e| {
                    GeometryError::new(
                        GeometryErrorCode::ConditioningFailure,
                        format!("section vertex X out of 1 nm range: {e}"),
                    )
                })?;
                let ny = Nm::from_mm(y).map_err(|e| {
                    GeometryError::new(
                        GeometryErrorCode::ConditioningFailure,
                        format!("section vertex Y out of 1 nm range: {e}"),
                    )
                })?;
                if ring.last() != Some(&[nx, ny]) {
                    ring.push([nx, ny]);
                }
            }
            while ring.len() >= 2 && ring.first() == ring.last() {
                ring.pop();
            }
            if ring.len() < 3 {
                continue;
            }
            rotate_to_least(&mut ring);
            if eps > 0 {
                ring = simplify_closed_ring_nm(&ring, eps_sq);
                if ring.len() < 3 {
                    continue;
                }
            }
            let area_2x = signed_area_2x_nm(&ring);
            if area_2x.abs() <= min_area_2x {
                continue;
            }
            if lp.area > 0.0 {
                if area_2x < 0 {
                    ring.reverse();
                    rotate_to_least(&mut ring);
                }
                outers.push((ring, area_2x.abs()));
            } else if lp.area < 0.0 {
                if area_2x > 0 {
                    ring.reverse();
                    rotate_to_least(&mut ring);
                }
                raw_holes.push(ring);
            }
        }

        let mut holes: Vec<Vec<Vec<[Nm; 2]>>> = vec![Vec::new(); outers.len()];
        for hole in raw_holes {
            let probe = hole[0];
            let owner = outers
                .iter()
                .enumerate()
                .filter(|(_, (outer, _))| ring_contains_nm(outer, probe))
                .min_by_key(|(_, (_, area_2x))| *area_2x)
                .map(|(k, _)| k);
            if let Some(k) = owner {
                holes[k].push(hole);
            }
        }

        let polygons: Vec<Vec<Vec<[Nm; 2]>>> = outers
            .into_iter()
            .zip(holes)
            .map(|((outer, _), mut poly_holes)| {
                let mut rings = Vec::with_capacity(1 + poly_holes.len());
                rings.push(outer);
                rings.append(&mut poly_holes);
                rings
            })
            .collect();

        RegionArena::from_nm_polygons(&polygons).map_err(|e| {
            GeometryError::new(
                GeometryErrorCode::ConditioningFailure,
                format!("section region arena packing failed: {}", e.message),
            )
        })
    }

    /// Pack this section into a [`SectionPage`] using `profile_mm * 0.25` simplification.
    pub fn into_section_page(self, profile_mm: f64) -> Result<SectionPage, GeometryError> {
        let z_nm = Nm::from_mm(self.z_mm).map_err(|e| {
            GeometryError::new(
                GeometryErrorCode::ConditioningFailure,
                format!("section Z out of 1 nm range: {e}"),
            )
        })?;
        let eps_nm = Nm::from_mm((profile_mm * 0.25).max(0.0))
            .map(|v| v.raw())
            .unwrap_or(0);
        let region = self.to_region_arena(eps_nm)?;
        Ok(SectionPage {
            z_nm,
            region,
            joined_gaps: self.joined_gaps,
            max_gap_mm: self.max_gap_mm,
            dropped_slivers: self.dropped_slivers,
            circles: self.circles,
        })
    }
}

impl TolerantModel {
    /// Slice this placed model at `z_mm` and emit an integer `1 nm` [`SectionPage`].
    pub fn section_page(&self, z_mm: f64) -> Result<SectionPage, GeometryError> {
        let section = self.section(z_mm)?;
        section.into_section_page(self.policy().profile_mm)
    }
}

fn rotate_to_least(ring: &mut [[Nm; 2]]) {
    if ring.len() < 2 {
        return;
    }
    let start = (0..ring.len())
        .min_by_key(|&i| (ring[i][0].0, ring[i][1].0))
        .unwrap_or(0);
    ring.rotate_left(start);
}

fn signed_area_2x_nm(ring: &[[Nm; 2]]) -> i128 {
    let n = ring.len();
    if n < 3 {
        return 0;
    }
    let ox = ring[0][0].0;
    let oy = ring[0][1].0;
    let mut sum = 0i128;
    let mut prev = [
        i128::from(ring[n - 1][0].0 - ox),
        i128::from(ring[n - 1][1].0 - oy),
    ];
    for &p in ring {
        let curr = [i128::from(p[0].0 - ox), i128::from(p[1].0 - oy)];
        sum += prev[0] * curr[1] - curr[0] * prev[1];
        prev = curr;
    }
    sum
}

/// Exact `i128` ray-casting point-in-ring test (horizontal ray to `+X`).
fn ring_contains_nm(ring: &[[Nm; 2]], p: [Nm; 2]) -> bool {
    let px = i128::from(p[0].0);
    let py = i128::from(p[1].0);
    let mut inside = false;
    let mut j = ring.len() - 1;
    for i in 0..ring.len() {
        let ax = i128::from(ring[i][0].0);
        let ay = i128::from(ring[i][1].0);
        let bx = i128::from(ring[j][0].0);
        let by = i128::from(ring[j][1].0);
        if (ay > py) != (by > py) {
            let dy = by - ay;
            let lhs = (px - ax) * dy;
            let rhs = (bx - ax) * (py - ay);
            let crosses = if dy > 0 { lhs < rhs } else { lhs > rhs };
            if crosses {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// Exact `i128` Douglas-Peucker simplification of a closed ring (anchored at `ring[0]`).
fn simplify_closed_ring_nm(ring: &[[Nm; 2]], eps_sq: i128) -> Vec<[Nm; 2]> {
    if ring.len() <= 3 {
        return ring.to_vec();
    }
    // Treat closed ring as open polyline ring[0] -> ring[1] -> ... -> ring[n-1] -> ring[0].
    let n = ring.len();
    let mut keep = vec![false; n + 1];
    keep[0] = true;
    keep[n] = true;
    let mut stack = vec![(0usize, n)];
    while let Some((first, last)) = stack.pop() {
        if last <= first + 1 {
            continue;
        }
        let a = ring[first];
        let b = ring[last % n];
        let dx = i128::from(b[0].0 - a[0].0);
        let dy = i128::from(b[1].0 - a[1].0);
        let len_sq = dx * dx + dy * dy;

        let mut best_idx = 0usize;
        let mut best_num = -1i128;
        let mut best_den = 1i128;

        for (offset, &p) in ring[(first + 1)..last].iter().enumerate() {
            let idx = first + 1 + offset;
            let px = i128::from(p[0].0 - a[0].0);
            let py = i128::from(p[1].0 - a[1].0);
            let (num, den) = if len_sq == 0 {
                (px * px + py * py, 1i128)
            } else {
                let cross = px * dy - py * dx;
                (cross * cross, len_sq)
            };
            // Compare num/den > best_num/best_den using cross-multiplication only when needed;
            // here `den` is constant across the loop!
            if num > best_num {
                best_num = num;
                best_den = den;
                best_idx = idx;
            }
        }

        if best_num > eps_sq.saturating_mul(best_den) {
            keep[best_idx] = true;
            stack.push((first, best_idx));
            stack.push((best_idx, last));
        }
    }

    let mut out = Vec::new();
    for i in 0..n {
        if keep[i] {
            out.push(ring[i]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tolerant::TolerantLoop;

    #[test]
    fn section_page_simplifies_collinear_and_nests_holes_in_1nm() {
        // 20mm square with extra collinear points and a 6mm hole.
        let section = TolerantSection {
            z_mm: 0.2,
            loops: vec![
                TolerantLoop {
                    points: vec![
                        [10.0, 0.0],
                        [20.0, 0.0],
                        [20.0, 10.0],
                        [20.0, 20.0],
                        [10.0, 20.0],
                        [0.0, 20.0],
                        [0.0, 10.0],
                        [0.0, 0.0],
                    ],
                    faces: vec![0; 8],
                    area: 400.0,
                },
                TolerantLoop {
                    points: vec![[7.0, 7.0], [7.0, 13.0], [13.0, 13.0], [13.0, 7.0]],
                    faces: vec![1; 4],
                    area: -36.0,
                },
            ],
            joined_gaps: 0,
            max_gap_mm: 0.0,
            dropped_slivers: 0,
            circles: Vec::new(),
        };

        let page = section.into_section_page(0.01).unwrap();
        assert_eq!(page.z_nm, Nm(200_000));
        assert_eq!(page.region.polygon_count(), 1);
        assert_eq!(page.region.ring_count(), 2);
        // Collinear midpoints on the square were dropped -> 4 outer + 4 hole = 8 points!
        assert_eq!(page.region.point_count(), 8);
        assert!(page.region.is_safe_i30());
        assert!((page.region.area_mm2() - 364.0).abs() < 1e-12);
    }
}
