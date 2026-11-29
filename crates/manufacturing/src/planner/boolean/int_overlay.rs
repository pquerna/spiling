// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Native `1 nm` (`10^-6 mm`) integer planar Boolean engine built directly on
//! `i_overlay::core::overlay::Overlay<i32>` with automatic `Overlay<i64>`
//! fallback outside `i_overlay`'s documented `[-2^30, 2^30 - 1]` safe input
//! envelope (`±1.0737 m`).
//!
//! Eliminates `FloatOverlay` / `FloatPointAdapter` per-call bbox-dependent
//! re-quantization drift and operates directly on flat CSR [`RegionArena`]s.

use geo::{Coord, LineString, MultiPolygon, Polygon};
use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay::{IntOverlayOptions, Overlay, ShapeType};
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::core::solver::Solver;
use i_overlay::i_float::int::point::IntPoint;
use i_overlay::i_shape::int::shape::IntShapes;
use spiling_contracts::manufacturing::{ManufacturingError, RegionArena};
use spiling_contracts::units::{Nm, OVERLAY_I30_MAX, OVERLAY_I30_MIN, UnitsError};

/// Execute a single planar Boolean rule (`Union`, `Intersect`, `Difference`, `Xor`,
/// `Subject`) natively on integer [`RegionArena`]s at `1 nm`.
///
/// Automatically dispatches to `Overlay<i32>` whenever the combined centered
/// coordinates lie within `[-2^30, 2^30 - 1]` (`±1.0737 m`), and `Overlay<i64>`
/// otherwise.
#[cfg(test)]
pub(crate) fn overlay_arenas(
    subj: &RegionArena,
    clip: Option<&RegionArena>,
    rule: OverlayRule,
    fill: FillRule,
    solver: Solver,
) -> Result<RegionArena, ManufacturingError> {
    let (origin, use_i32) = match combined_frame(subj.bounds_nm, clip.and_then(|c| c.bounds_nm)) {
        Some(frame) => frame,
        None => return Ok(RegionArena::empty()),
    };
    let cap = subj.point_count() + clip.map_or(0, RegionArena::point_count);
    if use_i32 {
        let mut ov = Overlay::<i32>::new_custom(cap, IntOverlayOptions::default(), solver);
        feed_arena_i32(&mut ov, subj, origin, ShapeType::Subject);
        if let Some(c) = clip {
            feed_arena_i32(&mut ov, c, origin, ShapeType::Clip);
        }
        let shapes = ov.overlay(rule, fill);
        shapes_i32_to_arena(origin, shapes)
    } else {
        let mut ov = Overlay::<i64>::new_custom(cap, IntOverlayOptions::default(), solver);
        feed_arena_i64(&mut ov, subj, ShapeType::Subject);
        if let Some(c) = clip {
            feed_arena_i64(&mut ov, c, ShapeType::Clip);
        }
        let shapes = ov.overlay(rule, fill);
        shapes_i64_to_arena(shapes)
    }
}

