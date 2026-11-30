// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Exposed top skin. A mandatory top-skin path that the next scheduled
//! layer's material does not completely cover lies on the part's top surface
//! and is marked `exposed`; covered top skin is internal solid under that
//! surface (PrusaSlicer's top solid infill versus solid infill). The mark is
//! a speed declaration only: classification, ownership, hatch axis and every
//! construction check keep the TopSkin role.

use super::boolean::int_overlay::boolean_geo;
use super::{SectionSpan, span_at};
use crate::{check_cancel, error};
use geo::MultiPolygon;
use i_overlay::core::overlay_rule::OverlayRule;
use rayon::prelude::*;
use spiling_contracts::manufacturing::program_coordinates;
use spiling_contracts::manufacturing::*;
use std::sync::atomic::AtomicBool;

/// Tiny bounded LRU cache of `BoundaryGrid`s per Rayon worker chunk.
/// Keeping 3 recent spans lets consecutive layers reuse `next = span(i + 1)` as
/// `prev = span(i - 1)` two layers later, halving total `BoundaryGrid` builds
/// while bounding working-set memory to at most 3 grids per worker.
struct GridCache {
    entries: Vec<(usize, BoundaryGrid)>,
}

impl GridCache {
    fn new() -> Self {
        Self {
            entries: Vec::with_capacity(3),
        }
    }

    fn get_or_build(
        &mut self,
        span: usize,
        sections: &[SectionSpan],
    ) -> Result<&BoundaryGrid, ManufacturingError> {
        if let Some(pos) = self.entries.iter().position(|(s, _)| *s == span) {
            let last = self.entries.len() - 1;
            if pos != last {
                let entry = self.entries.remove(pos);
                self.entries.push(entry);
            }
            return Ok(&self.entries.last().expect("cache non-empty").1);
        }
        if self.entries.len() == 3 {
            self.entries.remove(0);
        }
        let built = BoundaryGrid::new(&sections[span].material)?;
        self.entries.push((span, built));
        Ok(&self.entries.last().expect("cache non-empty").1)
    }
}

