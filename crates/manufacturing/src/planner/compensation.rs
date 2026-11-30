// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Deterministic dimensional fit & thermal shrinkage compensation applied to
//! sliced material sections before wall, skin, infill, support and adhesion
//! construction:
//!
//! 1. Uniform XY polymer shrinkage scaling around the plate footprint centroid
//!    (refused if scaling would leave the printer build envelope).
//! 2. Radial small-bore compensation on interior hole rings up to
//!    `small_hole_max_diameter_mm` (guarded against breaching the outer wall).
//! 3. Layer-0 elephant's foot inward inset on outer boundaries, protected by a
//!    thin-feature survival guard so narrow features never disappear.

use super::boolean::int_overlay::boolean_geo;
use super::region::offset_admitted;
use super::{NativeSurfaceSpan, SectionSpan, boolean_budget};
use crate::{check_cancel, error};
use geo::{Area, BoundingRect, Coord, LineString, MultiPolygon, Polygon};
use i_overlay::core::overlay_rule::OverlayRule;
use spiling_contracts::manufacturing::*;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(super) fn apply(
    sections: &mut Vec<SectionSpan>,
    schedule: &[super::LayerElevation],
    already_compensated: usize,
    intent: &ManufacturingIntent,
    face_rules: &mut super::face_rules::ResolvedFaceRules,
    native_surfaces: &[NativeSurfaceSpan],
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    let comp = intent.recipe.compensation;
    let has_xy_comp = (comp.xy_scale_factor - 1.0).abs() > 1e-12
        || comp.hole_compensation_mm.abs() > 1e-12
        || comp.elephant_foot_mm > 0.0
        || !face_rules.bore_fits.is_empty();
    if !has_xy_comp || already_compensated >= sections.len() {
        return Ok(());
    }
    if matches!(intent.printer.workflow, JobWorkflow::FixedDualMarlin { .. }) {
        return Err(error(
            ManufacturingErrorCode::UnsupportedGeometry,
            "dimensional compensation and bore-fit rules are not supported on fixed dual-extruder workflows",
        ));
    }
    if !native_surfaces.is_empty() {
        return Err(error(
            ManufacturingErrorCode::UnsupportedGeometry,
            "dimensional compensation and bore-fit rules cannot be combined with active surface finish overlays",
        ));
    }

    // 1. Uniform XY polymer shrinkage scaling around global material centroid.
    if (comp.xy_scale_factor - 1.0).abs() > 1e-12
        && let Some(([cx, cy], factor)) = scale_xy(
            sections,
            already_compensated,
            comp.xy_scale_factor,
            &intent.printer,
            cancel,
        )?
    {
        // Keep all resolved semantic face rules in the exact XY-scaled frame so
        // BoreFit matching, SeamAvoidZone, IronTop, SupportFree, and Reinforce
        // stay aligned when xy_scale_factor != 1.0.
        if already_compensated == 0 {
            let map_xy = |x: f64, y: f64| [cx + (x - cx) * factor, cy + (y - cy) * factor];
            for bore in &mut face_rules.bore_fits {
                bore.center_xy_mm = map_xy(bore.center_xy_mm[0], bore.center_xy_mm[1]);
                bore.radius_mm *= factor;
            }
            for zone in &mut face_rules.seam_avoid_zones {
                zone.bounds_xy_mm[0] = map_xy(zone.bounds_xy_mm[0][0], zone.bounds_xy_mm[0][1]);
                zone.bounds_xy_mm[1] = map_xy(zone.bounds_xy_mm[1][0], zone.bounds_xy_mm[1][1]);
            }
            let scale_aabb_xy = |b: &mut spiling_contracts::geometry::AabbMm| {
                let lo = map_xy(b.min[0], b.min[1]);
                let hi = map_xy(b.max[0], b.max[1]);
                b.min[0] = lo[0];
                b.min[1] = lo[1];
                b.max[0] = hi[0];
                b.max[1] = hi[1];
            };
            for b in &mut face_rules.iron_top_boxes {
                scale_aabb_xy(b);
            }
            for b in &mut face_rules.support_free_boxes {
                scale_aabb_xy(b);
            }
            for t in &mut face_rules.reinforce_targets {
                scale_aabb_xy(&mut t.bounds_mm);
            }
        }
    }

    // 2. Small vertical bore radial compensation on interior hole rings, with
    //    targeted semantic `BoreFit` rules overriding the global small-bore delta
    //    on matching analytic bores within the face's Z interval.
    if comp.hole_compensation_mm.abs() > 1e-12 || !face_rules.bore_fits.is_empty() {
        for span in sections[already_compensated..].iter_mut() {
            check_cancel(cancel)?;
            if span.material.0.is_empty() {
                continue;
            }
            if !span.material.0.iter().any(|p| !p.interiors().is_empty()) {
                continue;
            }
            let span_z_mm = schedule
                .get(span.start as usize)
                .zip(schedule.get((span.end as usize).saturating_sub(1)))
                .map(|(lo, hi)| [lo.lower_z, hi.z])
                .unwrap_or([0.0, f64::INFINITY]);
            let updated = compensate_holes(
                &span.material,
                span_z_mm,
                comp.hole_compensation_mm,
                comp.small_hole_max_diameter_mm,
                &face_rules.bore_fits,
                cancel,
            )?;
            span.material = Arc::new(updated);
        }
    }

    // 3. Layer-0 elephant's foot inward inset with thin-feature survival guard.
    if already_compensated == 0
        && comp.elephant_foot_mm > 0.0
        && let Some(first_idx) = sections.iter().position(|s| s.start == 0)
        && !sections[first_idx].material.0.is_empty()
    {
        if sections[first_idx].end > 1 {
            let mut rest = sections[first_idx].clone();
            rest.start = 1;
            sections[first_idx].end = 1;
            sections.insert(first_idx + 1, rest);
        }
        let eroded =
            apply_elephant_foot(&sections[first_idx].material, comp.elephant_foot_mm, cancel)?;
        sections[first_idx].material = Arc::new(eroded);
    }

    // Keep source_area_mm2 and process_domains consistent with the compensated
    // material sections so regional ownership accounting remains exact.
    for span in sections[already_compensated..].iter_mut() {
        check_cancel(cancel)?;
        let mat = span.material.as_ref();
        span.source_area_mm2 = mat.unsigned_area();
        if span.process_domains.len() == 1 {
            span.process_domains[0].material = Arc::clone(&span.material);
        } else {
            for domain in &mut span.process_domains {
                boolean_budget(domain.material.as_ref(), mat, cancel)?;
                domain.material = Arc::new(boolean_geo(
                    domain.material.as_ref(),
                    mat,
                    OverlayRule::Intersect,
                )?);
            }
        }
    }

    Ok(())
}

