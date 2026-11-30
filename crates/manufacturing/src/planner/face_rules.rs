// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Resolution of semantic BREP face rules (`SemanticFaceRule`) against the
//! single-authority imported `SourceDefinition` faces and occurrence poses.
//!
//! Each rule validates its target `OccurrenceId`, `FaceId`, and analytic
//! surface orientation explicitly (never silently ignoring a broken or
//! mismatched rule) and compiles directly into engine primitives:
//! - `BoreFit` -> targeted vertical-bore radial compensation in `compensation.rs`
//! - `CosmeticNoSeam` -> opposite-side seam direction in `schedule.rs` + `verifier`
//! - `IronTop` -> targeted horizontal top-skin ironing in `exposure.rs`
//! - `SupportFree` -> excludes support seeds touching the marked face box
//!   while honestly reporting any resulting unheld overhang in Review.
//! - `Reinforce` -> extra perimeter wall loops

use crate::error;
use spiling_contracts::{geometry::*, manufacturing::*};
use spiling_geometry::source::SourceDefinition;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy)]
pub(super) struct BoreFitTarget {
    pub center_xy_mm: [f64; 2],
    pub z_mm: [f64; 2],
    pub radius_mm: f64,
    pub radial_delta_mm: f64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ReinforceTarget {
    pub bounds_mm: AabbMm,
    pub extra_perimeters: u32,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ResolvedFaceRules {
    pub bore_fits: Vec<BoreFitTarget>,
    pub seam_avoid_zones: Vec<SeamAvoidZone>,
    pub iron_top_boxes: Vec<AabbMm>,
    pub support_free_boxes: Vec<AabbMm>,
    pub reinforce_targets: Vec<ReinforceTarget>,
}

fn rotate(q: [f64; 4], v: [f64; 3]) -> [f64; 3] {
    let [x, y, z, w] = q;
    let t = [
        2.0 * (y * v[2] - z * v[1]),
        2.0 * (z * v[0] - x * v[2]),
        2.0 * (x * v[1] - y * v[0]),
    ];
    [
        v[0] + w * t[0] + (y * t[2] - z * t[1]),
        v[1] + w * t[1] + (z * t[0] - x * t[2]),
        v[2] + w * t[2] + (x * t[1] - y * t[0]),
    ]
}

fn transform_point(pose: RigidPoseMm, p: [f64; 3]) -> [f64; 3] {
    let r = rotate(pose.rotation_xyzw, p);
    [
        r[0] + pose.translation_mm[0],
        r[1] + pose.translation_mm[1],
        r[2] + pose.translation_mm[2],
    ]
}

fn world_aabb(pose: RigidPoseMm, local: AabbMm) -> AabbMm {
    let mut min = [f64::INFINITY; 3];
    let mut max = [f64::NEG_INFINITY; 3];
    for ix in [local.min[0], local.max[0]] {
        for iy in [local.min[1], local.max[1]] {
            for iz in [local.min[2], local.max[2]] {
                let p = transform_point(pose, [ix, iy, iz]);
                for axis in 0..3 {
                    min[axis] = min[axis].min(p[axis]);
                    max[axis] = max[axis].max(p[axis]);
                }
            }
        }
    }
    AabbMm { min, max }
}

fn outward_normal(face: &FaceInfo, normal: [f64; 3]) -> [f64; 3] {
    if face.orientation {
        normal
    } else {
        [-normal[0], -normal[1], -normal[2]]
    }
}

pub(super) fn resolve(
    occurrences: &[OccurrenceRecord],
    definitions: &BTreeMap<DefinitionId, Arc<SourceDefinition>>,
    rules: &[SemanticFaceRule],
    bed_z_mm: f64,
    z_scale_factor: f64,
) -> Result<ResolvedFaceRules, ManufacturingError> {
    if rules.is_empty() {
        return Ok(ResolvedFaceRules::default());
    }
    let scale_z = |z: f64| {
        if (z_scale_factor - 1.0).abs() > 1e-12 {
            bed_z_mm + (z - bed_z_mm) * z_scale_factor
        } else {
            z
        }
    };
    let mut out = ResolvedFaceRules::default();

    for rule in rules {
        rule.validate()?;
        let occ = occurrences
            .iter()
            .find(|o| o.occurrence_id == rule.occurrence_id)
            .ok_or_else(|| {
                error(
                    ManufacturingErrorCode::InvalidSpecification,
                    format!(
                        "semantic face rule references unknown occurrence {}",
                        rule.occurrence_id.get()
                    ),
                )
            })?;
        let def = definitions.get(&occ.definition_id).ok_or_else(|| {
            error(
                ManufacturingErrorCode::InvalidSpecification,
                "semantic face rule occurrence definition is not loaded",
            )
        })?;
        let face = def
            .faces()
            .iter()
            .find(|f| f.face_id == rule.face_id)
            .ok_or_else(|| {
                error(
                    ManufacturingErrorCode::InvalidSpecification,
                    format!(
                        "semantic face rule references unknown face '{}'",
                        rule.face_id.as_str()
                    ),
                )
            })?;
        let local_bounds = def.face_bounds_mm(&rule.face_id).map_err(|err| {
            error(
                ManufacturingErrorCode::InvalidSpecification,
                format!(
                    "semantic face rule failed to compute bounds for '{}': {}",
                    rule.face_id.as_str(),
                    err.message
                ),
            )
        })?;
        let mut world = world_aabb(occ.pose, local_bounds);
        world.min[2] = scale_z(world.min[2]);
        world.max[2] = scale_z(world.max[2]);

        match rule.kind {
            FaceRuleKind::BoreFit { class } => {
                let Some(AnalyticSurfaceDescription::Cylinder {
                    axis_origin_mm,
                    axis_direction,
                    radius_mm,
                }) = &face.geometry.analytic
                else {
                    return Err(error(
                        ManufacturingErrorCode::UnsupportedGeometry,
                        format!(
                            "bore fit rule on '{}' requires an analytic cylindrical face",
                            rule.face_id.as_str()
                        ),
                    ));
                };
                if face.orientation {
                    return Err(error(
                        ManufacturingErrorCode::UnsupportedGeometry,
                        format!(
                            "bore fit rule on '{}' requires an interior cylindrical bore, not an exterior boss",
                            rule.face_id.as_str()
                        ),
                    ));
                }
                let world_axis = rotate(occ.pose.rotation_xyzw, *axis_direction);
                if world_axis[2].abs() < 0.995 {
                    return Err(error(
                        ManufacturingErrorCode::UnsupportedGeometry,
                        format!(
                            "bore fit rule on '{}' requires a vertical cylindrical bore in build-plate space",
                            rule.face_id.as_str()
                        ),
                    ));
                }
                let world_origin = transform_point(occ.pose, *axis_origin_mm);
                out.bore_fits.push(BoreFitTarget {
                    center_xy_mm: [world_origin[0], world_origin[1]],
                    z_mm: [world.min[2], world.max[2]],
                    radius_mm: *radius_mm,
                    radial_delta_mm: class.radial_delta_mm(),
                });
            }
            FaceRuleKind::CosmeticNoSeam => {
                let avoid_normal_xy = match &face.geometry.analytic {
                    Some(AnalyticSurfaceDescription::Plane { normal, .. }) => {
                        let wn = rotate(occ.pose.rotation_xyzw, outward_normal(face, *normal));
                        let xy_len = wn[0].hypot(wn[1]);
                        if xy_len < 0.1 {
                            return Err(error(
                                ManufacturingErrorCode::UnsupportedGeometry,
                                format!(
                                    "cosmetic no-seam rule on '{}' requires a side-facing wall face",
                                    rule.face_id.as_str()
                                ),
                            ));
                        }
                        [wn[0] / xy_len, wn[1] / xy_len]
                    }
                    other => {
                        let face_cx = 0.5 * (world.min[0] + world.max[0]);
                        let face_cy = 0.5 * (world.min[1] + world.max[1]);
                        let from_cylinder_axis = match other {
                            Some(AnalyticSurfaceDescription::Cylinder {
                                axis_origin_mm, ..
                            }) => {
                                let wo = transform_point(occ.pose, *axis_origin_mm);
                                let sign = if face.orientation { 1.0 } else { -1.0 };
                                let dx = (face_cx - wo[0]) * sign;
                                let dy = (face_cy - wo[1]) * sign;
                                let len = dx.hypot(dy);
                                (len >= 0.05).then_some([dx / len, dy / len])
                            }
                            _ => None,
                        };
                        from_cylinder_axis.unwrap_or_else(|| {
                            let occ_world = world_aabb(occ.pose, def.bounds_mm());
                            let occ_cx = 0.5 * (occ_world.min[0] + occ_world.max[0]);
                            let occ_cy = 0.5 * (occ_world.min[1] + occ_world.max[1]);
                            let dx = face_cx - occ_cx;
                            let dy = face_cy - occ_cy;
                            let len = dx.hypot(dy);
                            if len >= 0.05 {
                                [dx / len, dy / len]
                            } else {
                                // Symmetric curved face centered on the occurrence: avoid the front (-Y).
                                [0.0, -1.0]
                            }
                        })
                    }
                };
                out.seam_avoid_zones.push(SeamAvoidZone {
                    bounds_xy_mm: [[world.min[0], world.min[1]], [world.max[0], world.max[1]]],
                    z_mm: [world.min[2], world.max[2]],
                    avoid_normal_xy,
                });
            }
            FaceRuleKind::IronTop => {
                let Some(AnalyticSurfaceDescription::Plane { normal, .. }) =
                    &face.geometry.analytic
                else {
                    return Err(error(
                        ManufacturingErrorCode::UnsupportedGeometry,
                        format!(
                            "iron-top rule on '{}' requires an upward-facing planar face",
                            rule.face_id.as_str()
                        ),
                    ));
                };
                let wn = rotate(occ.pose.rotation_xyzw, outward_normal(face, *normal));
                if wn[2] < 0.995 {
                    return Err(error(
                        ManufacturingErrorCode::UnsupportedGeometry,
                        format!(
                            "iron-top rule on '{}' requires an upward-facing horizontal top face",
                            rule.face_id.as_str()
                        ),
                    ));
                }
                out.iron_top_boxes.push(world);
            }
            FaceRuleKind::SupportFree => match &face.geometry.analytic {
                Some(AnalyticSurfaceDescription::Plane { normal, .. }) => {
                    let wn = rotate(occ.pose.rotation_xyzw, outward_normal(face, *normal));
                    if wn[2] <= -0.707 && world.min[2] > 0.15 {
                        out.support_free_boxes.push(world);
                    }
                }
                _ => {
                    if world.min[2] > 0.15 {
                        out.support_free_boxes.push(world);
                    }
                }
            },
            FaceRuleKind::Reinforce { extra_perimeters } => {
                out.reinforce_targets.push(ReinforceTarget {
                    bounds_mm: world,
                    extra_perimeters,
                });
            }
        }
    }

    Ok(out)
}