/// Fused non-speculative parallel pass for exposed top skin and overhang wall
/// classification. Layers are partitioned into contiguous chunks processed in
/// parallel on Rayon; each chunk touches only its own `PrintLayer`s and shares
/// a 3-slot `BoundaryGrid` cache between exposed-top (`next`) and overhang-wall
/// (`prev`) checks.
pub(super) fn mark_exposed_top_and_overhang_walls(
    layers: &mut [PrintLayer],
    sections: &[SectionSpan],
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    if layers.is_empty() {
        return Ok(());
    }
    let count = layers.len();
    let check_overhangs = !matches!(intent.printer.workflow, JobWorkflow::FixedDualMarlin { .. });
    let top_owner = Some(DepositionOwner::MandatorySkin {
        skin: ProcessSkinKind::TopSkin,
    });
    const QUARTILES: [f64; 4] = [-0.375, -0.125, 0.125, 0.375];

    let workers = rayon::current_num_threads().clamp(1, 16);
    let chunk_size = count.div_ceil(workers).max(1);
    let working_set = crate::working_set::current();

    let results: Vec<Result<(), ManufacturingError>> = layers
        .par_chunks_mut(chunk_size)
        .enumerate()
        .map(|(chunk_idx, chunk)| {
            crate::working_set::scope(working_set, || {
                let base = chunk_idx * chunk_size;
                let mut cache = GridCache::new();
                for (offset, layer) in chunk.iter_mut().enumerate() {
                    check_cancel(cancel)?;
                    let index = base + offset;
                    let current = span_at(sections, index as u32);

                    let has_top = layer
                        .paths
                        .iter()
                        .any(|p| p.kind == DepositionKind::TopSkin && p.owner == top_owner);
                    if has_top {
                        let next = (index + 1 < count).then(|| span_at(sections, index as u32 + 1));
                        match next {
                            None => {
                                for path in &mut layer.paths {
                                    if path.kind == DepositionKind::TopSkin
                                        && path.owner == top_owner
                                    {
                                        path.exposed = true;
                                    }
                                }
                            }
                            Some(next) if next == current => {
                                for path in &mut layer.paths {
                                    if path.kind == DepositionKind::TopSkin
                                        && path.owner == top_owner
                                    {
                                        path.exposed = false;
                                    }
                                }
                            }
                            Some(next) => {
                                let grid = cache.get_or_build(next, sections)?;
                                for path in &mut layer.paths {
                                    if path.kind != DepositionKind::TopSkin
                                        || path.owner != top_owner
                                    {
                                        continue;
                                    }
                                    check_cancel(cancel)?;
                                    path.exposed = !grid.covers(&path.points_mm, cancel)?;
                                }
                            }
                        }
                    }

                    if check_overhangs && index > 0 {
                        let prev = span_at(sections, index as u32 - 1);
                        if prev != current
                            && layer.paths.iter().any(|p| {
                                p.kind == DepositionKind::Perimeter
                                    && p.owner == Some(DepositionOwner::Wall)
                            })
                        {
                            let prev_grid = cache.get_or_build(prev, sections)?;
                            for path in &mut layer.paths {
                                if path.kind != DepositionKind::Perimeter
                                    || path.owner != Some(DepositionOwner::Wall)
                                {
                                    continue;
                                }
                                check_cancel(cancel)?;
                                let mut runs: Vec<OverhangRun> = Vec::new();
                                for (edge_idx, edge) in path.checked_edges()?.enumerate() {
                                    let (a, b) = (edge.points_mm[0], edge.points_mm[1]);
                                    let dx = b[0] - a[0];
                                    let dy = b[1] - a[1];
                                    let len_sq = dx * dx + dy * dy;
                                    if len_sq <= 1e-24 {
                                        continue;
                                    }
                                    let inv_len = len_sq.sqrt().recip();
                                    let mx = 0.5 * (a[0] + b[0]);
                                    let my = 0.5 * (a[1] + b[1]);
                                    let nx = -dy * inv_len;
                                    let ny = dx * inv_len;
                                    let w = edge.width_mm;
                                    let mut unsupported = 0u8;
                                    for &t in &QUARTILES {
                                        if !prev_grid.inside([mx + t * w * nx, my + t * w * ny]) {
                                            unsupported += 1;
                                        }
                                    }
                                    if unsupported > 0 {
                                        let e = edge_idx as u32;
                                        if let Some(last) = runs.last_mut()
                                            && last.last == e
                                            && last.band == unsupported
                                        {
                                            last.last = e + 1;
                                        } else {
                                            runs.push(OverhangRun {
                                                first: e,
                                                last: e + 1,
                                                band: unsupported,
                                            });
                                        }
                                    }
                                }
                                path.overhangs = runs;
                                // Alternate overhang loop winding on odd layers to balance curl.
                                if index % 2 == 1
                                    && path.has_overhang()
                                    && path.points_mm.len() >= 4
                                    && path.points_mm.first() == path.points_mm.last()
                                {
                                    path.reverse();
                                }
                            }
                        }
                    }
                }
                Ok(())
            })
        })
        .collect();

    for res in results {
        res?;
    }
    Ok(())
}

