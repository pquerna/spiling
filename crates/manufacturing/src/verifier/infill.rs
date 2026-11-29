// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Independent non-crossing infill verification (`CrossHatch` and `Lightning`).
//!
//! Verifies directly from decoded build-frame deposition endpoints that every
//! non-connector `SparseFill` edge aligns with its layer's deterministic 45° or
//! 135° diagonal direction and that no two non-connector `SparseFill` edges on
//! the same layer ever cross or overlap.

use super::{cancelled, failed, project_xyz6_point_mm};
use spiling_contracts::manufacturing::*;
use std::sync::atomic::AtomicBool;

/// Exact worst-case perpendicular projection error of a 45°/135° diagonal edge
/// after endpoint quantization onto the `XYZ6_QUANTUM_MM` (0.001 mm) lattice:
/// each endpoint shifts by at most 0.5 quantum per axis, so `(dx ± dy)/sqrt(2)`
/// shifts by at most `sqrt(2) * XYZ6_QUANTUM_MM`.
const DIAGONAL_ALIGNMENT_TOL_MM: f64 =
    std::f64::consts::SQRT_2 * program_coordinates::XYZ6_QUANTUM_MM + 1e-6;

/// Minimum normal-coordinate separation before two same-layer roads share a line.
const SAME_LINE_EPS_MM: f64 = 2.0 * program_coordinates::XYZ6_QUANTUM_MM;

pub(super) fn verify(
    plan: &NormalizedPrintPlan,
    recipe: &PlanarPrintRecipe,
    work: &mut usize,
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    if !matches!(
        recipe.sparse_infill,
        SparseInfillPolicy::CrossHatch | SparseInfillPolicy::Lightning
    ) {
        return Ok(());
    }
    let alternation = hatch_alternation_keys(&plan.layers);
    for (layer_idx, layer) in plan.layers.iter().enumerate() {
        cancelled(cancel)?;
        let course = *alternation
            .get(layer_idx)
            .ok_or_else(|| failed("cross-hatch layer missing alternation key"))?;
        let axis_x = match recipe.rectilinear_axis {
            RectilinearAxisPolicy::X => true,
            RectilinearAxisPolicy::Y => false,
            RectilinearAxisPolicy::AlternatingXY => course.is_multiple_of(2),
            RectilinearAxisPolicy::AlternatingYX => !course.is_multiple_of(2),
        };
        let s = std::f64::consts::FRAC_1_SQRT_2;
        let (t, n) = if axis_x {
            ([s, s], [-s, s])
        } else {
            ([-s, s], [-s, -s])
        };
        // Track `(normal_coord, u_min, u_max)` for every non-connector SparseFill edge
        // on this layer to verify zero same-layer crossings and zero collinear overlap.
        let mut intervals: Vec<(f64, f64, f64)> = Vec::new();
        for path in layer
            .paths
            .iter()
            .filter(|p| p.kind == DepositionKind::SparseFill)
        {
            cancelled(cancel)?;
            if path.physical_z_mm != [layer.lower_z_mm, layer.z_mm] || !path.arcs.is_empty() {
                return Err(failed(
                    "CrossHatch/Lightning requires planar polyline deposition",
                ));
            }
            for (edge_index, edge) in path.points_mm.windows(2).enumerate() {
                cancelled(cancel)?;
                *work = work
                    .checked_add(1)
                    .ok_or_else(|| failed("CrossHatch verification work overflow"))?;
                if path.is_connector_edge(edge_index) {
                    continue;
                }
                let a = project_xyz6_point_mm(edge[0])?;
                let b = project_xyz6_point_mm(edge[1])?;
                let dx = b[0] - a[0];
                let dy = b[1] - a[1];
                let len = dx.hypot(dy);
                if len <= 0.0 {
                    continue;
                }
                let perp_drift = (dx * n[0] + dy * n[1]).abs();
                if !perp_drift.is_finite() || perp_drift > DIAGONAL_ALIGNMENT_TOL_MM {
                    return Err(failed(
                        "CrossHatch/Lightning deposition deviates from its layer diagonal axis",
                    ));
                }
                let va = a[0] * n[0] + a[1] * n[1];
                let ua = a[0] * t[0] + a[1] * t[1];
                let ub = b[0] * t[0] + b[1] * t[1];
                intervals.push((va, ua.min(ub), ua.max(ub)));
            }
        }
        // Since every non-connector edge on this layer is parallel to `t`, two edges
        // can intersect ONLY if their normal coordinates `v` are within `SAME_LINE_EPS_MM`
        // AND their `[u_min, u_max]` intervals strictly overlap in both directions.
        intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        for i in 0..intervals.len() {
            let (vi, ui0, ui1) = intervals[i];
            for &(vj, uj0, uj1) in &intervals[i + 1..] {
                if vj - vi > SAME_LINE_EPS_MM {
                    break;
                }
                if ui0.max(uj0) + SAME_LINE_EPS_MM < ui1.min(uj1) {
                    return Err(failed(
                        "CrossHatch/Lightning has overlapping same-layer sparse roads",
                    ));
                }
            }
        }
    }
    Ok(())
}
