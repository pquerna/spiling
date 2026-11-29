// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Independent full-bead material checks after the emitted/path bijection.
use super::{cancelled, failed, project_xyz6_point_mm};
use geo::{
    Area, BooleanOps, Contains, Coord, Distance, Euclidean, Line, LineString, MultiPolygon, Point,
    Polygon,
};
use spiling_contracts::manufacturing::*;
use spiling_geometry::{GeometryWorkBudget, PlanarCapsuleClearancePolicy, SectionLoopMm};
use std::sync::atomic::AtomicBool;

fn ring(points: &[[f64; 2]]) -> LineString<f64> {
    LineString(points.iter().map(|p| Coord { x: p[0], y: p[1] }).collect())
}
fn material(domain: &ResolvedMaterialDomain) -> MultiPolygon<f64> {
    MultiPolygon(
        domain
            .polygons
            .iter()
            .map(|p| {
                Polygon::new(
                    ring(&p.exterior_mm),
                    p.holes_mm.iter().map(|r| ring(r)).collect(),
                )
            })
            .collect(),
    )
}
fn loops(domain: &ResolvedMaterialDomain) -> Vec<SectionLoopMm> {
    domain
        .polygons
        .iter()
        .flat_map(|p| {
            std::iter::once((false, &p.exterior_mm)).chain(p.holes_mm.iter().map(|r| (true, r)))
        })
        .map(|(is_hole, r)| SectionLoopMm {
            is_hole,
            points_mm: r.iter().map(|p| [p[0], p[1], 0.0]).collect(),
        })
        .collect()
}