/// Plan 45° diagonal micro-extrusion ironing passes over each layer's exposed
/// top cap when `intent.recipe.top_surface.ironing` is enabled (single-tool
/// jobs only). Paths are non-model (`DepositionKind::Ironing`) and stay
/// strictly inside the exposed cap, build envelope and outside bed exclusions.
pub(super) fn plan_top_ironing(
    layers: &mut [PrintLayer],
    sections: &[SectionSpan],
    intent: &ManufacturingIntent,
    iron_top_boxes: &[spiling_contracts::geometry::AabbMm],
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    let global_iron = intent.recipe.top_surface.ironing;
    if global_iron.is_none() && iron_top_boxes.is_empty() {
        return Ok(());
    }
    let iron = global_iron.unwrap_or_default();
    if matches!(intent.printer.workflow, JobWorkflow::FixedDualMarlin { .. }) {
        return Err(error(
            ManufacturingErrorCode::UnsupportedGeometry,
            "top surface ironing is not supported on fixed dual-extruder workflows",
        ));
    }
    let width = intent.recipe.bead_width_mm;
    let margin = 0.5 * width;
    let min_chord = (2.0 * width).max(0.2);
    let envelope = &intent.printer.build_envelope;
    let inv_sqrt2 = std::f64::consts::FRAC_1_SQRT_2;
    let count = layers.len();
    for (index, layer) in layers.iter_mut().enumerate() {
        check_cancel(cancel)?;
        let matching_boxes: Vec<&spiling_contracts::geometry::AabbMm> = if global_iron.is_none() {
            iron_top_boxes
                .iter()
                .filter(|b| (layer.z_mm - b.max[2]).abs() <= layer.height_mm + 0.05)
                .collect()
        } else {
            Vec::new()
        };
        if global_iron.is_none() && matching_boxes.is_empty() {
            continue;
        }
        if !layer
            .paths
            .iter()
            .any(|p| p.kind == DepositionKind::TopSkin && p.exposed)
        {
            continue;
        }
        let current = span_at(sections, index as u32);
        let next = (index + 1 < count).then(|| span_at(sections, index as u32 + 1));
        if next == Some(current) {
            continue;
        }
        let mut cap: MultiPolygon<f64> = match next {
            None => sections[current].material.as_ref().clone(),
            Some(next_span) => boolean_geo(
                sections[current].material.as_ref(),
                sections[next_span].material.as_ref(),
                OverlayRule::Difference,
            )?,
        };
        if global_iron.is_none() && !cap.0.is_empty() {
            let mut mask = MultiPolygon::<f64>(Vec::new());
            for b in &matching_boxes {
                let rect = geo::Polygon::new(
                    geo::LineString::from(vec![
                        (b.min[0] - margin, b.min[1] - margin),
                        (b.max[0] + margin, b.min[1] - margin),
                        (b.max[0] + margin, b.max[1] + margin),
                        (b.min[0] - margin, b.max[1] + margin),
                        (b.min[0] - margin, b.min[1] - margin),
                    ]),
                    Vec::new(),
                );
                mask = boolean_geo(&mask, &MultiPolygon(vec![rect]), OverlayRule::Union)?;
            }
            cap = boolean_geo(&cap, &mask, OverlayRule::Intersect)?;
        }
        if cap.0.is_empty() {
            continue;
        }
        let cap_grid = BoundaryGrid::new(&cap)?;
        // Collect all ring edges in 45°-rotated coordinates (u, v):
        // u = (x + y)/sqrt(2), v = (-x + y)/sqrt(2).
        let mut edges_uv: Vec<([f64; 2], [f64; 2])> = Vec::new();
        let mut v_min = f64::INFINITY;
        let mut v_max = f64::NEG_INFINITY;
        for poly in &cap.0 {
            for ring in std::iter::once(poly.exterior()).chain(poly.interiors()) {
                for pair in ring.0.windows(2) {
                    let a = [
                        (pair[0].x + pair[0].y) * inv_sqrt2,
                        (-pair[0].x + pair[0].y) * inv_sqrt2,
                    ];
                    let b = [
                        (pair[1].x + pair[1].y) * inv_sqrt2,
                        (-pair[1].x + pair[1].y) * inv_sqrt2,
                    ];
                    v_min = v_min.min(a[1]).min(b[1]);
                    v_max = v_max.max(a[1]).max(b[1]);
                    edges_uv.push((a, b));
                }
            }
        }
        if edges_uv.is_empty() || !v_min.is_finite() || v_max - v_min <= 2.0 * margin {
            continue;
        }
        let mut line_idx = 0usize;
        let mut v = v_min + margin + 0.5 * iron.spacing_mm;
        let v_end = v_max - margin;
        let mut xs = Vec::<f64>::new();
        while v < v_end {
            check_cancel(cancel)?;
            xs.clear();
            for &(a, b) in &edges_uv {
                let (y0, y1) = (a[1], b[1]);
                if (y0 <= v && y1 > v) || (y1 <= v && y0 > v) {
                    let t = (v - y0) / (y1 - y0);
                    xs.push(a[0] + t * (b[0] - a[0]));
                }
            }
            xs.sort_by(f64::total_cmp);
            for &[left, right] in xs.as_chunks::<2>().0 {
                let u0 = left + margin;
                let u1 = right - margin;
                if u1 - u0 < min_chord {
                    continue;
                }
                let (ua, ub) = if line_idx.is_multiple_of(2) {
                    (u0, u1)
                } else {
                    (u1, u0)
                };
                let p0 = [(ua - v) * inv_sqrt2, (ua + v) * inv_sqrt2, layer.z_mm];
                let p1 = [(ub - v) * inv_sqrt2, (ub + v) * inv_sqrt2, layer.z_mm];
                let mid = [0.5 * (p0[0] + p1[0]), 0.5 * (p0[1] + p1[1])];
                if !cap_grid.inside([p0[0], p0[1]])
                    || !cap_grid.inside([p1[0], p1[1]])
                    || !cap_grid.inside(mid)
                {
                    continue;
                }
                let q0 = program_coordinates::project_xyz6_point_mm(p0)?;
                let q1 = program_coordinates::project_xyz6_point_mm(p1)?;
                let len = (q1[0] - q0[0]).hypot(q1[1] - q0[1]);
                if !program_coordinates::meets_minimum_command(len) {
                    continue;
                }
                let in_env = (0..2).all(|axis| {
                    q0[axis].min(q1[axis]) >= envelope.min[axis] + margin
                        && q0[axis].max(q1[axis]) <= envelope.max[axis] - margin
                }) && layer.z_mm >= envelope.min[2]
                    && layer.z_mm <= envelope.max[2];
                if !in_env {
                    continue;
                }
                let hits_excl = intent.printer.bed_exclusions.iter().any(|x| {
                    layer.z_mm > x.max_material_z_mm
                        && q0[0].max(q1[0]) + margin >= x.min_xy_mm[0]
                        && q0[0].min(q1[0]) - margin <= x.max_xy_mm[0]
                        && q0[1].max(q1[1]) + margin >= x.min_xy_mm[1]
                        && q0[1].min(q1[1]) - margin <= x.max_xy_mm[1]
                });
                if hits_excl {
                    continue;
                }
                layer.paths.push(DepositionPath {
                    kind: DepositionKind::Ironing,
                    owner: None,
                    material_domain: None,
                    exposed: false,
                    points_mm: vec![p0, p1],
                    width: WidthProfile::Constant { width_mm: width },
                    physical_z_mm: [layer.lower_z_mm, layer.z_mm],
                    arcs: Vec::new(),
                    connectors: Vec::new(),
                    overhangs: Vec::new(),
                    ams_slot: None,
                });
            }
            v += iron.spacing_mm;
            line_idx += 1;
        }
    }
    Ok(())
}

