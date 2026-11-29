// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use super::Definition;
use crate::{
    GeometryError, GeometryWorkBudget, VerticalRectangularFace, VerticalWallFace, check_cancel,
};
use solidcore::curve::curve::Curve;
use solidcore::nurbs::b_spline_surface_n_lib::p2::OrientType;
use solidcore::surface::surface::p2::SurfaceKind;
use solidcore::topology::{EdgeuseOwner, LoopuseStart, shell::ShellMembers};
use spiling_contracts::geometry::{
    AnalyticSurfaceDescription, FaceId, GeometryErrorCode, SurfaceFamily,
};
use std::sync::atomic::AtomicBool;
// Native B-Rep coefficients and original STEP operands are already millimetres.
// A certificate uses the actual plane law and bounded coedge census; labels and
// convenience Loop.edges never supply carrier, trim, or outward authority.

// Admission/carrier residual tolerance, not a manufacturing approximation budget.
const RESIDUAL_MM: f64 = 1e-7;
const ANGULAR: f64 = 1e-10;

fn unsupported(message: &str) -> GeometryError {
    GeometryError::new(GeometryErrorCode::UnsupportedGeometry, message)
}
fn malformed(message: &str) -> GeometryError {
    GeometryError::new(GeometryErrorCode::KernelFailure, message)
}
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| a[i] - b[i])
}
fn length(a: [f64; 3]) -> f64 {
    a[0].hypot(a[1]).hypot(a[2])
}
fn unit(a: [f64; 3]) -> Result<[f64; 3], GeometryError> {
    let scale = a.iter().map(|v| v.abs()).fold(0.0, f64::max);
    if !a.iter().all(|v| v.is_finite()) || scale == 0.0 {
        return Err(malformed("nonfinite or zero native wall direction"));
    }
    let scaled = a.map(|v| v / scale);
    let norm = length(scaled);
    Ok(scaled.map(|v| v / norm))
}