fn scale_xy(
    sections: &mut [SectionSpan],
    start: usize,
    factor: f64,
    printer: &PrinterSpecification,
    cancel: &AtomicBool,
) -> Result<Option<([f64; 2], f64)>, ManufacturingError> {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for span in sections.iter() {
        if let Some(rect) = span.material.bounding_rect() {
            min_x = min_x.min(rect.min().x);
            max_x = max_x.max(rect.max().x);
            min_y = min_y.min(rect.min().y);
            max_y = max_y.max(rect.max().y);
        }
    }
    if !min_x.is_finite() {
        return Ok(None);
    }
    let cx = 0.5 * (min_x + max_x);
    let cy = 0.5 * (min_y + max_y);
    let sx_min = cx + (min_x - cx) * factor;
    let sx_max = cx + (max_x - cx) * factor;
    let sy_min = cy + (min_y - cy) * factor;
    let sy_max = cy + (max_y - cy) * factor;
    let env = &printer.build_envelope;
    if sx_min < env.min[0] || sx_max > env.max[0] || sy_min < env.min[1] || sy_max > env.max[1] {
        return Err(error(
            ManufacturingErrorCode::UnsupportedGeometry,
            "XY shrinkage compensation scales material outside the printer build envelope",
        ));
    }
    let map_ring = |ring: &LineString<f64>| {
        LineString(
            ring.0
                .iter()
                .map(|c| Coord {
                    x: cx + (c.x - cx) * factor,
                    y: cy + (c.y - cy) * factor,
                })
                .collect(),
        )
    };
    for span in sections[start..].iter_mut() {
        check_cancel(cancel)?;
        if span.material.0.is_empty() {
            continue;
        }
        let scaled = MultiPolygon(
            span.material
                .0
                .iter()
                .map(|poly| {
                    Polygon::new(
                        map_ring(poly.exterior()),
                        poly.interiors().iter().map(map_ring).collect(),
                    )
                })
                .collect(),
        );
        span.material = Arc::new(scaled);
        for domain in &mut span.process_domains {
            let scaled_dom = MultiPolygon(
                domain
                    .material
                    .0
                    .iter()
                    .map(|poly| {
                        Polygon::new(
                            map_ring(poly.exterior()),
                            poly.interiors().iter().map(map_ring).collect(),
                        )
                    })
                    .collect(),
            );
            domain.material = Arc::new(scaled_dom);
        }
    }
    Ok(Some(([cx, cy], factor)))
}

