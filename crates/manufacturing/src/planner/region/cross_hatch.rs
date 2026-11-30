// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Non-crossing diagonal `CrossHatch` and roof-localized `Lightning` sparse infill.
//!
//! - **`CrossHatch`**: emits one single parallel family of diagonal infill roads
//!   per layer—alternating 45° (`HatchAxis::X`) and 135° (`HatchAxis::Y`) across
//!   courses with a quarter-pitch Z phase stagger every two layers—so no two
//!   roads ever cross on the same layer while adjacent layers interlock at 90°.
//!   Clipping uses the exact CubeCL-backed `PreparedHatch` (`row_crossings`) on
//!   the rotated polygon frame.
//! - **`Lightning`**: starts from non-crossing `CrossHatch` ribs and prunes deep
//!   core layers far below any `TopSkin`, retaining wall-rooted cones growing
//!   inward at ~37° toward every roof so top skins land on full support while
//!   deep interior cores remain hollow.

use super::*;
use crate::planner::{SectionSpan, span_at};
use spiling_contracts::manufacturing::program_coordinates::MIN_RAW_DEPOSITION_COMMAND_MM;

/// Orthonormal basis `(tangent, normal)` for the layer's CrossHatch diagonal.
/// - `HatchAxis::X` -> 45° (`t = (+1, +1)/sqrt(2)`, `n = (-1, +1)/sqrt(2)`).
/// - `HatchAxis::Y` -> 135° (`t = (-1, +1)/sqrt(2)`, `n = (-1, -1)/sqrt(2)`).
pub(crate) fn basis(axis_x: bool) -> ([f64; 2], [f64; 2]) {
    let s = std::f64::consts::FRAC_1_SQRT_2;
    if axis_x {
        ([s, s], [-s, s])
    } else {
        ([-s, s], [-s, -s])
    }
}

fn rotate_ring(ring: &LineString<f64>, t: [f64; 2], n: [f64; 2]) -> LineString<f64> {
    LineString::new(
        ring.0
            .iter()
            .map(|c| Coord {
                x: c.x * t[0] + c.y * t[1],
                y: c.x * n[0] + c.y * n[1],
            })
            .collect(),
    )
}

fn rotate_polygon(polygon: &Polygon<f64>, t: [f64; 2], n: [f64; 2]) -> Polygon<f64> {
    Polygon::new(
        rotate_ring(polygon.exterior(), t, n),
        polygon
            .interiors()
            .iter()
            .map(|hole| rotate_ring(hole, t, n))
            .collect(),
    )
}

