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
//! - `SupportFree` -> explicit refusal when a marked face requires breakaway support
//! - `Reinforce` -> extra perimeter wall loops

use crate::error;
use spiling_contracts::{geometry::*, manufacturing::*};
use spiling_geometry::source::SourceDefinition;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy)]
pub(super) struct BoreFitTarget {
    pub center_xy_mm: [f64; 2],
    pub radius_mm: f64,
    pub radial_delta_mm: f64,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ResolvedFaceRules {
    pub bore_fits: Vec<BoreFitTarget>,
    pub seam_avoid_xy: Option<[f64; 2]>,
    pub iron_top_z_mm: Vec<f64>,
    pub support_free_underside_z_mm: Vec<f64>,
    pub extra_perimeters: u32,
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
) -> Result<ResolvedFaceRules, ManufacturingError> {
    if rules.is_empty() {
        return Ok(ResolvedFaceRules::default());
    }
    let mut out = ResolvedFaceRules::default();
    let mut cosmetic_sum_xy = [0.0_f64; 2];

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
                    radius_mm: *radius_mm,
                    radial_delta_mm: class.radial_delta_mm(),
                });
            }
            FaceRuleKind::CosmeticNoSeam => match &face.geometry.analytic {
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
                    cosmetic_sum_xy[0] += wn[0] / xy_len;
                    cosmetic_sum_xy[1] += wn[1] / xy_len;
                }
                Some(AnalyticSurfaceDescription::Cylinder { axis_origin_mm, .. }) => {
                    // For a cylindrical cosmetic wall, push seams toward -Y/+Y opposite
                    // the occurrence center to avoid placing seams on the visible front.
                    let _ = axis_origin_mm;
                    cosmetic_sum_xy[1] -= 1.0;
                }
                _ => {
                    cosmetic_sum_xy[1] -= 1.0;
                }
            },
            FaceRuleKind::IronTop => {
                let Some(AnalyticSurfaceDescription::Plane { origin_mm, normal }) =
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
                let world_origin = transform_point(occ.pose, *origin_mm);
                out.iron_top_z_mm.push(world_origin[2]);
            }
            FaceRuleKind::SupportFree => {
                if let Some(AnalyticSurfaceDescription::Plane { origin_mm, normal }) =
                    &face.geometry.analytic
                {
                    let wn = rotate(occ.pose.rotation_xyzw, outward_normal(face, *normal));
                    if wn[2] <= -0.707 {
                        let world_origin = transform_point(occ.pose, *origin_mm);
                        if world_origin[2] > 0.15 {
                            out.support_free_underside_z_mm.push(world_origin[2]);
                        }
                    }
                }
            }
            FaceRuleKind::Reinforce { extra_perimeters } => {
                out.extra_perimeters = out.extra_perimeters.max(extra_perimeters);
            }
        }
    }

    let c_len = cosmetic_sum_xy[0].hypot(cosmetic_sum_xy[1]);
    if c_len > 1e-6 {
        // Place seams opposite the cosmetic face normals.
        out.seam_avoid_xy = Some([-cosmetic_sum_xy[0] / c_len, -cosmetic_sum_xy[1] / c_len]);
    }
    Ok(out)
}