fn compensate_holes(
    material: &MultiPolygon<f64>,
    span_z_mm: [f64; 2],
    default_delta_mm: f64,
    max_diameter_mm: f64,
    bore_fits: &[super::face_rules::BoreFitTarget],
    cancel: &AtomicBool,
) -> Result<MultiPolygon<f64>, ManufacturingError> {
    let mut out = Vec::with_capacity(material.0.len());
    for poly in &material.0 {
        check_cancel(cancel)?;
        if poly.interiors().is_empty() {
            out.push(poly.clone());
            continue;
        }
        let base_area = poly.unsigned_area();
        let mut current = MultiPolygon(vec![poly.clone()]);
        for hole in poly.interiors() {
            check_cancel(cancel)?;
            let Some(rect) = hole.bounding_rect() else {
                continue;
            };
            let cx = 0.5 * (rect.min().x + rect.max().x);
            let cy = 0.5 * (rect.min().y + rect.max().y);
            let diameter = rect.width().max(rect.height());
            let radius = 0.5 * diameter;
            let matched_bore = bore_fits.iter().find(|b| {
                let z_overlaps =
                    span_z_mm[1] >= b.z_mm[0] - 0.05 && span_z_mm[0] <= b.z_mm[1] + 0.05;
                let d_center = (cx - b.center_xy_mm[0]).hypot(cy - b.center_xy_mm[1]);
                let d_radius = (radius - b.radius_mm).abs();
                z_overlaps
                    && d_center <= (0.5 + 0.15 * b.radius_mm)
                    && d_radius <= (0.5 + 0.15 * b.radius_mm)
            });
            let delta_mm = if let Some(bore) = matched_bore {
                bore.radial_delta_mm
            } else {
                if default_delta_mm.abs() <= 1e-12 {
                    continue;
                }
                if max_diameter_mm > 0.0 && diameter > max_diameter_mm {
                    continue;
                }
                default_delta_mm
            };
            if delta_mm.abs() <= 1e-12 {
                continue;
            }
            let hole_poly = MultiPolygon(vec![Polygon::new(hole.clone(), Vec::new())]);
            let adjusted = offset_admitted(
                &hole_poly,
                delta_mm,
                |_, bytes, overlay| {
                    if let Some((a, b)) = overlay {
                        boolean_budget(a, b, cancel)?;
                    }
                    if bytes > crate::working_set::bytes() {
                        return Err(error(
                            ManufacturingErrorCode::ResourceLimit,
                            "hole compensation offset exceeds working set",
                        ));
                    }
                    Ok(())
                },
                cancel,
            )?;
            let candidate = if delta_mm > 0.0 {
                boolean_budget(&current, &adjusted, cancel)?;
                boolean_geo(&current, &adjusted, OverlayRule::Difference)?
            } else {
                // Shrinking a hole adds material inside the original hole ring
                // outside the smaller adjusted hole.
                boolean_budget(&hole_poly, &adjusted, cancel)?;
                let fill_back = boolean_geo(&hole_poly, &adjusted, OverlayRule::Difference)?;
                boolean_budget(&current, &fill_back, cancel)?;
                boolean_geo(&current, &fill_back, OverlayRule::Union)?
            };
            // Guard: never collapse the owning solid island.
            if !candidate.0.is_empty() && candidate.unsigned_area() >= 0.5 * base_area {
                current = candidate;
            }
        }
        out.extend(current.0);
    }
    Ok(MultiPolygon(out))
}

fn apply_elephant_foot(
    material: &MultiPolygon<f64>,
    inset_mm: f64,
    cancel: &AtomicBool,
) -> Result<MultiPolygon<f64>, ManufacturingError> {
    let mut out = Vec::with_capacity(material.0.len());
    for poly in &material.0 {
        check_cancel(cancel)?;
        let base_area = poly.unsigned_area();
        let single = MultiPolygon(vec![poly.clone()]);
        let eroded = offset_admitted(
            &single,
            -inset_mm,
            |_, bytes, overlay| {
                if let Some((a, b)) = overlay {
                    boolean_budget(a, b, cancel)?;
                }
                if bytes > crate::working_set::bytes() {
                    return Err(error(
                        ManufacturingErrorCode::ResourceLimit,
                        "elephant foot offset exceeds working set",
                    ));
                }
                Ok(())
            },
            cancel,
        )?;
        // Thin-feature survival guard: keep the eroded polygon only if it
        // survives with at least half its area so thin walls/fins never vanish.
        if !eroded.0.is_empty() && eroded.unsigned_area() >= 0.5 * base_area {
            out.extend(eroded.0);
        } else {
            out.push(poly.clone());
        }
    }
    Ok(MultiPolygon(out))
}