pub(super) fn verify(
    plan: &NormalizedPrintPlan,
    charged: &mut usize,
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    if plan.material_domains.is_empty() {
        return Ok(());
    }
    // Verification work is counted for cancellation, not capped (ADR009).
    let mut work = GeometryWorkBudget::monitored();
    let outcome = (|| {
        struct BoundarySegment {
            a: [f64; 2],
            b: [f64; 2],
            min_x: f64,
            max_x: f64,
            min_y: f64,
            max_y: f64,
        }
        struct DomainData<'a> {
            domain: &'a ResolvedMaterialDomain,
            material: MultiPolygon<f64>,
            bounds: Option<[[f64; 2]; 2]>,
            segments: Vec<BoundarySegment>,
        }
        let domain_loops: Vec<Vec<SectionLoopMm>> =
            plan.material_domains.iter().map(loops).collect();
        let domains: Vec<DomainData<'_>> = plan
            .material_domains
            .iter()
            .map(|d| {
                let mat = material(d);
                let mut bounds: Option<[[f64; 2]; 2]> = None;
                let mut segments = Vec::new();
                for p in &mat.0 {
                    for r in std::iter::once(p.exterior()).chain(p.interiors()) {
                        for seg in r.lines() {
                            let a = [seg.start.x, seg.start.y];
                            let b = [seg.end.x, seg.end.y];
                            let min_x = a[0].min(b[0]);
                            let max_x = a[0].max(b[0]);
                            let min_y = a[1].min(b[1]);
                            let max_y = a[1].max(b[1]);
                            bounds = Some(match bounds {
                                None => [[min_x, min_y], [max_x, max_y]],
                                Some([lo, hi]) => [
                                    [lo[0].min(min_x), lo[1].min(min_y)],
                                    [hi[0].max(max_x), hi[1].max(max_y)],
                                ],
                            });
                            segments.push(BoundarySegment {
                                a,
                                b,
                                min_x,
                                max_x,
                                min_y,
                                max_y,
                            });
                        }
                    }
                }
                DomainData {
                    domain: d,
                    material: mat,
                    bounds,
                    segments,
                }
            })
            .collect();
        let prepared_forbidden: Vec<spiling_geometry::PreparedPlanarForbidden<'_>> = domain_loops
            .iter()
            .map(|forbidden| {
                spiling_geometry::prepare_planar_forbidden(forbidden, &mut work, cancel).map_err(
                    |e| {
                        ManufacturingError::new(
                            match e.code {
                                spiling_contracts::geometry::GeometryErrorCode::Cancelled => {
                                    ManufacturingErrorCode::Cancelled
                                }
                                spiling_contracts::geometry::GeometryErrorCode::ResourceLimit => {
                                    ManufacturingErrorCode::ResourceLimit
                                }
                                _ => ManufacturingErrorCode::VerificationFailed,
                            },
                            format!("invalid forbidden material domain: {e}"),
                        )
                    },
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (i, a) in domains.iter().enumerate() {
            for b in &domains[..i] {
                cancelled(cancel)?;
                if a.domain.physical_z_mm[0] >= b.domain.physical_z_mm[1]
                    || b.domain.physical_z_mm[0] >= a.domain.physical_z_mm[1]
                {
                    continue;
                }
                let count = |d: &ResolvedMaterialDomain| {
                    d.polygons
                        .iter()
                        .map(|p| {
                            p.exterior_mm.len() + p.holes_mm.iter().map(Vec::len).sum::<usize>()
                        })
                        .sum::<usize>()
                };
                let pairs = count(a.domain)
                    .checked_mul(count(b.domain))
                    .ok_or_else(|| failed("material verification work overflow"))?;
                *charged = charged.checked_add(pairs).ok_or_else(|| {
                    ManufacturingError::new(
                        ManufacturingErrorCode::ResourceLimit,
                        "material verification work budget exceeded",
                    )
                })?;
                let xy_overlap = match (a.bounds, b.bounds) {
                    (Some([alo, ahi]), Some([blo, bhi])) => {
                        alo[0] < bhi[0] && blo[0] < ahi[0] && alo[1] < bhi[1] && blo[1] < ahi[1]
                    }
                    _ => false,
                };
                if xy_overlap
                    && a.domain.physical_z_mm[0] < b.domain.physical_z_mm[1]
                    && b.domain.physical_z_mm[0] < a.domain.physical_z_mm[1]
                    && a.material.intersection(&b.material).unsigned_area() > 0.0
                {
                    return Err(failed("material domains overlap in positive volume"));
                }
            }
        }
        let layer_results: Vec<Result<(usize, u64), ManufacturingError>> = {
            use rayon::prelude::*;
            plan.layers
                .par_iter()
                .map(|layer| {
                    let mut layer_charged = 0usize;
                    let mut layer_work = GeometryWorkBudget::monitored();
                    for path in &layer.paths {
                        cancelled(cancel)?;
                        let reference = path.material_domain.ok_or_else(|| {
                            failed("constructed actual bead has no material domain")
                        })?;
                        let snap = |v: f64| {
                            spiling_contracts::units::Nm::from_mm(v)
                                .map(spiling_contracts::units::Nm::to_mm)
                                .unwrap_or(v)
                        };
                        let own = domains
                            .iter()
                            .find(|entry| {
                                let lo = entry.domain.physical_z_mm[0];
                                let hi = entry.domain.physical_z_mm[1];
                                entry.domain.reference == reference
                                    && ((lo <= path.physical_z_mm[0]
                                        && hi >= path.physical_z_mm[1])
                                        || (snap(lo) <= path.physical_z_mm[0]
                                            && snap(hi) >= path.physical_z_mm[1]))
                            })
                            .ok_or_else(|| {
                                failed("actual bead has no complete physical material owner")
                            })?;
                        let active_others: Vec<usize> = domains
                            .iter()
                            .enumerate()
                            .filter_map(|(idx, entry)| {
                                let lo = snap(entry.domain.physical_z_mm[0]);
                                let hi = snap(entry.domain.physical_z_mm[1]);
                                (entry.domain.reference != own.domain.reference
                                    && lo < path.physical_z_mm[1]
                                    && hi > path.physical_z_mm[0])
                                    .then_some(idx)
                            })
                            .collect();
                        for edge in path.checked_edges()? {
                            let points = [
                                project_xyz6_point_mm(edge.points_mm[0])?,
                                project_xyz6_point_mm(edge.points_mm[1])?,
                            ];
                            let xy = points.map(|p| [p[0], p[1]]);
                            let line = Line::new(Coord::from(xy[0]), Coord::from(xy[1]));
                            if !own.material.contains(&Point::from(line.start))
                                || !own.material.contains(&Point::from(line.end))
                            {
                                return Err(failed(
                                    "actual bead leaves its assigned material domain",
                                ));
                            }
                            let required_clearance = edge.width_mm * 0.5
                                + program_coordinates::MAX_BEAD_COMMAND_LATERAL_ERROR_MM;
                            let threshold = required_clearance - plan.offset_tolerance_mm;
                            let margin = if threshold > 0.0 {
                                threshold.next_up()
                            } else {
                                0.0
                            };
                            let line_min_x = xy[0][0].min(xy[1][0]);
                            let line_max_x = xy[0][0].max(xy[1][0]);
                            let line_min_y = xy[0][1].min(xy[1][1]);
                            let line_max_y = xy[0][1].max(xy[1][1]);
                            layer_charged = layer_charged
                                .checked_add(own.segments.len())
                                .ok_or_else(|| {
                                    ManufacturingError::new(
                                        ManufacturingErrorCode::ResourceLimit,
                                        "material verification boundary budget exceeded",
                                    )
                                })?;
                            cancelled(cancel)?;
                            if threshold > 0.0 {
                                for seg in &own.segments {
                                    if seg.max_x < line_min_x - margin
                                        || line_max_x < seg.min_x - margin
                                        || seg.max_y < line_min_y - margin
                                        || line_max_y < seg.min_y - margin
                                    {
                                        continue;
                                    }
                                    let boundary =
                                        Line::new(Coord::from(seg.a), Coord::from(seg.b));
                                    if Euclidean.distance(&line, &boundary)
                                        + plan.offset_tolerance_mm
                                        < required_clearance
                                    {
                                        return Err(failed(
                                            "full actual bead enters a protected void or leaves its material domain",
                                        ));
                                    }
                                }
                            }
                            // Native boundary approximation cannot authorize extrusion into
                            // another owned volume. Its complete filled material is forbidden.
                            if !active_others.is_empty() {
                                let endpoint_error =
                                    points.iter().try_fold(0.0f64, |bound, p| {
                                        Ok::<_, ManufacturingError>(
                                            bound.max(
                                                program_coordinates::xyz6_coordinate_error_mm(
                                                    p[0],
                                                )?
                                                .hypot(
                                                    program_coordinates::xyz6_coordinate_error_mm(
                                                        p[1],
                                                    )?,
                                                )
                                                .next_up(),
                                            ),
                                        )
                                    })?;
                                let policy = PlanarCapsuleClearancePolicy {
                                    radius_mm: edge.width_mm * 0.5,
                                    required_gap_mm: 0.0,
                                    endpoint_error_mm: endpoint_error,
                                };
                                for &other_idx in &active_others {
                                    let other = domains[other_idx].domain;
                                    spiling_geometry::prove_planar_capsule_clearance_prepared(
                                        xy,
                                        &prepared_forbidden[other_idx],
                                        policy,
                                        &mut layer_work,
                                        cancel,
                                    )
                                    .map_err(|e| {
                                        ManufacturingError::new(
                                            match e.code {
                                                spiling_contracts::geometry::GeometryErrorCode::Cancelled => {
                                                    ManufacturingErrorCode::Cancelled
                                                }
                                                spiling_contracts::geometry::GeometryErrorCode::ResourceLimit => {
                                                    ManufacturingErrorCode::ResourceLimit
                                                }
                                                _ => ManufacturingErrorCode::VerificationFailed,
                                            },
                                            format!(
                                                "actual {:?} bead {xy:?} width={} intrudes into {:?} material: {e}",
                                                own.domain.reference.role,
                                                edge.width_mm,
                                                other.reference.role
                                            ),
                                        )
                                    })?;
                                }
                            }
                        }
                    }
                    Ok((layer_charged, layer_work.consumed()))
                })
                .collect()
        };
        let mut total_layer_work = 0u64;
        for result in layer_results {
            let (layer_charged, layer_work) = result?;
            *charged = charged.checked_add(layer_charged).ok_or_else(|| {
                ManufacturingError::new(
                    ManufacturingErrorCode::ResourceLimit,
                    "material verification boundary budget exceeded",
                )
            })?;
            total_layer_work = total_layer_work.saturating_add(layer_work);
        }
        *charged = charged.saturating_add(total_layer_work as usize);
        Ok(())
    })();
    *charged += work.consumed() as usize;
    outcome
}