/// Boundary edges of one layer's material bucketed on a uniform grid, for
/// exact point-in-material and segment-crossing tests.
struct BoundaryGrid {
    min: [f64; 2],
    cell: f64,
    inv_cell: f64,
    columns: usize,
    rows: usize,
    starts: Vec<u32>,
    items: Vec<u32>,
    edges: Vec<[[f64; 2]; 2]>,
}

impl BoundaryGrid {
    fn new(material: &MultiPolygon<f64>) -> Result<Self, ManufacturingError> {
        let mut edges = Vec::new();
        let mut min = [f64::INFINITY; 2];
        let mut max = [f64::NEG_INFINITY; 2];
        let edge_count: usize = material
            .0
            .iter()
            .flat_map(|p| std::iter::once(p.exterior()).chain(p.interiors()))
            .map(|ring| ring.0.len().saturating_sub(1))
            .sum();
        admit(edge_count.saturating_mul(std::mem::size_of::<[[f64; 2]; 2]>() + 16))?;
        edges.reserve_exact(edge_count);
        for polygon in &material.0 {
            for ring in std::iter::once(polygon.exterior()).chain(polygon.interiors()) {
                for pair in ring.0.windows(2) {
                    let (a, b) = ([pair[0].x, pair[0].y], [pair[1].x, pair[1].y]);
                    for axis in 0..2 {
                        min[axis] = min[axis].min(a[axis]).min(b[axis]);
                        max[axis] = max[axis].max(a[axis]).max(b[axis]);
                    }
                    edges.push([a, b]);
                }
            }
        }
        if edges.is_empty() {
            return Ok(Self {
                min: [0.0; 2],
                cell: 1.0,
                inv_cell: 1.0,
                columns: 0,
                rows: 0,
                starts: vec![0],
                items: Vec::new(),
                edges,
            });
        }
        let extent = [(max[0] - min[0]).max(1e-9), (max[1] - min[1]).max(1e-9)];
        // About one edge per cell on average.
        let cell = ((extent[0] * extent[1]) / edges.len() as f64)
            .sqrt()
            .max(extent[0].max(extent[1]) / 4096.0)
            .max(1e-6);
        let inv_cell = 1.0 / cell;
        let columns = ((extent[0] * inv_cell).floor() as usize + 1).max(1);
        let rows = ((extent[1] * inv_cell).floor() as usize + 1).max(1);
        let cells = columns
            .checked_mul(rows)
            .filter(|&c| c < u32::MAX as usize)
            .ok_or_else(|| error(ManufacturingErrorCode::ResourceLimit, "exposure grid size"))?;
        let mut grid = Self {
            min,
            cell,
            inv_cell,
            columns,
            rows,
            starts: Vec::new(),
            items: Vec::new(),
            edges,
        };
        let mut counts = vec![0u32; cells + 1];
        let mut total = 0usize;
        for &[a, b] in &grid.edges {
            grid.each_cell(a, b, |cell| {
                counts[cell + 1] += 1;
                total += 1;
            });
        }
        if total >= u32::MAX as usize {
            return Err(error(
                ManufacturingErrorCode::ResourceLimit,
                "exposure grid entry count",
            ));
        }
        admit(
            grid.edges.len() * std::mem::size_of::<[[f64; 2]; 2]>()
                + (cells + 1 + total) * std::mem::size_of::<u32>(),
        )?;
        for i in 1..counts.len() {
            counts[i] += counts[i - 1];
        }
        let mut fill = counts.clone();
        let mut items = vec![0u32; total];
        for (index, &[a, b]) in grid.edges.iter().enumerate() {
            grid.each_cell(a, b, |cell| {
                let slot = &mut fill[cell];
                items[*slot as usize] = index as u32;
                *slot += 1;
            });
        }
        grid.starts = counts;
        grid.items = items;
        Ok(grid)
    }