/// Compute `(subj \ clip, subj ∩ clip)` from a SINGLE native `1 nm` overlay graph!
#[cfg(test)]
pub(crate) fn split_arenas(
    subj: &RegionArena,
    clip: &RegionArena,
    fill: FillRule,
) -> Result<(RegionArena, RegionArena), ManufacturingError> {
    if subj.is_empty() {
        return Ok((RegionArena::empty(), RegionArena::empty()));
    }
    if clip.is_empty() {
        return Ok((subj.clone(), RegionArena::empty()));
    }
    let (origin, use_i32) = match combined_frame(subj.bounds_nm, clip.bounds_nm) {
        Some(frame) => frame,
        None => return Ok((RegionArena::empty(), RegionArena::empty())),
    };
    let cap = subj.point_count() + clip.point_count();
    if use_i32 {
        let mut ov = Overlay::<i32>::new(cap);
        feed_arena_i32(&mut ov, subj, origin, ShapeType::Subject);
        feed_arena_i32(&mut ov, clip, origin, ShapeType::Clip);
        match ov.build_graph_view(fill) {
            Some(graph) => {
                let mut buf = Default::default();
                let diff = graph.extract_shapes(OverlayRule::Difference, &mut buf);
                let inter = graph.extract_shapes(OverlayRule::Intersect, &mut buf);
                Ok((
                    shapes_i32_to_arena(origin, diff)?,
                    shapes_i32_to_arena(origin, inter)?,
                ))
            }
            None => Ok((RegionArena::empty(), RegionArena::empty())),
        }
    } else {
        let mut ov = Overlay::<i64>::new(cap);
        feed_arena_i64(&mut ov, subj, ShapeType::Subject);
        feed_arena_i64(&mut ov, clip, ShapeType::Clip);
        match ov.build_graph_view(fill) {
            Some(graph) => {
                let mut buf = Default::default();
                let diff = graph.extract_shapes(OverlayRule::Difference, &mut buf);
                let inter = graph.extract_shapes(OverlayRule::Intersect, &mut buf);
                Ok((shapes_i64_to_arena(diff)?, shapes_i64_to_arena(inter)?))
            }
            None => Ok((RegionArena::empty(), RegionArena::empty())),
        }
    }
}

/// Convert a [`RegionArena`] back to `geo::MultiPolygon<f64>` at the remaining boundary.
pub(crate) fn geo_from_arena(arena: &RegionArena) -> MultiPolygon<f64> {
    let mut polys = Vec::with_capacity(arena.polygon_count());
    for p in 0..arena.polygon_count() {
        let ring_range = arena.polygon_rings(p);
        let mut rings = ring_range.map(|r| {
            let pts_range = arena.ring_points_range(r);
            let mut coords = Vec::with_capacity(pts_range.len() + 1);
            for pt_idx in pts_range {
                let [x, y] = arena.point_nm(pt_idx);
                coords.push(Coord {
                    x: x.to_mm(),
                    y: y.to_mm(),
                });
            }
            if let Some(&first) = coords.first() {
                coords.push(first);
            }
            LineString(coords)
        });
        let exterior = rings.next().unwrap_or_else(LineString::empty);
        polys.push(Polygon::new(exterior, rings.collect()));
    }
    MultiPolygon(polys)
}

/// Direct `1 nm` integer overlay of open `f64` contour rings (replaces `FloatOverlay`
/// in convolution offsets, support rasters, and capsule unions).
pub(crate) fn overlay_rings_mm(
    rings: &[Vec<[f64; 2]>],
    fill: FillRule,
) -> Result<MultiPolygon<f64>, ManufacturingError> {
    let mut nm_rings = Vec::with_capacity(rings.len());
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    let mut total_pts = 0usize;

    for ring in rings {
        let mut pts = Vec::with_capacity(ring.len());
        for &[x, y] in ring {
            let nx = Nm::from_mm(x).map_err(UnitsError::into_manufacturing_error)?;
            let ny = Nm::from_mm(y).map_err(UnitsError::into_manufacturing_error)?;
            if pts.last() != Some(&[nx, ny]) {
                pts.push([nx, ny]);
            }
        }
        while pts.len() >= 2 && pts.first() == pts.last() {
            pts.pop();
        }
        if pts.len() < 3 {
            continue;
        }
        for &[x, y] in &pts {
            min_x = min_x.min(x.0);
            min_y = min_y.min(y.0);
            max_x = max_x.max(x.0);
            max_y = max_y.max(y.0);
        }
        total_pts += pts.len();
        nm_rings.push(pts);
    }

    if nm_rings.is_empty() {
        return Ok(MultiPolygon(Vec::new()));
    }
    let bounds = Some([[Nm(min_x), Nm(min_y)], [Nm(max_x), Nm(max_y)]]);
    let (origin, use_i32) = combined_frame(bounds, None).unwrap();

    if use_i32 {
        let mut ov = Overlay::<i32>::new(total_pts);
        for ring in &nm_rings {
            ov.add_path_iter(
                ring.iter().map(|&[x, y]| {
                    IntPoint::new((x.0 - origin[0].0) as i32, (y.0 - origin[1].0) as i32)
                }),
                ShapeType::Subject,
            );
        }
        let shapes = ov.overlay(OverlayRule::Subject, fill);
        Ok(shapes_i32_to_geo(origin, shapes))
    } else {
        let mut ov = Overlay::<i64>::new(total_pts);
        for ring in &nm_rings {
            ov.add_path_iter(
                ring.iter().map(|&[x, y]| IntPoint::new(x.0, y.0)),
                ShapeType::Subject,
            );
        }
        let shapes = ov.overlay(OverlayRule::Subject, fill);
        Ok(shapes_i64_to_geo(shapes))
    }
}