fn native_line_matches(
    curve: &Curve,
    range: [f64; 2],
    allowance: usize,
    orientation: bool,
    [front, back]: [[f64; 3]; 2],
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<bool, GeometryError> {
    work.charge(1, cancel)?;
    let [a, b] = range;
    if !a.is_finite() || !b.is_finite() || a >= b {
        return Ok(false);
    }
    let prepared = crate::parametric::PreparedValidatedCurve::new(
        curve,
        [a, b],
        1.0,
        allowance,
        work,
        cancel,
    )?;
    let parameters = if orientation { [a, b] } else { [b, a] };
    for (parameter, vertex) in parameters.into_iter().zip([front, back]) {
        let position = prepared.position_bounds([parameter, parameter], work, cancel)?;
        let squared = (0..3).fold(crate::parametric::Interval::point(0.0), |sum, axis| {
            sum.add(
                position[axis]
                    .sub(crate::parametric::Interval::point(vertex[axis]))
                    .square(),
            )
        });
        let error = crate::parametric::Interval {
            lo: squared.lo.max(0.0),
            hi: squared.hi,
        }
        .sqrt()?
        .hi;
        if error > RESIDUAL_MM {
            return Ok(false);
        }
    }
    Ok(true)
}

fn native_trim_line_matches(
    surface: &solidcore::surface::surface::Surface,
    chart: &Curve,
    range: [f64; 2],
    orientation: bool,
    [front, back]: [[f64; 3]; 2],
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<bool, GeometryError> {
    let mut changed_axis = None;
    for axis in 0..3 {
        if (front[axis] - back[axis]).abs() > RESIDUAL_MM && changed_axis.replace(axis).is_some() {
            return Ok(false);
        }
    }
    let Some(axis) = changed_axis else {
        return Ok(false);
    };
    let whole = crate::parametric::curve_on_surface_enclosure(
        surface,
        chart,
        range,
        [0.0, 1.0],
        work,
        cancel,
    )?;
    if whole.jet.derivative[axis].lo <= 0.0 && whole.jet.derivative[axis].hi >= 0.0 {
        return Ok(false);
    }
    for coordinate in 0..3 {
        let minimum = front[coordinate].min(back[coordinate]);
        let maximum = front[coordinate].max(back[coordinate]);
        if whole.jet.position[coordinate].lo < minimum - RESIDUAL_MM
            || whole.jet.position[coordinate].hi > maximum + RESIDUAL_MM
        {
            return Ok(false);
        }
    }
    let parameters = if orientation {
        range
    } else {
        [range[1], range[0]]
    };
    for (parameter, vertex) in parameters.into_iter().zip([front, back]) {
        let endpoint = crate::parametric::curve_on_surface_enclosure(
            surface,
            chart,
            [parameter, parameter],
            [0.0, 1.0],
            work,
            cancel,
        )?;
        if (0..3).any(|coordinate| {
            (endpoint.jet.position[coordinate].lo - vertex[coordinate]).abs() > RESIDUAL_MM
                || (endpoint.jet.position[coordinate].hi - vertex[coordinate]).abs() > RESIDUAL_MM
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Definition {
    /// Certify an exact source-local, full-height rectangular exterior wall.
    /// Face identity is the admitted positional native face use, never a mesh
    /// face, section line, infinite-carrier match or parsed `step:N` guess.
    pub fn vertical_wall_face(&self, face_id: &FaceId) -> Result<VerticalWallFace, GeometryError> {
        self.vertical_wall_face_with_cancel(face_id, &AtomicBool::new(false))
    }

    /// The same immutable certificate with cooperative cancellation at each
    /// native edge/face and analytic projection witness boundary.
    pub fn vertical_wall_face_with_cancel(
        &self,
        face_id: &FaceId,
        cancel: &AtomicBool,
    ) -> Result<VerticalWallFace, GeometryError> {
        self.vertical_wall_face_with_work(face_id, &mut GeometryWorkBudget::query(), cancel)
    }

    pub fn vertical_wall_face_with_work(
        &self,
        face_id: &FaceId,
        work: &mut GeometryWorkBudget,
        cancel: &AtomicBool,
    ) -> Result<VerticalWallFace, GeometryError> {
        self.vertical_wall_face_with_context(face_id, None, None, work, cancel)
    }

    pub(super) fn vertical_wall_face_with_context<'d>(
        &'d self,
        face_id: &FaceId,
        precomputed_axes: Option<[[f64; 2]; 5]>,
        precomputed_source: Option<&super::PreparedNativeTrimSource<'d>>,
        work: &mut GeometryWorkBudget,
        cancel: &AtomicBool,
    ) -> Result<VerticalWallFace, GeometryError> {
        let face = self.rectangular_face_with_work(
            face_id,
            true,
            precomputed_axes,
            precomputed_source,
            work,
            cancel,
        )?;
        Ok(VerticalWallFace {
            origin_mm: face.origin_mm,
            horizontal_direction: face.horizontal_direction,
            outward_normal: face.outward_normal,
            width_mm: face.width_mm,
            min_z_mm: face.min_z_mm,
            max_z_mm: face.max_z_mm,
        })
    }

    pub fn vertical_rectangular_face_with_work(
        &self,
        face_id: &FaceId,
        work: &mut GeometryWorkBudget,
        cancel: &AtomicBool,
    ) -> Result<VerticalRectangularFace, GeometryError> {
        self.rectangular_face_with_work(face_id, false, None, None, work, cancel)
    }

    fn rectangular_face_with_work<'d>(
        &'d self,
        face_id: &FaceId,
        require_supporting_plane: bool,
        precomputed_axes: Option<[[f64; 2]; 5]>,
        precomputed_source: Option<&super::PreparedNativeTrimSource<'d>>,
        work: &mut GeometryWorkBudget,
        cancel: &AtomicBool,
    ) -> Result<VerticalRectangularFace, GeometryError> {
        check_cancel(cancel)?;
        let mut selected = None;
        for (index, info) in self.faces.iter().enumerate() {
            work.charge(1, cancel)?;
            if &info.face_id == face_id {
                selected = Some((index, info));
                break;
            }
        }
        let (index, info) = selected.ok_or_else(|| {
            GeometryError::new(
                GeometryErrorCode::UnknownHandle,
                "source face is not in native definition",
            )
        })?;
        if info.geometry.family != SurfaceFamily::Plane {
            return Err(unsupported(
                "surface finish requires an analytic planar source face",
            ));
        }
        let Some(AnalyticSurfaceDescription::Plane { .. }) = &info.geometry.analytic else {
            return Err(unsupported(
                "surface finish requires a vertical planar native face",
            ));
        };
        let brep = self.brep();
        let native_id = *self
            .face_ids()
            .get(index)
            .ok_or_else(|| malformed("native source face-use mapping is inconsistent"))?;
        let original = self.original_source().face(native_id)?;
        let solidcore_step::geom::Surface::Plane {
            position: source_position,
        } = original.carrier.as_ref()
        else {
            return Err(unsupported(
                "surface finish requires an original analytic planar carrier",
            ));
        };
        let source_origin = &source_position.origin;
        let source_normal = &source_position.axis;
        if (original.same_sense == original.face_use_forward) != info.orientation {
            return Err(malformed(
                "native wall orientation disagrees with original source face use",
            ));
        }
        let face = brep
            .face(native_id)
            .map_err(|_| malformed("native source face is absent"))?;
        let surface = self
            .face_surface(native_id)
            .ok_or_else(|| malformed("native wall surface is absent"))?;
        let SurfaceKind::Plane(plane) = surface.kind() else {
            return Err(malformed(
                "source planar face mapped to a nonplanar native carrier",
            ));
        };
        let position = plane.position();
        let p = position.origin();
        let x = position.x_axis();
        let y = position.y_axis();
        let uv_scale = plane.uv_scale();
        if ![uv_scale.x, uv_scale.y]
            .iter()
            .all(|v| v.is_finite() && *v != 0.0)
        {
            return Err(malformed("native wall plane has invalid parameter scales"));
        }
        let native_origin = [p.x, p.y, p.z];
        let raw_normal = unit([
            x.y * y.z - x.z * y.y,
            x.z * y.x - x.x * y.z,
            x.x * y.y - x.y * y.x,
        ])?
        .map(|v| {
            v * if uv_scale.x.signum() == uv_scale.y.signum() {
                1.0
            } else {
                -1.0
            }
        });
        let shell = brep
            .shell(face.shell)
            .map_err(|_| malformed("native wall shell is absent"))?;
        let ShellMembers::Faceuses(uses) = &shell.members else {
            return Err(malformed("native wall shell has no oriented face uses"));
        };
        let mut orientation = None;
        for &id in uses {
            work.charge(1, cancel)?;
            let use_ = brep
                .faceuse(id)
                .map_err(|_| malformed("native wall faceuse is absent"))?;
            if use_.face == Some(native_id) {
                if orientation.is_some() {
                    return Err(malformed("duplicate native wall face use"));
                }
                orientation = Some(match use_.orientation {
                    OrientType::Same => true,
                    OrientType::Opposite => false,
                    _ => return Err(malformed("native wall face use lacks orientation")),
                });
            }
        }
        let orientation = orientation.ok_or_else(|| malformed("native wall face use is absent"))?;
        let outward = raw_normal.map(|v| if orientation { v } else { -v });
        let source_outward = unit(*source_normal)?.map(|v| if info.orientation { v } else { -v });
        if !native_origin
            .iter()
            .chain(source_origin)
            .all(|v| v.is_finite())
            || dot(outward, source_outward) < 1.0 - ANGULAR
            || !dot(sub(native_origin, *source_origin), outward).is_finite()
            || dot(sub(native_origin, *source_origin), outward).abs() > RESIDUAL_MM
        {
            return Err(malformed(
                "native wall carrier disagrees with its oriented source face use",
            ));
        }
        if outward[2].abs() > ANGULAR {
            return Err(unsupported(
                "surface finish requires a vertical planar face; horizontal or sloped carrier",
            ));
        }
        let mut horizontal = unit([-outward[1], outward[0], 0.0])?;
        // Fixed lexical source-local orientation, independent of face winding,
        // source carrier parameterization and occurrence pose.
        if horizontal[0] < 0.0 || (horizontal[0] == 0.0 && horizontal[1] < 0.0) {
            horizontal = horizontal.map(|v| -v);
        }
        if face.loops.len() != 1 {
            return Err(unsupported(
                "surface finish requires one closed four-line rectangular trim without holes",
            ));
        }
        let loop_ = brep
            .loop_(face.loops[0])
            .map_err(|_| malformed("native wall loop is absent"))?;
        let lu_id = loop_
            .loopuse
            .ok_or_else(|| malformed("native wall loopuse is absent"))?;
        let lu = brep
            .loopuse(lu_id)
            .map_err(|_| malformed("native wall loopuse is absent"))?;
        let LoopuseStart::Edgeuse(Some(first)) = lu.start else {
            return Err(unsupported("native wall requires an explicit coedge cycle"));
        };
        if require_supporting_plane {
            for edge in &self.original_source().coedges {
                work.charge(1, cancel)?;
                for point in edge.vertex_points_mm {
                    let residual = dot(sub(point, native_origin), outward);
                    if !residual.is_finite() {
                        return Err(malformed("nonfinite original supporting-plane witness"));
                    }
                    if residual > RESIDUAL_MM {
                        return Err(unsupported(
                            "selected wall has original source material beyond its supporting plane",
                        ));
                    }
                }
            }
            for (other_index, &other_id) in self.face_ids().iter().enumerate() {
                work.charge(1, cancel)?;
                if other_index == index {
                    continue;
                }
                let other_surface = self
                    .face_surface(other_id)
                    .ok_or_else(|| malformed("native supporting face has no carrier"))?;
                if let SurfaceKind::Plane(other_plane) = other_surface.kind() {
                    let position = other_plane.position();
                    let p = position.origin();
                    let x = position.x_axis();
                    let y = position.y_axis();
                    let origin_mm = [p.x, p.y, p.z];
                    let other_normal = unit([
                        x.y * y.z - x.z * y.y,
                        x.z * y.x - x.x * y.z,
                        x.x * y.y - x.y * y.x,
                    ])?;
                    let residual = dot(sub(origin_mm, native_origin), outward);
                    if !origin_mm.iter().all(|v| v.is_finite()) || !residual.is_finite() {
                        return Err(malformed("native supporting-plane comparison is nonfinite"));
                    }
                    if dot(other_normal, outward).abs() >= 1.0 - ANGULAR
                        && residual.abs() <= RESIDUAL_MM
                    {
                        return Err(unsupported(
                            "selected supporting plane has ambiguous additional native face trims",
                        ));
                    }
                }
            }
        }
        let mut current = first;
        let owned_source = if let Some(source) = precomputed_source
            && require_supporting_plane
        {
            let _ = source;
            None
        } else {
            Some(
                if require_supporting_plane {
                    super::prepare_finish_source(self, work, cancel)
                } else {
                    let allowance = crate::analysis::MAX_SCRATCH_ALLOCATION_BYTES
                        .checked_sub(self.retained_query_proof_bytes())
                        .ok_or_else(|| {
                            GeometryError::new(
                                GeometryErrorCode::ResourceLimit,
                                "retained native proof exhausts rectangular-face allowance",
                            )
                        })?;
                    super::PreparedNativeTrimSource::prepare_material(self, allowance, work, cancel)
                }
                .map_err(|error| {
                    GeometryError::new(
                        error.code,
                        format!("rectangular face source: {}", error.message),
                    )
                })?,
            )
        };
        let source = if require_supporting_plane {
            precomputed_source
                .or(owned_source.as_ref())
                .expect("supporting-plane source prepared")
        } else {
            owned_source.as_ref().expect("material source prepared")
        };
        let remaining = crate::analysis::MAX_SCRATCH_ALLOCATION_BYTES
            .checked_sub(self.retained_query_proof_bytes())
            .and_then(|bytes| bytes.checked_sub(source.retained_bytes()))
            .ok_or_else(|| {
                GeometryError::new(
                    GeometryErrorCode::ResourceLimit,
                    "original wall source exhausts endpoint allocation cap",
                )
            })?;
        let domain = source
            .face_domain(index)
            .ok_or_else(|| malformed("original wall face domain is absent"))?;
        let mut points = [[0.0; 3]; 4];
        let mut edges = [None; 4];
        let mut vertices = [None; 4];
        let mut previous_back = None;
        for i in 0..4 {
            work.charge(1, cancel)?;
            if i != 0 && current == first {
                return Err(unsupported("native wall has fewer than four trim edges"));
            }
            let eu = brep
                .edgeuse(current)
                .map_err(|_| malformed("native wall coedge is absent"))?;
            if eu.owner != EdgeuseOwner::Loopuse(Some(lu_id)) {
                return Err(malformed("native wall coedge enters a foreign loopuse"));
            }
            let edge_id = eu
                .edge
                .ok_or_else(|| malformed("native wall coedge lacks an edge"))?;
            let edge = brep
                .edge(edge_id)
                .map_err(|_| malformed("native wall edge is absent"))?;
            let forward = match eu.orientation {
                OrientType::Same => true,
                OrientType::Opposite => false,
                _ => return Err(malformed("native wall coedge lacks orientation")),
            };
            let [front_id, back_id] = if forward {
                edge.vertices
            } else {
                [edge.vertices[1], edge.vertices[0]]
            };
            if previous_back.is_some_and(|id| id != front_id)
                || edges[..i].contains(&Some(edge_id))
                || vertices[..i].contains(&Some(front_id))
            {
                return Err(unsupported(
                    "native wall trim does not have four distinct connected corners and edges",
                ));
            }
            edges[i] = Some(edge_id);
            vertices[i] = Some(front_id);
            previous_back = Some(back_id);
            let p = brep
                .vertex(front_id)
                .map_err(|_| malformed("native wall corner is absent"))?
                .point;
            let b = brep
                .vertex(back_id)
                .map_err(|_| malformed("native wall corner is absent"))?
                .point;
            points[i] = [p.x, p.y, p.z];
            let curve = self
                .edge_curve(edge_id)
                .ok_or_else(|| malformed("native wall edge curve is absent"))?;
            let coedge = domain
                .coedges()
                .iter()
                .position(|coedge| coedge.edgeuse == current)
                .ok_or_else(|| malformed("original wall coedge binding is absent"))?;
            if require_supporting_plane {
                if crate::parametric::CurveEvaluator::exact_affine_coefficients(
                    domain.original_spatial_restriction(coedge)?,
                    work,
                    cancel,
                )
                .map_err(|error| {
                    GeometryError::new(
                        error.code,
                        format!("rectangular original line: {}", error.message),
                    )
                })?
                .is_none()
                {
                    return Err(GeometryError::new(
                        GeometryErrorCode::ParameterCorrespondenceUnavailable,
                        "original wall edge lacks bounded exact affine authority",
                    ));
                }
                if !native_line_matches(
                    curve,
                    [edge.interval.min(), edge.interval.max()],
                    remaining,
                    forward,
                    [points[i], [b.x, b.y, b.z]],
                    work,
                    cancel,
                )
                .map_err(|error| {
                    GeometryError::new(
                        error.code,
                        format!("rectangular native line: {}", error.message),
                    )
                })? {
                    return Err(malformed(
                        "native wall line disagrees with its bounded source edge",
                    ));
                }
            } else {
                let coedge = &domain.coedges()[coedge];
                if !native_trim_line_matches(
                    surface,
                    coedge.curve(),
                    coedge.uv_range,
                    forward,
                    [points[i], [b.x, b.y, b.z]],
                    work,
                    cancel,
                )? {
                    return Err(unsupported(
                        "native trimmed edge lacks complete straight rectangular coverage",
                    ));
                }
            }
            let residual = dot(sub(points[i], native_origin), outward);
            if !points[i].iter().all(|v| v.is_finite())
                || !residual.is_finite()
                || residual.abs() > RESIDUAL_MM
            {
                return Err(malformed(
                    "native wall corner is nonfinite or off its supporting carrier",
                ));
            }
            let next = eu
                .ccw
                .ok_or_else(|| malformed("native wall coedge cycle is open"))?;
            if brep
                .edgeuse(next)
                .map_err(|_| malformed("native wall successor is absent"))?
                .cw
                != Some(current)
            {
                return Err(malformed("native wall coedge links are inconsistent"));
            }
            current = next;
        }
        if current != first || previous_back != vertices[0] {
            return Err(unsupported(
                "surface finish requires one closed four-line rectangular trim without holes",
            ));
        }
        let coordinate = points.map(|p| [dot(sub(p, points[0]), horizontal), p[2]]);
        if !coordinate.iter().flatten().all(|v| v.is_finite()) {
            return Err(malformed("native wall span is nonfinite"));
        }
        let min_h = coordinate
            .iter()
            .map(|p| p[0])
            .fold(f64::INFINITY, f64::min);
        let max_h = coordinate
            .iter()
            .map(|p| p[0])
            .fold(f64::NEG_INFINITY, f64::max);
        let min_z = coordinate
            .iter()
            .map(|p| p[1])
            .fold(f64::INFINITY, f64::min);
        let max_z = coordinate
            .iter()
            .map(|p| p[1])
            .fold(f64::NEG_INFINITY, f64::max);
        let width = max_h - min_h;
        let height = max_z - min_z;
        if !width.is_finite()
            || !height.is_finite()
            || width <= 2.0 * RESIDUAL_MM
            || height <= 2.0 * RESIDUAL_MM
        {
            return Err(unsupported(
                "native rectangular wall has no finite nondegenerate span",
            ));
        }
        let mut corners = [0u8; 4];
        let mut seen = 0u8;
        let mut origin_index = 0;
        for (i, p) in coordinate.iter().enumerate() {
            let h = if (p[0] - min_h).abs() <= RESIDUAL_MM {
                0
            } else if (p[0] - max_h).abs() <= RESIDUAL_MM {
                1
            } else {
                return Err(unsupported(
                    "native wall trim is not a rectangle in local horizontal/Z coordinates",
                ));
            };
            let z = if (p[1] - min_z).abs() <= RESIDUAL_MM {
                0
            } else if (p[1] - max_z).abs() <= RESIDUAL_MM {
                2
            } else {
                return Err(unsupported(
                    "native wall trim is not a rectangle in local horizontal/Z coordinates",
                ));
            };
            let corner = h | z;
            if seen & (1 << corner) != 0 {
                return Err(unsupported(
                    "native rectangular wall repeats a geometric corner",
                ));
            }
            seen |= 1 << corner;
            corners[i] = corner;
            if corner == 0 {
                origin_index = i;
            }
        }
        for i in 0..4 {
            if !matches!(corners[i] ^ corners[(i + 1) % 4], 1 | 2) {
                return Err(unsupported(
                    "native rectangular wall contains diagonal or crossing trim edges",
                ));
            }
        }
        let e0 = unit(sub(points[1], points[0]))?;
        let e1 = unit(sub(points[2], points[1]))?;
        let cross = [
            e0[1] * e1[2] - e0[2] * e1[1],
            e0[2] * e1[0] - e0[0] * e1[2],
            e0[0] * e1[1] - e0[1] * e1[0],
        ];
        let winding = dot(cross, outward) * if orientation { 1.0 } else { -1.0 };
        if !winding.is_finite() || winding < 1.0 - ANGULAR {
            return Err(unsupported(
                "native rectangular trim is not the oriented outer material boundary",
            ));
        }
        let _ = source;
        drop(owned_source);
        let z_span = if require_supporting_plane {
            let (z_span, support_span) = if let Some(axes) = precomputed_axes
                && let Some(idx) = super::AXIS_DIRECTIONS
                    .iter()
                    .position(|dir| *dir == outward)
            {
                (axes[4], axes[idx])
            } else {
                let spans =
                    super::finish_support_extents(self, &[[0.0, 0.0, 1.0], outward], work, cancel)?;
                (spans[0], spans[1])
            };
            if (min_z - z_span[0]).abs() > RESIDUAL_MM || (max_z - z_span[1]).abs() > RESIDUAL_MM {
                return Err(unsupported(
                    "surface finish requires a native wall spanning the complete local source height",
                ));
            }
            let support = dot(points[origin_index], outward);
            if !support.is_finite() || (support_span[1] - support).abs() > RESIDUAL_MM {
                return Err(unsupported(
                    "selected native wall is recessed or is not an outward supporting material plane",
                ));
            }
            z_span
        } else {
            [min_z, max_z]
        };
        let mut origin = points[origin_index];
        origin[2] = z_span[0];
        check_cancel(cancel)?;
        Ok(VerticalRectangularFace {
            origin_mm: origin,
            horizontal_direction: horizontal,
            outward_normal: outward,
            width_mm: width,
            min_z_mm: z_span[0],
            max_z_mm: z_span[1],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solidcore::curve::line::Line;
    use solidcore::geom::vector3d::Point3;

    #[test]
    fn native_trim_rectangle_requires_whole_image_and_regular_direction_not_just_endpoints() {
        use solidcore::nurbs::{b_spline_curve::BSplineCurve, crv_basic, math::CPoint};
        use solidcore::surface::{plane::Plane, surface::Surface};
        use solidcore::{Vec2, Vec3, geom::extent2d::Extent2d};
        let surface = Surface::new(SurfaceKind::Plane(Plane::new(
            Point3::new(0.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            Vec2::new(1.0, 1.0),
            &Extent2d::from_bounds(0.0, 0.0, 2.0, 1.0),
        )));
        let endpoints = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]];
        let line: Curve =
            Line::from_points(Point3::new(0.0, 0.0, 0.0), Point3::new(1.0, 0.0, 0.0), 2).into();
        let cancel = AtomicBool::new(false);
        let mut work = GeometryWorkBudget::query();
        assert!(
            native_trim_line_matches(
                &surface,
                &line,
                [0.0, 1.0],
                true,
                endpoints,
                &mut work,
                &cancel
            )
            .unwrap()
        );
        assert!(
            !native_trim_line_matches(
                &surface,
                &line,
                [0.25, 0.75],
                true,
                endpoints,
                &mut work,
                &cancel
            )
            .unwrap()
        );
        assert!(
            !native_trim_line_matches(
                &surface,
                &line,
                [0.0, 1.0],
                false,
                endpoints,
                &mut work,
                &cancel
            )
            .unwrap()
        );
        for middle in [[0.5, 0.25], [2.0, 0.0]] {
            let raw = crv_basic::Curve::new(
                vec![
                    CPoint::new(0.0, 0.0, 0.0, 1.0),
                    CPoint::new(middle[0], middle[1], 0.0, 1.0),
                    CPoint::new(1.0, 0.0, 0.0, 1.0),
                ],
                2,
                vec![0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
            )
            .unwrap();
            let curve: Curve = BSplineCurve::from_nurb(raw, 2, true).into();
            assert!(
                !native_trim_line_matches(
                    &surface,
                    &curve,
                    [0.0, 1.0],
                    true,
                    endpoints,
                    &mut work,
                    &cancel
                )
                .unwrap()
            );
        }
        assert_eq!(
            native_trim_line_matches(
                &surface,
                &line,
                [0.0, 1.0],
                true,
                endpoints,
                &mut work,
                &AtomicBool::new(true)
            )
            .unwrap_err()
            .code,
            GeometryErrorCode::Cancelled
        );
    }

    #[test]
    fn native_line_uses_actual_bounded_range_endpoints_and_coedge_sense() {
        let curve: Curve =
            Line::from_points(Point3::new(6.0, 0.0, 0.0), Point3::new(8.0, 0.0, 0.0), 3).into();
        let mut work = GeometryWorkBudget::new(100_000);
        let cancel = AtomicBool::new(false);
        assert!(
            native_line_matches(
                &curve,
                [
                    curve.natural_interval().min(),
                    curve.natural_interval().max()
                ],
                crate::analysis::MAX_SCRATCH_ALLOCATION_BYTES,
                true,
                [[6.0, 0.0, 0.0], [8.0, 0.0, 0.0]],
                &mut work,
                &cancel
            )
            .unwrap()
        );
        assert!(
            native_line_matches(
                &curve,
                [
                    curve.natural_interval().min(),
                    curve.natural_interval().max()
                ],
                crate::analysis::MAX_SCRATCH_ALLOCATION_BYTES,
                false,
                [[8.0, 0.0, 0.0], [6.0, 0.0, 0.0]],
                &mut work,
                &cancel
            )
            .unwrap()
        );
        assert!(
            !native_line_matches(
                &curve,
                [
                    curve.natural_interval().min(),
                    curve.natural_interval().max()
                ],
                crate::analysis::MAX_SCRATCH_ALLOCATION_BYTES,
                true,
                [[8.0, 0.0, 0.0], [6.0, 0.0, 0.0]],
                &mut work,
                &cancel
            )
            .unwrap()
        );
        assert!(
            !native_line_matches(
                &curve,
                [
                    curve.natural_interval().min(),
                    curve.natural_interval().max()
                ],
                crate::analysis::MAX_SCRATCH_ALLOCATION_BYTES,
                true,
                [[2.0, 0.0, 0.0], [3.0, 0.0, 0.0]],
                &mut work,
                &cancel
            )
            .unwrap()
        );
        assert!(
            native_line_matches(
                &curve,
                [0.25, 0.75],
                crate::analysis::MAX_SCRATCH_ALLOCATION_BYTES,
                true,
                [[6.5, 0.0, 0.0], [7.5, 0.0, 0.0]],
                &mut work,
                &cancel
            )
            .unwrap()
        );
    }
}