    #[inline]
    fn cell_of(&self, p: [f64; 2]) -> (usize, usize) {
        let c = ((p[0] - self.min[0]) * self.inv_cell).floor();
        let r = ((p[1] - self.min[1]) * self.inv_cell).floor();
        (
            (c.max(0.0) as usize).min(self.columns.saturating_sub(1)),
            (r.max(0.0) as usize).min(self.rows.saturating_sub(1)),
        )
    }

    /// Every cell a segment passes through: per grid row, the cells spanned
    /// by the segment's X extent within that row's band (padded by one cell
    /// so rounding never skips a crossed cell).
    fn each_cell(&self, a: [f64; 2], b: [f64; 2], mut visit: impl FnMut(usize)) {
        let (_, r0) = self.cell_of(a);
        let (_, r1) = self.cell_of(b);
        for row in r0.min(r1)..=r0.max(r1) {
            let band = [
                self.min[1] + row as f64 * self.cell,
                self.min[1] + (row + 1) as f64 * self.cell,
            ];
            let at = |y: f64| {
                if a[1] == b[1] {
                    a[0]
                } else {
                    a[0] + ((y - a[1]) / (b[1] - a[1])).clamp(0.0, 1.0) * (b[0] - a[0])
                }
            };
            let (x0, x1) = (at(band[0]), at(band[1]));
            let (lo, hi) = if a[1] == b[1] {
                (a[0].min(b[0]), a[0].max(b[0]))
            } else {
                (x0.min(x1), x0.max(x1))
            };
            let first = self.cell_of([lo, band[0]]).0.saturating_sub(1);
            let last = (self.cell_of([hi, band[0]]).0 + 1).min(self.columns - 1);
            for column in first..=last {
                visit(row * self.columns + column);
            }
        }
    }

    fn cell_edges(&self, column: usize, row: usize) -> &[u32] {
        let cell = row * self.columns + column;
        &self.items[self.starts[cell] as usize..self.starts[cell + 1] as usize]
    }

    /// Even-odd ray cast in +X; each crossing is counted in the one cell that
    /// contains it.
    fn inside(&self, p: [f64; 2]) -> bool {
        if self.edges.is_empty()
            || p[0] < self.min[0]
            || p[1] < self.min[1]
            || p[0] > self.min[0] + self.cell * self.columns as f64
            || p[1] > self.min[1] + self.cell * self.rows as f64
        {
            return false;
        }
        let (start, row) = self.cell_of(p);
        let mut crossings = 0usize;
        for column in start..self.columns {
            for &edge in self.cell_edges(column, row) {
                let [a, b] = self.edges[edge as usize];
                if (a[1] > p[1]) == (b[1] > p[1]) {
                    continue;
                }
                let x = a[0] + (p[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0]);
                if x > p[0] && self.cell_of([x, p[1]]).0 == column {
                    crossings += 1;
                }
            }
        }
        crossings % 2 == 1
    }