/// Emit non-crossing diagonal `CrossHatch` sparse infill roads into `paths`.
pub(super) fn hatch(
    fill: &MultiPolygon<f64>,
    fraction: f64,
    layer: &HatchLayer<'_>,
    paths: &mut Vec<DepositionPath>,
    segments: &mut usize,
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    check_cancel(cancel)?;
    if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
        return Err(unsupported(
            "cross-hatch fraction must be finite and in [0,1]",
        ));
    }
    if fraction == 0.0 || fill.0.is_empty() {
        return Ok(());
    }
    let width = layer.width_mm;
    let h = layer.height;
    let solid_spacing = ((width - h) * h + std::f64::consts::PI * (h * 0.5).powi(2)) / h;
    let spacing = solid_spacing / fraction;
    if !spacing.is_finite() || spacing <= 0.0 {
        return Err(unsupported(
            "cross-hatch spacing must be positive and finite",
        ));
    }
    let (t, n) = basis(layer.axis == HatchAxis::X);
    let z_step = (layer.z / layer.recipe.layer_height_mm.max(1e-6)).round() as u32;
    let phase = f64::from((z_step / 2) % 4) * 0.25 * spacing;

    for polygon in &fill.0 {
        check_cancel(cancel)?;
        let rotated = rotate_polygon(polygon, t, n);
        let Some(rect) = rotated.bounding_rect() else {
            continue;
        };
        let v_min = rect.min().y;
        let v_max = rect.max().y;
        if !v_min.is_finite() || !v_max.is_finite() || v_max <= v_min {
            continue;
        }
        let first_k = ((v_min - phase) / spacing).ceil();
        let stop_k = ((v_max - phase) / spacing).floor();
        let mut coords: Vec<f64> = Vec::new();
        if stop_k >= first_k {
            let count = (stop_k - first_k) as usize + 1;
            if count > crate::working_set::units() {
                return Err(resource("cross-hatch row limit exceeded"));
            }
            coords
                .try_reserve_exact(count)
                .map_err(|_| resource("cross-hatch coordinate allocation refused"))?;
            for i in 0..count {
                coords.push(phase + (first_k + i as f64) * spacing);
            }
        } else {
            coords.push(0.5 * (v_min + v_max));
        }

        let prepared = hatch::PreparedHatch::for_polygon(&rotated, HatchAxis::X, cancel)?;
        let mut hits = Vec::new();
        let int_crossings = if let (Some(edges_nm), Some(rows_nm)) = (
            prepared.try_edges_nm(cancel)?,
            hatch::PreparedHatch::try_rows_nm(&coords, cancel)?,
        ) {
            Some((
                spiling_compute::scanline_crossings_nm(&edges_nm, &rows_nm, cancel)
                    .map_err(crate::compute_error)?,
                rows_nm,
            ))
        } else {
            None
        };
        let mask = if int_crossings.is_none() {
            Some(prepared.mask_coordinates(&coords, cancel)?)
        } else {
            None
        };
        for (row_idx, &v) in coords.iter().enumerate() {
            check_cancel(cancel)?;
            hits.clear();
            let v_eff = if let Some((ref crossings, ref rows_nm)) = int_crossings {
                hatch::PreparedHatch::intersections_from_scanline(crossings, row_idx, &mut hits)?;
                spiling_contracts::units::Nm(i64::from(rows_nm[row_idx])).to_mm()
            } else {
                prepared.intersections(
                    mask.as_ref().expect("fallback mask built"),
                    row_idx,
                    v,
                    &mut hits,
                    cancel,
                )?;
                v
            };
            let reverse = row_idx % 2 == 1;
            let pairs = hits.as_chunks::<2>().0;
            let emit_pair = |u0: f64,
                             u1: f64,
                             paths: &mut Vec<DepositionPath>,
                             segments: &mut usize|
             -> Result<(), ManufacturingError> {
                if (u1 - u0).abs() <= MIN_RAW_DEPOSITION_COMMAND_MM {
                    return Ok(());
                }
                let (ua, ub) = if reverse { (u1, u0) } else { (u0, u1) };
                let a = [ua * t[0] + v_eff * n[0], ua * t[1] + v_eff * n[1], layer.z];
                let b = [ub * t[0] + v_eff * n[0], ub * t[1] + v_eff * n[1], layer.z];
                if !a.iter().chain(b.iter()).all(|c| c.is_finite()) {
                    return Err(unsupported("cross-hatch emitted non-finite endpoint"));
                }
                if *segments >= crate::working_set::units() {
                    return Err(resource("cross-hatch segment limit exceeded"));
                }
                *segments += 1;
                paths.push(DepositionPath {
                    material_domain: None,
                    kind: DepositionKind::SparseFill,
                    owner: None,
                    width: WidthProfile::Constant { width_mm: width },
                    physical_z_mm: [layer.lower_z, layer.z],
                    points_mm: vec![a, b],
                    arcs: Vec::new(),
                    connectors: Vec::new(),
                    exposed: false,
                    overhangs: Vec::new(),
                    ams_slot: None,
                });
                Ok(())
            };
            if reverse {
                for &[u0, u1] in pairs.iter().rev() {
                    emit_pair(u0, u1, paths, segments)?;
                }
            } else {
                for &[u0, u1] in pairs {
                    emit_pair(u0, u1, paths, segments)?;
                }
            }
        }
    }
    Ok(())
}