/// Direct `1 nm` integer overlay of packed flat `f64` contour rings (`coordinates` + `ends`).
pub(crate) fn overlay_packed_mm(
    coordinates: &[[f64; 2]],
    ends: &[usize],
    fill: FillRule,
) -> Result<Vec<Vec<Vec<[f64; 2]>>>, ManufacturingError> {
    if ends.is_empty() || coordinates.is_empty() {
        return Ok(Vec::new());
    }
    let mut nm_coords = Vec::with_capacity(coordinates.len());
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    for &[x, y] in coordinates {
        let nx = Nm::from_mm(x).map_err(UnitsError::into_manufacturing_error)?;
        let ny = Nm::from_mm(y).map_err(UnitsError::into_manufacturing_error)?;
        min_x = min_x.min(nx.0);
        min_y = min_y.min(ny.0);
        max_x = max_x.max(nx.0);
        max_y = max_y.max(ny.0);
        nm_coords.push([nx, ny]);
    }
    let bounds = Some([[Nm(min_x), Nm(min_y)], [Nm(max_x), Nm(max_y)]]);
    let (origin, use_i32) = combined_frame(bounds, None).unwrap();

    let mut start = 0usize;
    if use_i32 {
        let mut ov = Overlay::<i32>::new(nm_coords.len());
        for &end in ends {
            let slice = &nm_coords[start..end];
            start = end;
            if slice.len() >= 3 {
                ov.add_path_iter(
                    slice.iter().map(|&[x, y]| {
                        IntPoint::new((x.0 - origin[0].0) as i32, (y.0 - origin[1].0) as i32)
                    }),
                    ShapeType::Subject,
                );
            }
        }
        let shapes = ov.overlay(OverlayRule::Subject, fill);
        Ok(shapes
            .into_iter()
            .map(|shape| {
                shape
                    .into_iter()
                    .map(|ring| {
                        ring.into_iter()
                            .map(|p| {
                                [
                                    Nm(origin[0].0 + i64::from(p.x)).to_mm(),
                                    Nm(origin[1].0 + i64::from(p.y)).to_mm(),
                                ]
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect())
    } else {
        let mut ov = Overlay::<i64>::new(nm_coords.len());
        for &end in ends {
            let slice = &nm_coords[start..end];
            start = end;
            if slice.len() >= 3 {
                ov.add_path_iter(
                    slice.iter().map(|&[x, y]| IntPoint::new(x.0, y.0)),
                    ShapeType::Subject,
                );
            }
        }
        let shapes = ov.overlay(OverlayRule::Subject, fill);
        Ok(shapes
            .into_iter()
            .map(|shape| {
                shape
                    .into_iter()
                    .map(|ring| {
                        ring.into_iter()
                            .map(|p| [Nm(p.x).to_mm(), Nm(p.y).to_mm()])
                            .collect()
                    })
                    .collect()
            })
            .collect())
    }
}

struct FlatNmRings {
    coords: Vec<[Nm; 2]>,
    ends: Vec<usize>,
    bounds: Option<[[Nm; 2]; 2]>,
}

fn flatten_geo_nm(mp: &MultiPolygon<f64>) -> Result<FlatNmRings, ManufacturingError> {
    if mp.0.is_empty() {
        return Ok(FlatNmRings {
            coords: Vec::new(),
            ends: Vec::new(),
            bounds: None,
        });
    }
    let est_pts: usize =
        mp.0.iter()
            .map(|p| p.exterior().0.len() + p.interiors().iter().map(|r| r.0.len()).sum::<usize>())
            .sum();
    let est_rings: usize = mp.0.iter().map(|p| 1 + p.interiors().len()).sum();
    let mut coords = Vec::with_capacity(est_pts);
    let mut ends = Vec::with_capacity(est_rings);
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;

    for poly in &mp.0 {
        for ring in std::iter::once(poly.exterior()).chain(poly.interiors()) {
            let start = coords.len();
            for c in &ring.0 {
                let nx = Nm::from_mm(c.x).map_err(UnitsError::into_manufacturing_error)?;
                let ny = Nm::from_mm(c.y).map_err(UnitsError::into_manufacturing_error)?;
                if coords.len() == start || coords[coords.len() - 1] != [nx, ny] {
                    coords.push([nx, ny]);
                }
            }
            while coords.len() - start >= 2 && coords[start] == coords[coords.len() - 1] {
                coords.pop();
            }
            if coords.len() - start >= 3 {
                for &[x, y] in &coords[start..] {
                    min_x = min_x.min(x.0);
                    min_y = min_y.min(y.0);
                    max_x = max_x.max(x.0);
                    max_y = max_y.max(y.0);
                }
                ends.push(coords.len());
            } else {
                coords.truncate(start);
            }
        }
    }
    let bounds = (!ends.is_empty()).then_some([[Nm(min_x), Nm(min_y)], [Nm(max_x), Nm(max_y)]]);
    Ok(FlatNmRings {
        coords,
        ends,
        bounds,
    })
}

fn bounds_disjoint(a: [[Nm; 2]; 2], b: [[Nm; 2]; 2]) -> bool {
    a[1][0].0 < b[0][0].0 || b[1][0].0 < a[0][0].0 || a[1][1].0 < b[0][1].0 || b[1][1].0 < a[0][1].0
}

fn feed_flat_i32(ov: &mut Overlay<i32>, flat: &FlatNmRings, origin: [Nm; 2], st: ShapeType) {
    let ox = origin[0].0;
    let oy = origin[1].0;
    let mut start = 0;
    for &end in &flat.ends {
        ov.add_path_iter(
            flat.coords[start..end]
                .iter()
                .map(|&[x, y]| IntPoint::new((x.0 - ox) as i32, (y.0 - oy) as i32)),
            st,
        );
        start = end;
    }
}

fn feed_flat_i64(ov: &mut Overlay<i64>, flat: &FlatNmRings, st: ShapeType) {
    let mut start = 0;
    for &end in &flat.ends {
        ov.add_path_iter(
            flat.coords[start..end]
                .iter()
                .map(|&[x, y]| IntPoint::new(x.0, y.0)),
            st,
        );
        start = end;
    }
}

fn shapes_i32_to_geo(origin: [Nm; 2], shapes: IntShapes<i32>) -> MultiPolygon<f64> {
    let ox = origin[0].0;
    let oy = origin[1].0;
    let mut polys = Vec::with_capacity(shapes.len());
    for shape in shapes {
        let mut rings = shape.into_iter().map(|ring| {
            let mut coords = Vec::with_capacity(ring.len() + 1);
            for p in ring {
                coords.push(Coord {
                    x: Nm(ox + i64::from(p.x)).to_mm(),
                    y: Nm(oy + i64::from(p.y)).to_mm(),
                });
            }
            if let Some(&first) = coords.first() {
                coords.push(first);
            }
            LineString(coords)
        });
        if let Some(exterior) = rings.next() {
            polys.push(Polygon::new(exterior, rings.collect()));
        }
    }
    MultiPolygon(polys)
}

fn shapes_i64_to_geo(shapes: Vec<Vec<Vec<IntPoint<i64>>>>) -> MultiPolygon<f64> {
    let mut polys = Vec::with_capacity(shapes.len());
    for shape in shapes {
        let mut rings = shape.into_iter().map(|ring| {
            let mut coords = Vec::with_capacity(ring.len() + 1);
            for p in ring {
                coords.push(Coord {
                    x: Nm(p.x).to_mm(),
                    y: Nm(p.y).to_mm(),
                });
            }
            if let Some(&first) = coords.first() {
                coords.push(first);
            }
            LineString(coords)
        });
        if let Some(exterior) = rings.next() {
            polys.push(Polygon::new(exterior, rings.collect()));
        }
    }
    MultiPolygon(polys)
}

/// Single-graph `(a \ b, a ∩ b)` on `MultiPolygon<f64>` using native `1 nm` `Overlay`.
pub(crate) fn split_geo(
    a: &MultiPolygon<f64>,
    b: &MultiPolygon<f64>,
) -> Result<(MultiPolygon<f64>, MultiPolygon<f64>), ManufacturingError> {
    if a.0.is_empty() {
        return Ok((MultiPolygon(Vec::new()), MultiPolygon(Vec::new())));
    }
    if b.0.is_empty() {
        return Ok((a.clone(), MultiPolygon(Vec::new())));
    }
    let flat_a = flatten_geo_nm(a)?;
    let Some(ba) = flat_a.bounds else {
        return Ok((MultiPolygon(Vec::new()), MultiPolygon(Vec::new())));
    };
    let flat_b = flatten_geo_nm(b)?;
    let Some(bb) = flat_b.bounds else {
        return Ok((a.clone(), MultiPolygon(Vec::new())));
    };
    if bounds_disjoint(ba, bb) {
        return Ok((a.clone(), MultiPolygon(Vec::new())));
    }
    let (origin, use_i32) = combined_frame(Some(ba), Some(bb)).unwrap();
    let cap = flat_a.coords.len() + flat_b.coords.len();
    if use_i32 {
        let mut ov = Overlay::<i32>::new(cap);
        feed_flat_i32(&mut ov, &flat_a, origin, ShapeType::Subject);
        feed_flat_i32(&mut ov, &flat_b, origin, ShapeType::Clip);
        match ov.build_graph_view(FillRule::EvenOdd) {
            Some(graph) => {
                let mut buf = Default::default();
                let diff = graph.extract_shapes(OverlayRule::Difference, &mut buf);
                let inter = graph.extract_shapes(OverlayRule::Intersect, &mut buf);
                Ok((
                    shapes_i32_to_geo(origin, diff),
                    shapes_i32_to_geo(origin, inter),
                ))
            }
            None => Ok((MultiPolygon(Vec::new()), MultiPolygon(Vec::new()))),
        }
    } else {
        let mut ov = Overlay::<i64>::new(cap);
        feed_flat_i64(&mut ov, &flat_a, ShapeType::Subject);
        feed_flat_i64(&mut ov, &flat_b, ShapeType::Clip);
        match ov.build_graph_view(FillRule::EvenOdd) {
            Some(graph) => {
                let mut buf = Default::default();
                let diff = graph.extract_shapes(OverlayRule::Difference, &mut buf);
                let inter = graph.extract_shapes(OverlayRule::Intersect, &mut buf);
                Ok((shapes_i64_to_geo(diff), shapes_i64_to_geo(inter)))
            }
            None => Ok((MultiPolygon(Vec::new()), MultiPolygon(Vec::new()))),
        }
    }
}

/// Native `1 nm` Boolean operation (`Union`, `Intersect`, `Difference`) on `MultiPolygon<f64>`.
pub(crate) fn boolean_geo(
    a: &MultiPolygon<f64>,
    b: &MultiPolygon<f64>,
    rule: OverlayRule,
) -> Result<MultiPolygon<f64>, ManufacturingError> {
    if a.0.is_empty() && matches!(rule, OverlayRule::Intersect | OverlayRule::Difference) {
        return Ok(MultiPolygon(Vec::new()));
    }
    if b.0.is_empty() && rule == OverlayRule::Intersect {
        return Ok(MultiPolygon(Vec::new()));
    }
    let flat_a = flatten_geo_nm(a)?;
    let flat_b = flatten_geo_nm(b)?;
    if let (Some(ba), Some(bb)) = (flat_a.bounds, flat_b.bounds)
        && bounds_disjoint(ba, bb)
    {
        if rule == OverlayRule::Intersect {
            return Ok(MultiPolygon(Vec::new()));
        }
        if rule == OverlayRule::Difference {
            return Ok(a.clone());
        }
    }
    let (origin, use_i32) = match combined_frame(flat_a.bounds, flat_b.bounds) {
        Some(frame) => frame,
        None => return Ok(MultiPolygon(Vec::new())),
    };
    let cap = flat_a.coords.len() + flat_b.coords.len();
    if use_i32 {
        let mut ov = Overlay::<i32>::new_custom(cap, IntOverlayOptions::default(), Solver::AUTO);
        feed_flat_i32(&mut ov, &flat_a, origin, ShapeType::Subject);
        feed_flat_i32(&mut ov, &flat_b, origin, ShapeType::Clip);
        let shapes = ov.overlay(rule, FillRule::EvenOdd);
        Ok(shapes_i32_to_geo(origin, shapes))
    } else {
        let mut ov = Overlay::<i64>::new_custom(cap, IntOverlayOptions::default(), Solver::AUTO);
        feed_flat_i64(&mut ov, &flat_a, ShapeType::Subject);
        feed_flat_i64(&mut ov, &flat_b, ShapeType::Clip);
        let shapes = ov.overlay(rule, FillRule::EvenOdd);
        Ok(shapes_i64_to_geo(shapes))
    }
}

/// Native `1 nm` `subject \ clip_rings` with `FillRule::NonZero` and serial solver
/// (replaces `FloatOverlay` in Arachne `material_outside_capsules`).
pub(crate) fn difference_with_nonzero_clips_mm(
    subject_rings: &[Vec<[f64; 2]>],
    clip_rings: &[Vec<[f64; 2]>],
) -> Result<MultiPolygon<f64>, ManufacturingError> {
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    let mut total_pts = 0usize;

    let convert = |src: &[Vec<[f64; 2]>],
                   min_x: &mut i64,
                   min_y: &mut i64,
                   max_x: &mut i64,
                   max_y: &mut i64,
                   total_pts: &mut usize|
     -> Result<Vec<Vec<[Nm; 2]>>, ManufacturingError> {
        let mut out = Vec::with_capacity(src.len());
        for ring in src {
            let mut pts = Vec::with_capacity(ring.len());
            for &[x, y] in ring {
                let nx = Nm::from_mm(x).map_err(UnitsError::into_manufacturing_error)?;
                let ny = Nm::from_mm(y).map_err(UnitsError::into_manufacturing_error)?;
                if pts.last() != Some(&[nx, ny]) {
                    pts.push([nx, ny]);
                }
            }
            while pts.len() >= 2 && pts.first() == pts.last() {
                pts.pop();
            }
            if pts.len() < 3 {
                continue;
            }
            for &[x, y] in &pts {
                *min_x = (*min_x).min(x.0);
                *min_y = (*min_y).min(y.0);
                *max_x = (*max_x).max(x.0);
                *max_y = (*max_y).max(y.0);
            }
            *total_pts += pts.len();
            out.push(pts);
        }
        Ok(out)
    };

    let subj = convert(
        subject_rings,
        &mut min_x,
        &mut min_y,
        &mut max_x,
        &mut max_y,
        &mut total_pts,
    )?;
    if subj.is_empty() {
        return Ok(MultiPolygon(Vec::new()));
    }
    let clips = convert(
        clip_rings,
        &mut min_x,
        &mut min_y,
        &mut max_x,
        &mut max_y,
        &mut total_pts,
    )?;

    let bounds = Some([[Nm(min_x), Nm(min_y)], [Nm(max_x), Nm(max_y)]]);
    let (origin, use_i32) = combined_frame(bounds, None).unwrap();
    let serial = Solver {
        multithreading: None,
        ..Solver::AUTO
    };

    if use_i32 {
        let mut ov = Overlay::<i32>::new_custom(total_pts, IntOverlayOptions::default(), serial);
        for ring in &subj {
            ov.add_path_iter(
                ring.iter().map(|&[x, y]| {
                    IntPoint::new((x.0 - origin[0].0) as i32, (y.0 - origin[1].0) as i32)
                }),
                ShapeType::Subject,
            );
        }
        for ring in &clips {
            ov.add_path_iter(
                ring.iter().map(|&[x, y]| {
                    IntPoint::new((x.0 - origin[0].0) as i32, (y.0 - origin[1].0) as i32)
                }),
                ShapeType::Clip,
            );
        }
        let shapes = ov.overlay(OverlayRule::Difference, FillRule::NonZero);
        Ok(shapes_i32_to_geo(origin, shapes))
    } else {
        let mut ov = Overlay::<i64>::new_custom(total_pts, IntOverlayOptions::default(), serial);
        for ring in &subj {
            ov.add_path_iter(
                ring.iter().map(|&[x, y]| IntPoint::new(x.0, y.0)),
                ShapeType::Subject,
            );
        }
        for ring in &clips {
            ov.add_path_iter(
                ring.iter().map(|&[x, y]| IntPoint::new(x.0, y.0)),
                ShapeType::Clip,
            );
        }
        let shapes = ov.overlay(OverlayRule::Difference, FillRule::NonZero);
        Ok(shapes_i64_to_geo(shapes))
    }
}

fn combined_frame(a: Option<[[Nm; 2]; 2]>, b: Option<[[Nm; 2]; 2]>) -> Option<([Nm; 2], bool)> {
    let [lo, hi] = match (a, b) {
        (Some(ba), Some(bb)) => [
            [
                Nm(ba[0][0].0.min(bb[0][0].0)),
                Nm(ba[0][1].0.min(bb[0][1].0)),
            ],
            [
                Nm(ba[1][0].0.max(bb[1][0].0)),
                Nm(ba[1][1].0.max(bb[1][1].0)),
            ],
        ],
        (Some(ba), None) => ba,
        (None, Some(bb)) => bb,
        (None, None) => return None,
    };
    let ox = lo[0].0 + ((hi[0].0 - lo[0].0) / 2);
    let oy = lo[1].0 + ((hi[1].0 - lo[1].0) / 2);
    let use_i32 = (lo[0].0 - ox) >= i64::from(OVERLAY_I30_MIN)
        && (hi[0].0 - ox) <= i64::from(OVERLAY_I30_MAX)
        && (lo[1].0 - oy) >= i64::from(OVERLAY_I30_MIN)
        && (hi[1].0 - oy) <= i64::from(OVERLAY_I30_MAX);
    Some(([Nm(ox), Nm(oy)], use_i32))
}

#[cfg(test)]
fn feed_arena_i32(
    ov: &mut Overlay<i32>,
    arena: &RegionArena,
    origin: [Nm; 2],
    shape_type: ShapeType,
) {
    let dx = arena.origin[0].0 - origin[0].0;
    let dy = arena.origin[1].0 - origin[1].0;
    for r in 0..arena.ring_count() {
        let range = arena.ring_points_range(r);
        if arena.xy_wide.is_empty() {
            ov.add_path_iter(
                arena.xy[range].iter().map(|&[lx, ly]| {
                    IntPoint::new((i64::from(lx) + dx) as i32, (i64::from(ly) + dy) as i32)
                }),
                shape_type,
            );
        } else {
            ov.add_path_iter(
                arena.xy_wide[range].iter().map(|&[x, y]| {
                    IntPoint::new((x - origin[0].0) as i32, (y - origin[1].0) as i32)
                }),
                shape_type,
            );
        }
    }
}

#[cfg(test)]
fn feed_arena_i64(ov: &mut Overlay<i64>, arena: &RegionArena, shape_type: ShapeType) {
    for r in 0..arena.ring_count() {
        ov.add_path_iter(
            arena
                .ring_points_nm(r)
                .map(|[x, y]| IntPoint::new(x.0, y.0)),
            shape_type,
        );
    }
}

#[cfg(test)]
fn shapes_i32_to_arena(
    origin: [Nm; 2],
    shapes: IntShapes<i32>,
) -> Result<RegionArena, ManufacturingError> {
    let polys: Vec<Vec<Vec<[i32; 2]>>> = shapes
        .into_iter()
        .map(|shape| {
            shape
                .into_iter()
                .filter(|ring| ring.len() >= 3)
                .map(|ring| ring.into_iter().map(|p| [p.x, p.y]).collect())
                .collect()
        })
        .filter(|rings: &Vec<Vec<[i32; 2]>>| !rings.is_empty())
        .collect();
    RegionArena::from_local_i32_polygons(origin, &polys)
}

#[cfg(test)]
fn shapes_i64_to_arena(shapes: IntShapes<i64>) -> Result<RegionArena, ManufacturingError> {
    let polys: Vec<Vec<Vec<[Nm; 2]>>> = shapes
        .into_iter()
        .map(|shape| {
            shape
                .into_iter()
                .filter(|ring| ring.len() >= 3)
                .map(|ring| ring.into_iter().map(|p| [Nm(p.x), Nm(p.y)]).collect())
                .collect()
        })
        .filter(|rings: &Vec<Vec<[Nm; 2]>>| !rings.is_empty())
        .collect();
    RegionArena::from_nm_polygons(&polys)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_overlay_i32_and_i64_match_exact_geometry() {
        let a = RegionArena::from_mm_polygons(&[vec![vec![
            [0.0, 0.0],
            [10.0, 0.0],
            [10.0, 10.0],
            [0.0, 10.0],
        ]]])
        .unwrap();
        let b = RegionArena::from_mm_polygons(&[vec![vec![
            [5.0, 0.0],
            [15.0, 0.0],
            [15.0, 10.0],
            [5.0, 10.0],
        ]]])
        .unwrap();
        let (diff, inter) = split_arenas(&a, &b, FillRule::EvenOdd).unwrap();
        assert!((diff.area_mm2() - 50.0).abs() < 1e-12);
        assert!((inter.area_mm2() - 50.0).abs() < 1e-12);

        // Multi-meter build (> 2^30 nm half-span) automatically dispatches to Overlay<i64>.
        let big_a = RegionArena::from_nm_polygons(&[vec![vec![
            [Nm(0), Nm(0)],
            [Nm(3_000_000_000), Nm(0)],
            [Nm(3_000_000_000), Nm(1_000_000_000)],
            [Nm(0), Nm(1_000_000_000)],
        ]]])
        .unwrap();
        let big_b = RegionArena::from_nm_polygons(&[vec![vec![
            [Nm(1_000_000_000), Nm(0)],
            [Nm(4_000_000_000), Nm(0)],
            [Nm(4_000_000_000), Nm(1_000_000_000)],
            [Nm(1_000_000_000), Nm(1_000_000_000)],
        ]]])
        .unwrap();
        assert!(!big_a.is_safe_i30());
        let inter_big = overlay_arenas(
            &big_a,
            Some(&big_b),
            OverlayRule::Intersect,
            FillRule::EvenOdd,
            Solver::AUTO,
        )
        .unwrap();
        // Overlap is 2m x 1m = 2_000_000 mm^2 exact!
        assert!((inter_big.area_mm2() - 2_000_000.0).abs() < 1e-6);
    }
}