    /// Every vertex lies inside the material and no edge of the path meets
    /// its boundary (touching counts as meeting, so exposure is conservative).
    fn covers(&self, points: &[[f64; 3]], cancel: &AtomicBool) -> Result<bool, ManufacturingError> {
        if points.iter().any(|p| !self.inside([p[0], p[1]])) {
            return Ok(false);
        }
        for pair in points.windows(2) {
            check_cancel(cancel)?;
            let (a, b) = ([pair[0][0], pair[0][1]], [pair[1][0], pair[1][1]]);
            let mut meets = false;
            self.each_cell(a, b, |cell| {
                if !meets {
                    meets = self.items[self.starts[cell] as usize..self.starts[cell + 1] as usize]
                        .iter()
                        .any(|&edge| {
                            let [p, q] = self.edges[edge as usize];
                            segments_meet(a, b, p, q)
                        });
                }
            });
            if meets {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn admit(bytes: usize) -> Result<(), ManufacturingError> {
    if bytes > crate::working_set::bytes() {
        return Err(error(
            ManufacturingErrorCode::ResourceLimit,
            "exposed-top boundary index exceeds the working set",
        ));
    }
    Ok(())
}

fn orient(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

fn on_segment(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> bool {
    p[0] >= a[0].min(b[0])
        && p[0] <= a[0].max(b[0])
        && p[1] >= a[1].min(b[1])
        && p[1] <= a[1].max(b[1])
}

fn segments_meet(a: [f64; 2], b: [f64; 2], p: [f64; 2], q: [f64; 2]) -> bool {
    let (d1, d2) = (orient(p, q, a), orient(p, q, b));
    let (d3, d4) = (orient(a, b, p), orient(a, b, q));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return true;
    }
    (d1 == 0.0 && on_segment(p, q, a))
        || (d2 == 0.0 && on_segment(p, q, b))
        || (d3 == 0.0 && on_segment(a, b, p))
        || (d4 == 0.0 && on_segment(a, b, q))
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{LineString, Polygon};

    fn square(x0: f64, x1: f64) -> Polygon<f64> {
        Polygon::new(
            LineString::from(vec![
                (x0, 0.0),
                (x1, 0.0),
                (x1, 10.0),
                (x0, 10.0),
                (x0, 0.0),
            ]),
            Vec::new(),
        )
    }

    #[test]
    fn covered_rows_lie_inside_without_meeting_the_boundary() {
        let cancel = AtomicBool::new(false);
        let mut ring = square(0.0, 10.0);
        ring.interiors_push(LineString::from(vec![
            (4.0, 4.0),
            (6.0, 4.0),
            (6.0, 6.0),
            (4.0, 6.0),
            (4.0, 4.0),
        ]));
        let grid = BoundaryGrid::new(&MultiPolygon(vec![ring, square(20.0, 30.0)])).unwrap();
        let row = |x0: f64, x1: f64, y: f64| [[x0, y, 1.0], [x1, y, 1.0]];
        assert!(grid.covers(&row(1.0, 9.0, 2.0), &cancel).unwrap());
        assert!(grid.covers(&row(21.0, 29.0, 9.0), &cancel).unwrap());
        // Crosses the hole, leaves the material, or bridges two islands.
        assert!(!grid.covers(&row(1.0, 9.0, 5.0), &cancel).unwrap());
        assert!(!grid.covers(&row(8.0, 12.0, 2.0), &cancel).unwrap());
        assert!(!grid.covers(&row(9.0, 21.0, 2.0), &cancel).unwrap());
        assert!(!grid.covers(&row(4.5, 5.5, 5.0), &cancel).unwrap());
        let empty = BoundaryGrid::new(&MultiPolygon(Vec::new())).unwrap();
        assert!(!empty.covers(&row(1.0, 9.0, 2.0), &cancel).unwrap());
    }
}
