// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Geometric BREP face correspondence across CAD revisions (`v1.step -> v2.step`).
//!
//! Matches faces deterministically by surface family, outward orientation, and
//! analytic geometry (plane normal + offset, cylinder axis + radius, cone/sphere/
//! torus frames), classifying every `v1` face into:
//! - `Preserved` (unambiguous unique match within tight geometric tolerance)
//! - `NeedsConfirm` (shifted/resized candidate or ambiguous geometric tie)
//! - `Removed` (no compatible face exists in `v2`)

use spiling_contracts::geometry::*;
use std::collections::BTreeSet;

/// Tight match thresholds for automatic `Preserved` classification.
const PRESERVED_DOT_MIN: f64 = 0.9995; // ~1.8 deg
const PRESERVED_SHIFT_MM: f64 = 0.25;

/// Wider candidate thresholds for `NeedsConfirm` classification.
const CONFIRM_DOT_MIN: f64 = 0.995; // ~5.7 deg
const CONFIRM_PLANE_SHIFT_MM: f64 = 5.0;
const CONFIRM_RADIAL_SHIFT_MM: f64 = 3.0;

/// Confidence margin below which two competing candidates trigger `NeedsConfirm`.
const AMBIGUITY_MARGIN: f64 = 0.02;

#[derive(Debug, Clone)]
struct PairCandidate {
    old_idx: usize,
    new_idx: usize,
    confidence: f64,
    preserved: bool,
    reason: String,
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn norm(a: [f64; 3]) -> f64 {
    dot(a, a).sqrt()
}

fn oriented(face: &FaceInfo, v: [f64; 3]) -> [f64; 3] {
    if face.orientation {
        v
    } else {
        [-v[0], -v[1], -v[2]]
    }
}

fn score_pair(old: &FaceInfo, new: &FaceInfo) -> Option<(f64, bool, String)> {
    if old.geometry.family != new.geometry.family || old.orientation != new.orientation {
        return None;
    }
    match (&old.geometry.analytic, &new.geometry.analytic) {
        (
            Some(AnalyticSurfaceDescription::Plane {
                origin_mm: o1,
                normal: n1,
            }),
            Some(AnalyticSurfaceDescription::Plane {
                origin_mm: o2,
                normal: n2,
            }),
        ) => {
            let un1 = oriented(old, *n1);
            let un2 = oriented(new, *n2);
            let align = dot(un1, un2);
            if align < CONFIRM_DOT_MIN {
                return None;
            }
            let shift = dot(sub(*o2, *o1), un1).abs();
            if shift > CONFIRM_PLANE_SHIFT_MM {
                return None;
            }
            let conf = (1.0 - (1.0 - align) * 40.0 - shift / (CONFIRM_PLANE_SHIFT_MM * 2.0))
                .clamp(0.05, 1.0);
            if align >= PRESERVED_DOT_MIN && shift <= PRESERVED_SHIFT_MM {
                Some((conf, true, String::new()))
            } else {
                Some((conf, false, format!("planar face shifted by {shift:.2} mm")))
            }
        }
        (
            Some(AnalyticSurfaceDescription::Cylinder {
                axis_origin_mm: o1,
                axis_direction: a1,
                radius_mm: r1,
            }),
            Some(AnalyticSurfaceDescription::Cylinder {
                axis_origin_mm: o2,
                axis_direction: a2,
                radius_mm: r2,
            }),
        ) => {
            let axis_align = dot(*a1, *a2).abs();
            if axis_align < CONFIRM_DOT_MIN {
                return None;
            }
            let diff = sub(*o2, *o1);
            let proj = dot(diff, *a1);
            let perp = norm([
                diff[0] - proj * a1[0],
                diff[1] - proj * a1[1],
                diff[2] - proj * a1[2],
            ]);
            let dr = (r2 - r1).abs();
            if perp > CONFIRM_RADIAL_SHIFT_MM || dr > CONFIRM_RADIAL_SHIFT_MM {
                return None;
            }
            let conf =
                (1.0 - (1.0 - axis_align) * 40.0 - (perp + dr) / (CONFIRM_RADIAL_SHIFT_MM * 4.0))
                    .clamp(0.05, 1.0);
            if axis_align >= PRESERVED_DOT_MIN
                && perp <= PRESERVED_SHIFT_MM
                && dr <= PRESERVED_SHIFT_MM
            {
                Some((conf, true, String::new()))
            } else {
                Some((
                    conf,
                    false,
                    format!(
                        "cylindrical face shifted/resized (axis Δ={perp:.2} mm, radius Δ={dr:.2} mm)"
                    ),
                ))
            }
        }
        (
            Some(AnalyticSurfaceDescription::Sphere {
                frame: f1,
                radius_mm: r1,
            }),
            Some(AnalyticSurfaceDescription::Sphere {
                frame: f2,
                radius_mm: r2,
            }),
        ) => {
            let d = norm(sub(f2.origin_mm, f1.origin_mm));
            let dr = (r2 - r1).abs();
            if d > CONFIRM_RADIAL_SHIFT_MM || dr > CONFIRM_RADIAL_SHIFT_MM {
                return None;
            }
            let conf = (1.0 - (d + dr) / (CONFIRM_RADIAL_SHIFT_MM * 4.0)).clamp(0.05, 1.0);
            if d <= PRESERVED_SHIFT_MM && dr <= PRESERVED_SHIFT_MM {
                Some((conf, true, String::new()))
            } else {
                Some((
                    conf,
                    false,
                    format!(
                        "spherical face moved/resized (center Δ={d:.2} mm, radius Δ={dr:.2} mm)"
                    ),
                ))
            }
        }
        (
            Some(AnalyticSurfaceDescription::Cone {
                frame: f1,
                reference_radius_mm: r1,
                semi_angle_radians: a1,
            }),
            Some(AnalyticSurfaceDescription::Cone {
                frame: f2,
                reference_radius_mm: r2,
                semi_angle_radians: a2,
            }),
        ) => {
            let align = dot(f1.z_axis, f2.z_axis).abs();
            let d = norm(sub(f2.origin_mm, f1.origin_mm));
            let dr = (r2 - r1).abs();
            let da = (a2 - a1).abs();
            if align < CONFIRM_DOT_MIN || d > CONFIRM_RADIAL_SHIFT_MM || da > 0.1 {
                return None;
            }
            let conf = (1.0 - (d + dr) / (CONFIRM_RADIAL_SHIFT_MM * 4.0) - da).clamp(0.05, 1.0);
            if align >= PRESERVED_DOT_MIN && d <= PRESERVED_SHIFT_MM && dr <= PRESERVED_SHIFT_MM {
                Some((conf, true, String::new()))
            } else {
                Some((conf, false, format!("conical face shifted by {d:.2} mm")))
            }
        }
        (
            Some(AnalyticSurfaceDescription::Torus {
                frame: f1,
                major_radius_mm: maj1,
                minor_radius_mm: min1,
                torus_kind: k1,
            }),
            Some(AnalyticSurfaceDescription::Torus {
                frame: f2,
                major_radius_mm: maj2,
                minor_radius_mm: min2,
                torus_kind: k2,
            }),
        ) => {
            if k1 != k2 {
                return None;
            }
            let align = dot(f1.z_axis, f2.z_axis).abs();
            let d = norm(sub(f2.origin_mm, f1.origin_mm));
            let dr = (maj2 - maj1).abs() + (min2 - min1).abs();
            if align < CONFIRM_DOT_MIN
                || d > CONFIRM_RADIAL_SHIFT_MM
                || dr > CONFIRM_RADIAL_SHIFT_MM
            {
                return None;
            }
            let conf = (1.0 - (d + dr) / (CONFIRM_RADIAL_SHIFT_MM * 4.0)).clamp(0.05, 1.0);
            if align >= PRESERVED_DOT_MIN && d <= PRESERVED_SHIFT_MM && dr <= PRESERVED_SHIFT_MM {
                Some((conf, true, String::new()))
            } else {
                Some((conf, false, format!("toroidal face shifted by {d:.2} mm")))
            }
        }
        (None, None) => {
            if old.face_id == new.face_id && old.geometry.domain == new.geometry.domain {
                Some((
                    0.5,
                    false,
                    "non-analytic face matched by face identity and trim topology only".into(),
                ))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Compute a deterministic geometric face correspondence diff from `old_faces`
/// (`v1`) to `new_faces` (`v2`).
pub fn match_faces(
    old_definition_id: DefinitionId,
    new_definition_id: DefinitionId,
    old_faces: &[FaceInfo],
    new_faces: &[FaceInfo],
) -> CadRevisionDiff {
    let mut candidates: Vec<PairCandidate> = Vec::new();
    let mut runner_up: Vec<f64> = vec![0.0; old_faces.len()];
    let mut best_for_old: Vec<f64> = vec![0.0; old_faces.len()];

    for (oi, old) in old_faces.iter().enumerate() {
        for (ni, new) in new_faces.iter().enumerate() {
            if let Some((confidence, preserved, reason)) = score_pair(old, new) {
                if confidence > best_for_old[oi] {
                    runner_up[oi] = best_for_old[oi];
                    best_for_old[oi] = confidence;
                } else if confidence > runner_up[oi] {
                    runner_up[oi] = confidence;
                }
                candidates.push(PairCandidate {
                    old_idx: oi,
                    new_idx: ni,
                    confidence,
                    preserved,
                    reason,
                });
            }
        }
    }

    // Deterministic highest-confidence bipartite greedy assignment.
    candidates.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| b.preserved.cmp(&a.preserved))
            .then_with(|| {
                old_faces[a.old_idx]
                    .face_id
                    .cmp(&old_faces[b.old_idx].face_id)
            })
            .then_with(|| {
                new_faces[a.new_idx]
                    .face_id
                    .cmp(&new_faces[b.new_idx].face_id)
            })
    });

    let mut assigned_old: Vec<Option<FaceMatchStatus>> = vec![None; old_faces.len()];
    let mut used_new: BTreeSet<usize> = BTreeSet::new();

    for cand in candidates {
        if assigned_old[cand.old_idx].is_some() || used_new.contains(&cand.new_idx) {
            continue;
        }
        used_new.insert(cand.new_idx);
        let new_face_id = new_faces[cand.new_idx].face_id.clone();
        let ambiguous = runner_up[cand.old_idx] > 0.0
            && (cand.confidence - runner_up[cand.old_idx]) < AMBIGUITY_MARGIN;
        let status = if cand.preserved && !ambiguous {
            FaceMatchStatus::Preserved {
                new_face_id,
                confidence: cand.confidence,
            }
        } else {
            let reason = if ambiguous {
                "multiple geometrically similar candidate faces in updated revision".into()
            } else {
                cand.reason
            };
            FaceMatchStatus::NeedsConfirm {
                candidate_face_id: new_face_id,
                reason,
            }
        };
        assigned_old[cand.old_idx] = Some(status);
    }

    let mut preserved_count = 0u32;
    let mut needs_confirm_count = 0u32;
    let mut removed_count = 0u32;
    let mut correspondences = Vec::with_capacity(old_faces.len());
    for (old, status) in old_faces.iter().zip(assigned_old) {
        let status = status.unwrap_or_else(|| FaceMatchStatus::Removed {
            reason: "no compatible face exists in updated revision".into(),
        });
        match &status {
            FaceMatchStatus::Preserved { .. } => preserved_count += 1,
            FaceMatchStatus::NeedsConfirm { .. } => needs_confirm_count += 1,
            FaceMatchStatus::Removed { .. } => removed_count += 1,
        }
        correspondences.push(FaceCorrespondence {
            old_face_id: old.face_id.clone(),
            status,
        });
    }

    CadRevisionDiff {
        old_definition_id,
        new_definition_id,
        correspondences,
        preserved_count,
        needs_confirm_count,
        removed_count,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plane_face(id: u64, origin: [f64; 3], normal: [f64; 3]) -> FaceInfo {
        FaceInfo {
            face_id: FaceId::from_step_entity(id).unwrap(),
            surface_face_entity: id.to_string(),
            source_entity_kind: "ADVANCED_FACE".into(),
            source_surface_entity_kind: "PLANE".into(),
            orientation: true,
            geometry: FaceGeometryInfo::new(
                SurfaceFamily::Plane,
                Some(AnalyticSurfaceDescription::Plane {
                    origin_mm: origin,
                    normal,
                }),
                FaceDomainSummary::new(1, 0, false, false, false).unwrap(),
            )
            .unwrap(),
        }
    }

    fn cyl_face(id: u64, origin: [f64; 3], radius: f64) -> FaceInfo {
        FaceInfo {
            face_id: FaceId::from_step_entity(id).unwrap(),
            surface_face_entity: id.to_string(),
            source_entity_kind: "ADVANCED_FACE".into(),
            source_surface_entity_kind: "CYLINDRICAL_SURFACE".into(),
            orientation: false,
            geometry: FaceGeometryInfo::new(
                SurfaceFamily::Cylinder,
                Some(AnalyticSurfaceDescription::Cylinder {
                    axis_origin_mm: origin,
                    axis_direction: [0.0, 0.0, 1.0],
                    radius_mm: radius,
                }),
                FaceDomainSummary::new(1, 0, true, false, false).unwrap(),
            )
            .unwrap(),
        }
    }

    #[test]
    fn match_faces_classifies_preserved_shifted_and_removed_across_revisions() {
        let old_id = DefinitionId::from_source_sha256(&[1; 32]);
        let new_id = DefinitionId::from_source_sha256(&[2; 32]);
        let v1 = vec![
            plane_face(10, [0.0, 0.0, 10.0], [0.0, 0.0, 1.0]), // unchanged top face
            cyl_face(20, [5.0, 5.0, 0.0], 2.5),                // resized M5 -> M6 bore
            cyl_face(30, [15.0, 5.0, 0.0], 2.0),               // deleted bore in v2
        ];
        // Note completely renumbered STEP entity IDs in v2!
        let v2 = vec![
            plane_face(101, [0.0, 0.0, 10.0], [0.0, 0.0, 1.0]),
            cyl_face(202, [5.0, 5.0, 0.0], 3.0), // radius delta 0.5 mm -> NeedsConfirm
        ];

        let diff = match_faces(old_id, new_id, &v1, &v2);
        assert_eq!(diff.preserved_count, 1);
        assert_eq!(diff.needs_confirm_count, 1);
        assert_eq!(diff.removed_count, 1);

        assert!(matches!(
            &diff.correspondences[0].status,
            FaceMatchStatus::Preserved { new_face_id, .. } if new_face_id.as_str() == "step:101"
        ));
        assert!(matches!(
            &diff.correspondences[1].status,
            FaceMatchStatus::NeedsConfirm { candidate_face_id, .. } if candidate_face_id.as_str() == "step:202"
        ));
        assert!(matches!(
            &diff.correspondences[2].status,
            FaceMatchStatus::Removed { .. }
        ));

        let conservative = diff.accepted_remapping(false);
        assert_eq!(
            conservative.get(&FaceId::from_step_entity(10).unwrap()),
            Some(&Some(FaceId::from_step_entity(101).unwrap()))
        );
        assert_eq!(
            conservative.get(&FaceId::from_step_entity(20).unwrap()),
            Some(&None)
        );
        let confirmed = diff.accepted_remapping(true);
        assert_eq!(
            confirmed.get(&FaceId::from_step_entity(20).unwrap()),
            Some(&Some(FaceId::from_step_entity(202).unwrap()))
        );
    }
}