/// Roof-localized pruning for `SparseInfillPolicy::Lightning`.
///
/// For each layer `i`, locates the nearest `TopSkin` above `i` whose XY bounds
/// overlap layer `i`'s sparse infill, computes the wall-rooted overhang reach
/// `R_max - dz * SLOPE` (37° growth inward from the perimeter wall toward the
/// roof), and removes sparse paths (or clips them to the wall-rooted band) on
/// deep interior layers far below any roof.
pub(crate) fn prune_lightning_layers(
    layers: &mut [PrintLayer],
    sections: &[SectionSpan],
    recipe: &PlanarPrintRecipe,
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    if !matches!(recipe.sparse_infill, SparseInfillPolicy::Lightning) || layers.len() < 2 {
        return Ok(());
    }
    // 37° overhang growth inward from walls (tan 37° ~= 0.75 mm lateral per 1 mm Z).
    const LIGHTNING_SLOPE: f64 = 0.75;

    // Collect XY bounding boxes of TopSkin paths per layer.
    let roof_bounds: Vec<Option<[f64; 4]>> = layers
        .iter()
        .map(|layer| {
            let mut min_x = f64::INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            let mut any = false;
            for path in &layer.paths {
                if path.kind == DepositionKind::TopSkin {
                    for p in &path.points_mm {
                        min_x = min_x.min(p[0]);
                        min_y = min_y.min(p[1]);
                        max_x = max_x.max(p[0]);
                        max_y = max_y.max(p[1]);
                        any = true;
                    }
                }
            }
            any.then_some([min_x, min_y, max_x, max_y])
        })
        .collect();

    let layer_zs: Vec<f64> = layers.iter().map(|l| l.z_mm).collect();
    let wall_inset = (f64::from(recipe.perimeter_count) - 0.5) * recipe.bead_width_mm;

    for (idx, layer) in layers.iter_mut().enumerate() {
        check_cancel(cancel)?;
        let has_sparse = layer
            .paths
            .iter()
            .any(|p| p.kind == DepositionKind::SparseFill && p.connectors.is_empty());
        if !has_sparse {
            continue;
        }
        let span = &sections[span_at(sections, idx as u32)];
        let Some(mat_rect) = span.material.bounding_rect() else {
            continue;
        };
        let layer_box = [
            mat_rect.min().x,
            mat_rect.min().y,
            mat_rect.max().x,
            mat_rect.max().y,
        ];
        // Find the nearest roof layer strictly above `idx` whose bounds overlap this section.
        let mut nearest_dz: Option<f64> = None;
        for j in (idx + 1)..layer_zs.len() {
            if let Some(rb) = roof_bounds[j]
                && rb[0] <= layer_box[2]
                && rb[2] >= layer_box[0]
                && rb[1] <= layer_box[3]
                && rb[3] >= layer_box[1]
            {
                nearest_dz = Some(layer_zs[j] - layer.z_mm);
                break;
            }
        }
        let Some(dz) = nearest_dz else {
            // No roof above this layer at all: drop sparse fill cleanly.
            layer.paths.retain(|p| p.kind != DepositionKind::SparseFill);
            continue;
        };
        let half_span = 0.5 * (mat_rect.width().min(mat_rect.height()) - 2.0 * wall_inset).max(0.0);
        let reach = half_span - dz * LIGHTNING_SLOPE;
        if reach <= recipe.bead_width_mm * 0.5 {
            // Too deep below the roof for the lightning cone to start yet: hollow core.
            layer.paths.retain(|p| p.kind != DepositionKind::SparseFill);
            continue;
        }
        if reach + recipe.bead_width_mm >= half_span {
            // Immediately beneath the roof: keep full non-crossing CrossHatch support.
            continue;
        }
        // Transition band: erode the section inward by `wall_inset + reach` to define
        // the hollow center core, and keep only sparse paths that lie outside that core
        // (i.e. anchored to the perimeter wall band).
        let core_erode = -(wall_inset + reach);
        let core = offset_admitted(&span.material, core_erode, |_, _, _| Ok(()), cancel)?;
        if core.0.is_empty() {
            continue;
        }
        use geo::Contains;
        layer.paths.retain(|path| {
            if path.kind != DepositionKind::SparseFill {
                return true;
            }
            // Retain roads that touch or enter the wall-rooted support band (not wholly inside hollow core).
            path.points_mm.iter().any(|p| {
                let pt = geo::Point::new(p[0], p[1]);
                !core.contains(&pt)
            })
        });
    }
    Ok(())
}
