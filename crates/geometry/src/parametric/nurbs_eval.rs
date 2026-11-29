// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Bounds on the stored homogeneous coefficients, without rounded knot insertion.
//! Closed queries retain both incident one-sided jets at every original knot.
//! Axis-constant homogeneous components retain exact zero derivatives on each
//! piece; recentering still carries weight derivatives through rational division.

use super::interval::Interval;
use crate::exact_coefficient::ExactCoefficient;
use crate::{GeometryError, GeometryWorkBudget};
use solidcore::nurbs::{b_spline_surface::BSplineSurface, srf_basic::Surface};
use spiling_contracts::geometry::GeometryErrorCode;
use std::sync::atomic::AtomicBool;

pub const MAX_INTERVAL_DEGREE: usize = 32;
pub const BASIS_SCRATCH_BYTES: usize =
    std::mem::size_of::<[[Interval; 4]; MAX_INTERVAL_DEGREE + 2]>();
pub const SURFACE_EVALUATION_SCRATCH_BYTES: usize = 3 * BASIS_SCRATCH_BYTES
    + std::mem::size_of::<[[[Interval; 4]; 4]; 4]>()
    + 3 * std::mem::size_of::<SurfaceTensor>()
    + std::mem::size_of::<([f64; 3], [f64; 4], Option<Interval>, [usize; 8])>()
    + std::mem::size_of::<([[f64; 4]; 3], [u8; 2])>()
    + std::mem::size_of::<(
        DerivativeControls,
        Option<[Interval; 3]>,
        [Interval; 3],
        [Interval; 2],
        [usize; 8],
    )>();
pub(super) const DISPLAY_AFFINE_SCRATCH_BYTES: usize = 10 * std::mem::size_of::<ExactCoefficient>()
    + 3 * std::mem::size_of::<[RationalAffineAxis; 2]>()
    + std::mem::size_of::<SurfaceTensor>()
    + std::mem::size_of::<super::SurfaceEnclosure>();
const ZERO: Interval = Interval::point(0.0);
type DerivativeControls = [[[Interval; 3]; 4]; 4];

#[derive(Clone, Copy, Default)]
struct RationalAffineAxis {
    derivative: [Option<Interval>; 3],
    constant_base: [bool; 3],
}

/// A clamped two-row linear axis with equal paired weights has
/// S(s,t)=F(s)+t*g exactly when each homogeneous row difference is w(s)*g.
/// Cross-multiply literal differences before division; rounded Cartesian
/// equality or a small residual supplies no affine authority. This optional
/// identity never replaces the query's rational denominator proof.
fn rational_affine_axis(
    surface: &Surface,
    span: [usize; 2],
    axis: usize,
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<RationalAffineAxis, GeometryError> {
    let degree = if axis == 0 { surface.q() } else { surface.p() };
    rational_affine_axis_controls(
        surface,
        [span[1 - axis] - degree, span[1 - axis]],
        axis,
        work,
        cancel,
    )
}

fn rational_affine_axis_controls(
    surface: &Surface,
    controls: [usize; 2],
    axis: usize,
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<RationalAffineAxis, GeometryError> {
    let degrees = [surface.p(), surface.q()];
    let counts = [surface.n() + 1, surface.m() + 1];
    if counts[axis] != 2 || degrees[axis] != 1 {
        return Ok(RationalAffineAxis::default());
    }
    let knots = if axis == 0 {
        surface.u_knots()
    } else {
        surface.v_knots()
    };
    if knots.len() != 4 || knots[0] != knots[1] || knots[2] != knots[3] || knots[1] >= knots[2] {
        return Ok(RationalAffineAxis::default());
    }
    let at = |fixed, other| {
        let (i, j) = if axis == 0 {
            (fixed, other)
        } else {
            (other, fixed)
        };
        let c = surface.cpt(i, j).ok()?;
        let point = [c.x, c.y, c.z, c.w];
        point.iter().all(|value| value.is_finite()).then_some(point)
    };
    let first = controls[0];
    let (Some(a), Some(b)) = (at(0, first), at(1, first)) else {
        return Ok(RationalAffineAxis::default());
    };
    if a[3] == 0.0 || a[3] != b[3] {
        return Ok(RationalAffineAxis::default());
    }
    let length = Interval::point(knots[2]).sub(Interval::point(knots[1]));
    let mut result = [None; 3];
    let mut constant_base = [true; 3];
    for (k, value) in result.iter_mut().enumerate() {
        *value = Interval::point(b[k])
            .sub(Interval::point(a[k]))
            .div(Interval::point(a[3]))
            .and_then(|value| value.div(length))
            .ok()
            .filter(|value| value.lo.is_finite() && value.hi.is_finite());
    }
    for other in first..=controls[1] {
        work.charge(1, cancel)?;
        let (Some(c), Some(d)) = (at(0, other), at(1, other)) else {
            return Ok(RationalAffineAxis::default());
        };
        if c[3] != d[3] {
            return Ok(RationalAffineAxis::default());
        }
        for (k, value) in result.iter_mut().enumerate() {
            if value.is_none() {
                continue;
            }
            let (Some(delta), Some(reference)) = (
                ExactCoefficient::difference(d[k], c[k]),
                ExactCoefficient::difference(b[k], a[k]),
            ) else {
                *value = None;
                continue;
            };
            let (Some(mut delta), Some(reference)) = (
                delta.product(&ExactCoefficient::point(a[3]), work, cancel)?,
                reference.product(&ExactCoefficient::point(c[3]), work, cancel)?,
            ) else {
                *value = None;
                continue;
            };
            if delta.subtract(&reference).is_none() || delta.sign() != 0 {
                *value = None;
            }
            if !constant_base[k] || value.is_none() {
                continue;
            }
            let (Some(mut base), Some(reference)) = (
                ExactCoefficient::point(c[k]).product(
                    &ExactCoefficient::point(a[3]),
                    work,
                    cancel,
                )?,
                ExactCoefficient::point(a[k]).product(
                    &ExactCoefficient::point(c[3]),
                    work,
                    cancel,
                )?,
            ) else {
                constant_base[k] = false;
                continue;
            };
            constant_base[k] = base.subtract(&reference).is_some() && base.sign() == 0;
        }
    }
    Ok(RationalAffineAxis {
        derivative: result,
        constant_base,
    })
}

pub(super) fn rational_affine_functional_gradient(
    surface: &Surface,
    direction: [Interval; 3],
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<Option<[Interval; 2]>, GeometryError> {
    if !surface.is_rational() {
        return Ok(None);
    }
    let bounds = [
        rational_affine_axis_controls(surface, [0, surface.m()], 0, work, cancel)?,
        rational_affine_axis_controls(surface, [0, surface.n()], 1, work, cancel)?,
    ];
    let mut gradient = [ZERO; 2];
    for (coordinate, coefficient) in direction.into_iter().enumerate() {
        Interval::new(coefficient.lo, coefficient.hi)?;
        if coefficient == ZERO {
            continue;
        }
        let Some((axis, derivative)) = bounds.iter().enumerate().find_map(|(axis, bound)| {
            bound.constant_base[coordinate]
                .then_some(bound.derivative[coordinate])
                .flatten()
                .map(|derivative| (axis, derivative))
        }) else {
            return Ok(None);
        };
        gradient[axis] = gradient[axis].add(coefficient.mul(derivative));
    }
    Ok(Some(gradient))
}

/// Optional same-carrier derivative refinement for display interpolation.
/// Every closed active knot rectangle must supply the same component identity;
/// one declined piece leaves that component's original enclosure untouched.
pub(super) fn tighten_display_affine_tensor(
    surface: &Surface,
    uv: [[f64; 2]; 2],
    order: usize,
    jet: &mut SurfaceTensor,
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<(), GeometryError> {
    if !surface.is_rational() || order == 0 {
        return Ok(());
    }
    if order > 3 {
        return Err(conditioning(
            "affine display derivative order exceeds three",
        ));
    }
    let (p, q) = surface.degrees();
    let (uk, vk) = (surface.u_knots(), surface.v_knots());
    let (nu, nv) = (surface.n() + 1, surface.m() + 1);
    validate_knots(uk, p, nu, uv[0], work, cancel)?;
    validate_knots(vk, q, nv, uv[1], work, cancel)?;
    let mut aggregate: Option<[RationalAffineAxis; 2]> = None;
    let u_spans = closed_span_range(uk, p, nu, uv[0], work, cancel)?;
    let v_spans = closed_span_range(vk, q, nv, uv[1], work, cancel)?;
    for us in u_spans {
        work.charge(1, cancel)?;
        if uk[us] == uk[us + 1] || uk[us] > uv[0][1] || uk[us + 1] < uv[0][0] {
            continue;
        }
        for vs in v_spans.clone() {
            work.charge(1, cancel)?;
            if vk[vs] == vk[vs + 1] || vk[vs] > uv[1][1] || vk[vs + 1] < uv[1][0] {
                continue;
            }
            let bounds = [
                rational_affine_axis(surface, [us, vs], 0, work, cancel)?,
                rational_affine_axis(surface, [us, vs], 1, work, cancel)?,
            ];
            aggregate = Some(match aggregate {
                None => bounds,
                Some(previous) => std::array::from_fn(|axis| RationalAffineAxis {
                    derivative: std::array::from_fn(|k| {
                        match (previous[axis].derivative[k], bounds[axis].derivative[k]) {
                            (Some(a), Some(b)) => Some(a.hull(b)),
                            _ => None,
                        }
                    }),
                    constant_base: std::array::from_fn(|k| {
                        previous[axis].constant_base[k] && bounds[axis].constant_base[k]
                    }),
                }),
            });
        }
    }
    let bounds = aggregate.ok_or_else(|| conditioning("no complete affine display knot span"))?;
    for (axis, derivatives) in bounds.into_iter().enumerate() {
        for (a, row) in jet.iter_mut().enumerate().take(order + 1) {
            for (b, derivative) in row.iter_mut().enumerate().take(order - a + 1) {
                let orders = [a, b];
                if a + b == 0 {
                    continue;
                }
                for (k, (value, bound)) in derivative
                    .iter_mut()
                    .zip(derivatives.derivative)
                    .enumerate()
                {
                    if let Some(bound) = bound {
                        if orders[axis] == 0 && !derivatives.constant_base[k] {
                            continue;
                        }
                        let bound = if orders[axis] == 1 && orders[1 - axis] == 0 {
                            bound
                        } else {
                            ZERO
                        };
                        *value = value.intersect(bound)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Convex enclosure of one polynomial derivative on one original knot cell.
/// Differentiate literal coefficients before evaluating basis intervals: a
/// constant derivative must not inherit an independent partition-of-unity sum.
/// The reduced-degree basis is nonnegative and sums to one on this cell.
fn polynomial_derivative_hull(
    surface: &Surface,
    span: [usize; 2],
    derivative: [usize; 2],
    controls: &mut DerivativeControls,
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<[Interval; 3], GeometryError> {
    let (p, q) = surface.degrees();
    let [a, b] = derivative;
    if a > 3 || b > 3 {
        return Err(conditioning(
            "polynomial derivative stencil exceeds order three",
        ));
    }
    if a > p || b > q {
        return Ok([ZERO; 3]);
    }
    let (uk, vk) = (surface.u_knots(), surface.v_knots());
    let mut hull: Option<[Interval; 3]> = None;
    for i in span[0] - p..=span[0] - a {
        for j in span[1] - q..=span[1] - b {
            for (x, row) in controls.iter_mut().enumerate().take(a + 1) {
                for (y, point) in row.iter_mut().enumerate().take(b + 1) {
                    work.charge(1, cancel)?;
                    let c = surface
                        .cpt(i + x, j + y)
                        .map_err(|_| conditioning("missing polynomial derivative coefficient"))?;
                    *point = [c.x, c.y, c.z].map(Interval::point);
                }
            }
            // Left-to-right updates read the next, not-yet-updated coefficient
            // in each pass. Reduced knot vectors remove one slot at each end.
            for order in 1..=a {
                for x in 0..=a - order {
                    let denominator =
                        Interval::point(uk[i + x + p + 1]).sub(Interval::point(uk[i + x + order]));
                    if denominator.lo <= 0.0 {
                        return Err(conditioning(
                            "polynomial u derivative has no positive knot support",
                        ));
                    }
                    let factor = Interval::point((p - order + 1) as f64).div(denominator)?;
                    let (left, right) = controls.split_at_mut(x + 1);
                    for (current, next) in left[x].iter_mut().zip(&right[0]).take(b + 1) {
                        work.charge(1, cancel)?;
                        *current = std::array::from_fn(|k| next[k].sub(current[k]).mul(factor));
                    }
                }
            }
            for order in 1..=b {
                for y in 0..=b - order {
                    work.charge(1, cancel)?;
                    let denominator =
                        Interval::point(vk[j + y + q + 1]).sub(Interval::point(vk[j + y + order]));
                    if denominator.lo <= 0.0 {
                        return Err(conditioning(
                            "polynomial v derivative has no positive knot support",
                        ));
                    }
                    let factor = Interval::point((q - order + 1) as f64).div(denominator)?;
                    controls[0][y] = std::array::from_fn(|k| {
                        controls[0][y + 1][k].sub(controls[0][y][k]).mul(factor)
                    });
                }
            }
            let value = controls[0][0];
            for coordinate in value {
                Interval::new(coordinate.lo, coordinate.hi)?;
            }
            hull = Some(hull.map_or(value, |old| std::array::from_fn(|k| old[k].hull(value[k]))));
        }
    }
    hull.ok_or_else(|| conditioning("polynomial derivative has no active control stencil"))
}

#[derive(Debug, Clone, Copy)]
pub struct SurfaceEnclosure {
    pub position: [Interval; 3],
    pub du: [Interval; 3],
    pub dv: [Interval; 3],
    pub duu: [Interval; 3],
    pub duv: [Interval; 3],
    pub dvv: [Interval; 3],
}
impl SurfaceEnclosure {
    pub fn hull(self, other: Self) -> Self {
        Self {
            position: std::array::from_fn(|i| self.position[i].hull(other.position[i])),
            du: std::array::from_fn(|i| self.du[i].hull(other.du[i])),
            dv: std::array::from_fn(|i| self.dv[i].hull(other.dv[i])),
            duu: std::array::from_fn(|i| self.duu[i].hull(other.duu[i])),
            duv: std::array::from_fn(|i| self.duv[i].hull(other.duv[i])),
            dvv: std::array::from_fn(|i| self.dvv[i].hull(other.dvv[i])),
        }
    }
}
pub(super) fn conditioning(message: &str) -> GeometryError {
    GeometryError::new(GeometryErrorCode::ConditioningFailure, message)
}

pub(crate) fn validate_knots(
    knots: &[f64],
    degree: usize,
    count: usize,
    range: [f64; 2],
    work: &GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<(), GeometryError> {
    work.charge(1, cancel)?;
    Interval::new(range[0], range[1])?;
    if degree > MAX_INTERVAL_DEGREE {
        return Err(GeometryError::new(
            GeometryErrorCode::ResourceLimit,
            "interval spline degree limit exceeded",
        ));
    }
    if count <= degree || count.checked_add(degree + 1) != Some(knots.len()) {
        return Err(conditioning("invalid original spline knot/control counts"));
    }
    let mut multiplicity = 1;
    for pair in knots.windows(2) {
        work.charge(1, cancel)?;
        if !pair[0].is_finite() || !pair[1].is_finite() || pair[0] > pair[1] {
            return Err(conditioning("nonfinite or unordered original knots"));
        }
        multiplicity = if pair[0] == pair[1] {
            multiplicity + 1
        } else {
            1
        };
        if multiplicity > degree + 1 {
            return Err(conditioning(
                "original knot multiplicity exceeds degree plus one",
            ));
        }
    }
    if knots[degree] >= knots[count] || range[0] < knots[degree] || range[1] > knots[count] {
        return Err(conditioning(&format!(
            "query extends outside complete active spline domain: query={range:?}, active=[{},{}], degree={degree}, controls={count}",
            knots[degree], knots[count]
        )));
    }
    Ok(())
}

/// Cox-de Boor on one literal nonzero knot span. Recurrences and knot differences
/// are interval operations; no Bezier conversion or rounded control net is trusted.
/// Writes active rows into `values[..=degree]`.
#[expect(
    clippy::too_many_arguments,
    reason = "Out-parameter avoids returning a 2 KiB stack array by value across hot NURBS span evaluations"
)]
pub(crate) fn basis_jet(
    knots: &[f64],
    degree: usize,
    span: usize,
    range: [f64; 2],
    order: usize,
    work: &GeometryWorkBudget,
    cancel: &AtomicBool,
    values: &mut [[Interval; 4]; MAX_INTERVAL_DEGREE + 2],
) -> Result<(), GeometryError> {
    let t = Interval::new(range[0], range[1])?;
    let total_steps = (degree * (degree + 3) / 2) as u64;
    if total_steps != 0 {
        work.charge(total_steps, cancel)?;
    }
    for row in &mut values[..degree + 1] {
        *row = [ZERO; 4];
    }
    values[degree][0] = Interval::point(1.0);
    let start = span - degree;
    for d in 1..degree + 1 {
        let j_min = degree - d;
        for j in j_min..degree + 1 {
            let i = start + j;
            let mut value = [ZERO; 4];
            if j > j_min && knots[i] != knots[i + d] {
                let denominator = Interval::point(knots[i + d]).sub(Interval::point(knots[i]));
                let factor = t.sub(Interval::point(knots[i])).div(denominator)?;
                let prev = values[j];
                value[0] = value[0].add(factor.mul(prev[0]));
                if order > 0 {
                    let derivative = Interval::point(1.0).div(denominator)?;
                    for n in 1..order + 1 {
                        value[n] = value[n]
                            .add(factor.mul(prev[n]))
                            .add(Interval::point(n as f64).mul(derivative).mul(prev[n - 1]));
                    }
                }
            }
            if j < degree && knots[i + 1] != knots[i + d + 1] {
                let denominator =
                    Interval::point(knots[i + d + 1]).sub(Interval::point(knots[i + 1]));
                let factor = Interval::point(knots[i + d + 1]).sub(t).div(denominator)?;
                let prev = values[j + 1];
                value[0] = value[0].add(factor.mul(prev[0]));
                if order > 0 {
                    let derivative = Interval::point(-1.0).div(denominator)?;
                    for n in 1..order + 1 {
                        value[n] = value[n]
                            .add(factor.mul(prev[n]))
                            .add(Interval::point(n as f64).mul(derivative).mul(prev[n - 1]));
                    }
                }
            }
            // Basis positivity and partition of unity are exact on this span.
            value[0] = value[0].intersect(Interval { lo: 0.0, hi: 1.0 })?;
            values[j] = value;
        }
    }
    Ok(())
}

pub(crate) fn binomial(n: usize, k: usize) -> f64 {
    match (n, k) {
        (_, 0) => 1.0,
        (1, 1) => 1.0,
        (2, 1) => 2.0,
        (2, 2) => 1.0,
        (3, 1) | (3, 2) => 3.0,
        (3, 3) => 1.0,
        _ => 0.0,
    }
}

pub fn evaluate_nurbs_surface_jet(
    surface: &Surface,
    uv: [[f64; 2]; 2],
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<SurfaceEnclosure, GeometryError> {
    evaluate_nurbs_surface_order(surface, uv, 2, work, cancel)
}

pub(crate) type SurfaceTensor = [[[Interval; 3]; 4]; 4];

pub(super) fn evaluate_nurbs_surface_order(
    surface: &Surface,
    uv: [[f64; 2]; 2],
    order: usize,
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<SurfaceEnclosure, GeometryError> {
    let j = evaluate_nurbs_surface_tensor(surface, uv, order, work, cancel)?;
    Ok(SurfaceEnclosure {
        position: j[0][0],
        du: j[1][0],
        dv: j[0][1],
        duu: j[2][0],
        duv: j[1][1],
        dvv: j[0][2],
    })
}

fn closed_span_range(
    knots: &[f64],
    degree: usize,
    count: usize,
    range: [f64; 2],
    work: &GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<std::ops::Range<usize>, GeometryError> {
    work.charge(2 * (knots.len().max(1).ilog2() as u64 + 2), cancel)?;
    Ok(knots
        .partition_point(|value| *value < range[0])
        .saturating_sub(1)
        .max(degree)..knots.partition_point(|value| *value <= range[1]).min(count))
}

/// The single active coefficient of a zero-order basis that is exactly one-hot (point values,
/// one exactly one and the rest exactly zero), as on a full-multiplicity knot.
fn one_hot(basis: &[[Interval; 4]]) -> Option<usize> {
    let mut hot = None;
    for (index, jet) in basis.iter().enumerate() {
        let value = jet[0];
        if value == Interval::point(1.0) && hot.is_none() {
            hot = Some(index);
        } else if value != Interval::point(0.0) {
            return None;
        }
    }
    hot
}

pub(super) fn evaluate_nurbs_surface_tensor(
    surface: &Surface,
    uv: [[f64; 2]; 2],
    order: usize,
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<SurfaceTensor, GeometryError> {
    evaluate_nurbs_surface_tensor_about(surface, uv, order, None, work, cancel)
}

pub(super) fn evaluate_nurbs_surface_tensor_about(
    surface: &Surface,
    uv: [[f64; 2]; 2],
    order: usize,
    origin: Option<[f64; 3]>,
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<SurfaceTensor, GeometryError> {
    if order > 3 {
        return Err(conditioning("surface derivative order exceeds three"));
    }
    let (p, q) = surface.degrees();
    let uk = surface.u_knots();
    let vk = surface.v_knots();
    let indices = surface.indices();
    let nu = indices.n + 1;
    let nv = indices.m + 1;
    let stored_rational = surface.is_rational();
    validate_knots(uk, p, nu, uv[0], work, cancel)?;
    validate_knots(vk, q, nv, uv[1], work, cancel)?;
    let u_spans = closed_span_range(uk, p, nu, uv[0], work, cancel)?;
    let v_spans = closed_span_range(vk, q, nv, uv[1], work, cancel)?;
    let mut result: Option<SurfaceTensor> = None;
    let mut derivative_controls = [[[ZERO; 3]; 4]; 4];
    let mut ub = [[ZERO; 4]; MAX_INTERVAL_DEGREE + 2];
    let mut vb = [[ZERO; 4]; MAX_INTERVAL_DEGREE + 2];
    for us in u_spans {
        work.charge_mut(1, cancel)?;
        if uk[us] == uk[us + 1] || uk[us] > uv[0][1] || uk[us + 1] < uv[0][0] {
            continue;
        }
        let ur = [uv[0][0].max(uk[us]), uv[0][1].min(uk[us + 1])];
        basis_jet(uk, p, us, ur, order, work, cancel, &mut ub)?;
        for vs in v_spans.clone() {
            work.charge_mut(1, cancel)?;
            if vk[vs] == vk[vs + 1] || vk[vs] > uv[1][1] || vk[vs + 1] < uv[1][0] {
                continue;
            }
            let vr = [uv[1][0].max(vk[vs]), uv[1][1].min(vk[vs + 1])];
            basis_jet(vk, q, vs, vr, order, work, cancel, &mut vb)?;
            // Unit weights on every coefficient active on this knot rectangle make its
            // denominator the basis partition of unity: the span is exactly polynomial (the
            // kernel stores even an unweighted record spline this way).
            let rational = stored_rational && {
                let mut weighted = false;
                let mut checked = 0u64;
                'net: for i in 0..p + 1 {
                    for j in 0..q + 1 {
                        checked += 1;
                        let c = surface
                            .cpt(us - p + i, vs - q + j)
                            .map_err(|_| conditioning("missing native control point"))?;
                        if c.w != 1.0 {
                            weighted = true;
                            break 'net;
                        }
                    }
                }
                work.charge_mut(checked, cancel)?;
                weighted
            };
            let mut h = [[[ZERO; 4]; 4]; 4];
            let anchor = surface
                .cpt(us - p, vs - q)
                .map_err(|_| conditioning("missing native anchor coefficient"))?;
            // On a full-multiplicity knot line the basis is exactly one-hot: recentre on that
            // active coefficient so the line reproduces its own row exactly (a row on a carrier
            // level stays on it), instead of carrying the span's first row through the quotient.
            let hot_u = one_hot(&ub[..p + 1]);
            let hot_v = one_hot(&vb[..q + 1]);
            let center = if hot_u.is_some() || hot_v.is_some() {
                surface
                    .cpt(us - p + hot_u.unwrap_or(0), vs - q + hot_v.unwrap_or(0))
                    .map_err(|_| conditioning("missing native anchor coefficient"))?
            } else {
                anchor
            };
            let center_w = if rational { center.w } else { 1.0 };
            // Any finite binary64 constant is a valid recentering origin.
            // A zero anchor weight does not imply a zero curve denominator.
            let origin = origin.unwrap_or_else(|| {
                if center_w != 0.0 {
                    [
                        center.x / center_w,
                        center.y / center_w,
                        center.z / center_w,
                    ]
                } else {
                    [0.0; 3]
                }
            });
            for v in origin {
                Interval::new(v, v)?;
            }
            let mut weight_hull: Option<Interval> = None;
            // On this original knot rectangle, a homogeneous component that
            // repeats along an active axis has zero derivatives in that axis.
            // Compare RAW coefficients, before recentering widens them.
            let mut invariant = [if order == 0 { 0_u8 } else { 15_u8 }; 2];
            let mut span_work = ((p + 1) * (q + 1)) as u64;
            #[expect(
                clippy::needless_range_loop,
                reason = "Keep u/v coefficient, basis and invariant-row indices aligned throughout the homogeneous tensor accumulation"
            )]
            for i in 0..p + 1 {
                let mut row_first = [0.0; 4];
                for j in 0..q + 1 {
                    let c = if i == 0 && j == 0 {
                        anchor
                    } else {
                        surface
                            .cpt(us - p + i, vs - q + j)
                            .map_err(|_| conditioning("missing native control point"))?
                    };
                    if (c.w != solidcore::nurbs::math::NOW) != stored_rational
                        || c.z == solidcore::nurbs::math::NOZ
                    {
                        return Err(conditioning(
                            "inconsistent native homogeneous surface coefficients",
                        ));
                    }
                    let w = if rational { c.w } else { 1.0 };
                    let coeff = [c.x, c.y, c.z, w];
                    for a in coeff {
                        Interval::new(a, a)?;
                    }
                    if i > 0 && invariant[0] != 0 {
                        span_work += 1;
                        let first = surface.cpt(us - p, vs - q + j).map_err(|_| {
                            conditioning("missing native invariant-axis coefficient")
                        })?;
                        let first = [
                            first.x,
                            first.y,
                            first.z,
                            if rational { first.w } else { 1.0 },
                        ];
                        for k in 0..4 {
                            if coeff[k] != first[k] {
                                invariant[0] &= !(1 << k);
                            }
                        }
                    }
                    if invariant[1] != 0 {
                        if j == 0 {
                            row_first = coeff;
                        } else {
                            for k in 0..4 {
                                if coeff[k] != row_first[k] {
                                    invariant[1] &= !(1 << k);
                                }
                            }
                        }
                    }
                    let wi = Interval::point(w);
                    weight_hull = Some(weight_hull.map_or(wi, |old| old.hull(wi)));
                    let recentered = [
                        Interval::point(coeff[0]).sub(Interval::point(origin[0]).mul(wi)),
                        Interval::point(coeff[1]).sub(Interval::point(origin[1]).mul(wi)),
                        Interval::point(coeff[2]).sub(Interval::point(origin[2]).mul(wi)),
                        wi,
                    ];
                    for a in 0..order + 1 {
                        for b in 0..order - a + 1 {
                            let basis = ub[i][a].mul(vb[j][b]);
                            for k in 0..4 {
                                h[a][b][k] = h[a][b][k].add(basis.mul(recentered[k]));
                            }
                        }
                    }
                }
            }
            work.charge_mut(span_work, cancel)?;
            if !rational {
                // Exact coefficient invariance also removes the zero-order
                // basis sum on that axis. Keeping a fictitious independent sum
                // would broaden every other derivative and even constant-height
                // positions on an unchanged extrusion.
                for k in 0..3 {
                    let fixed = [invariant[0] & (1 << k) != 0, invariant[1] & (1 << k) != 0];
                    match fixed {
                        [true, true] => h[0][0][k] = ZERO,
                        [false, true] => {
                            for a in 0..=order {
                                let mut sum = ZERO;
                                for (i, basis) in ub.iter().enumerate().take(p + 1) {
                                    work.charge(1, cancel)?;
                                    let c = surface.cpt(us - p + i, vs - q).map_err(|_| {
                                        conditioning(
                                            "missing axis-invariant polynomial coefficient",
                                        )
                                    })?;
                                    let value = [c.x, c.y, c.z][k];
                                    sum = sum.add(basis[a].mul(
                                        Interval::point(value).sub(Interval::point(origin[k])),
                                    ));
                                }
                                h[a][0][k] = sum;
                            }
                        }
                        [true, false] => {
                            for b in 0..=order {
                                let mut sum = ZERO;
                                for (j, basis) in vb.iter().enumerate().take(q + 1) {
                                    work.charge(1, cancel)?;
                                    let c = surface.cpt(us - p, vs - q + j).map_err(|_| {
                                        conditioning(
                                            "missing axis-invariant polynomial coefficient",
                                        )
                                    })?;
                                    let value = [c.x, c.y, c.z][k];
                                    sum = sum.add(basis[b].mul(
                                        Interval::point(value).sub(Interval::point(origin[k])),
                                    ));
                                }
                                h[0][b][k] = sum;
                            }
                        }
                        [false, false] => {}
                    }
                }
                #[expect(
                    clippy::needless_range_loop,
                    reason = "Only the triangular mixed-derivative catalog is initialized in the homogeneous weight component"
                )]
                for a in 0..=order {
                    for b in 0..=order - a {
                        h[a][b][3] = ZERO;
                    }
                }
                h[0][0][3] = Interval::point(1.0);
            }
            #[expect(
                clippy::needless_range_loop,
                reason = "The quotient recurrence reads lower-order tensor entries; preserve its total-order schedule and accumulation order"
            )]
            for total in 1..=order {
                for a in 0..=total {
                    let b = total - a;
                    let zero = (if a > 0 { invariant[0] } else { 0 })
                        | (if b > 0 { invariant[1] } else { 0 });
                    if zero & 8 != 0 {
                        h[a][b][3] = ZERO;
                    }
                    for k in 0..3 {
                        if zero & (1 << k) != 0 {
                            // D(H_k - origin_k W) = -origin_k D(W).
                            // A constant raw coordinate with varying weights
                            // is NOT a constant Cartesian coordinate.
                            h[a][b][k] = Interval::point(origin[k]).mul(h[a][b][3]).neg();
                        }
                    }
                }
            }
            h[0][0][3] = h[0][0][3]
                .intersect(weight_hull.ok_or_else(|| conditioning("empty control net"))?)?;
            if h[0][0][3].contains_zero() {
                return Err(conditioning(
                    "rational surface denominator not excluded from zero",
                ));
            }
            let mut jet = [[[ZERO; 3]; 4]; 4];
            for total in 0..=order {
                for a in 0..=total {
                    let b = total - a;
                    for k in 0..3 {
                        let mut value = h[a][b][k];
                        for i in 0..=a {
                            for j in 0..=b {
                                if i == 0 && j == 0 {
                                    continue;
                                }
                                value = value.sub(
                                    Interval::point(binomial(a, i) * binomial(b, j))
                                        .mul(h[i][j][3])
                                        .mul(jet[a - i][b - j][k]),
                                );
                            }
                        }
                        jet[a][b][k] = value.div(h[0][0][3])?;
                        Interval::new(jet[a][b][k].lo, jet[a][b][k].hi)?;
                    }
                }
            }
            for k in 0..3 {
                jet[0][0][k] = jet[0][0][k].add(Interval::point(origin[k]));
            }
            if !rational {
                for (a, row) in jet.iter_mut().enumerate().take(order + 1) {
                    for (b, derivative) in row.iter_mut().enumerate().take(order - a + 1) {
                        if a + b == 0 {
                            continue;
                        }
                        let hull = polynomial_derivative_hull(
                            surface,
                            [us, vs],
                            [a, b],
                            &mut derivative_controls,
                            work,
                            cancel,
                        )?;
                        for (value, bound) in derivative.iter_mut().zip(hull) {
                            *value = value.intersect(bound)?;
                        }
                    }
                }
            }
            result = Some(result.map_or(jet, |old| {
                std::array::from_fn(|a| {
                    std::array::from_fn(|b| {
                        std::array::from_fn(|k| old[a][b][k].hull(jet[a][b][k]))
                    })
                })
            }));
        }
    }
    result.ok_or_else(|| conditioning("no complete original surface knot span"))
}

pub fn evaluate_bspline_surface_jet(
    surface: &BSplineSurface,
    uv: [[f64; 2]; 2],
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<SurfaceEnclosure, GeometryError> {
    evaluate_nurbs_surface_jet(
        surface
            .gw_nurb()
            .ok_or_else(|| conditioning("surface has no native NURBS coefficients"))?,
        uv,
        work,
        cancel,
    )
}

/// Fold literal interval functionals into the original homogeneous coefficients
/// before basis evaluation/division. This retains source affine cancellation and
/// shares basis/denominator work across every requested row.
pub(super) fn evaluate_nurbs_surface_functionals<const N: usize>(
    surface: &Surface,
    uv: [[f64; 2]; 2],
    functionals: &[super::SurfaceFunctional; N],
    work: &mut GeometryWorkBudget,
    cancel: &AtomicBool,
) -> Result<[super::SurfaceFunctionalEnclosure; N], GeometryError> {
    let (p, q) = surface.degrees();
    let uk = surface.u_knots();
    let vk = surface.v_knots();
    let nu = surface.n() + 1;
    let nv = surface.m() + 1;
    validate_knots(uk, p, nu, uv[0], work, cancel)?;
    validate_knots(vk, q, nv, uv[1], work, cancel)?;
    let u_spans = closed_span_range(uk, p, nu, uv[0], work, cancel)?;
    let v_spans = closed_span_range(vk, q, nv, uv[1], work, cancel)?;
    let mut result: Option<[super::SurfaceFunctionalEnclosure; N]> = None;
    let mut ub = [[ZERO; 4]; MAX_INTERVAL_DEGREE + 2];
    let mut vb = [[ZERO; 4]; MAX_INTERVAL_DEGREE + 2];
    for us in u_spans {
        work.charge_mut(1, cancel)?;
        if uk[us] == uk[us + 1] || uk[us] > uv[0][1] || uk[us + 1] < uv[0][0] {
            continue;
        }
        basis_jet(
            uk,
            p,
            us,
            [uv[0][0].max(uk[us]), uv[0][1].min(uk[us + 1])],
            1,
            work,
            cancel,
            &mut ub,
        )?;
        for vs in v_spans.clone() {
            work.charge_mut(1, cancel)?;
            if vk[vs] == vk[vs + 1] || vk[vs] > uv[1][1] || vk[vs + 1] < uv[1][0] {
                continue;
            }
            basis_jet(
                vk,
                q,
                vs,
                [uv[1][0].max(vk[vs]), uv[1][1].min(vk[vs + 1])],
                1,
                work,
                cancel,
                &mut vb,
            )?;
            let mut numerators = [[ZERO; 3]; N];
            let mut weights = [ZERO; 3];
            let mut hull: Option<Interval> = None;
            let mut control_positions = [None; N];
            let mut control_positions_valid = true;
            let mut span_work = ((p + 1) * (q + 1)) as u64 * (1 + N as u64);
            #[expect(
                clippy::needless_range_loop,
                reason = "Functional coefficient sums share the original u/v basis indices and fixed accumulation order"
            )]
            for i in 0..p + 1 {
                for j in 0..q + 1 {
                    let c = surface
                        .cpt(us - p + i, vs - q + j)
                        .map_err(|_| conditioning("missing functional coefficient"))?;
                    if (c.w != solidcore::nurbs::math::NOW) != surface.is_rational()
                        || c.z == solidcore::nurbs::math::NOZ
                    {
                        return Err(conditioning(
                            "inconsistent native functional surface coefficients",
                        ));
                    }
                    let w = Interval::point(if surface.is_rational() { c.w } else { 1.0 });
                    let coordinates = [c.x, c.y, c.z].map(Interval::point);
                    for v in coordinates.into_iter().chain([w]) {
                        Interval::new(v.lo, v.hi)?;
                    }
                    hull = Some(hull.map_or(w, |old| old.hull(w)));
                    let basis = [
                        ub[i][0].mul(vb[j][0]),
                        ub[i][1].mul(vb[j][0]),
                        ub[i][0].mul(vb[j][1]),
                    ];
                    for d in 0..3 {
                        weights[d] = weights[d].add(basis[d].mul(w));
                    }
                    for row in 0..N {
                        let f = functionals[row];
                        let coefficient = (0..3).fold(f.offset.mul(w), |sum, k| {
                            sum.add(f.direction[k].mul(coordinates[k].sub(f.origin[k].mul(w))))
                        });
                        if control_positions_valid {
                            span_work += 1;
                            match coefficient.div(w) {
                                Ok(value) if value.lo.is_finite() && value.hi.is_finite() => {
                                    control_positions[row] = Some(
                                        control_positions[row]
                                            .map_or(value, |old: Interval| old.hull(value)),
                                    );
                                }
                                // This is an optional tighter enclosure. Zero or
                                // unconditioned control weights must not replace
                                // the query's actual denominator obligation.
                                _ => control_positions_valid = false,
                            }
                        }
                        for d in 0..3 {
                            numerators[row][d] = numerators[row][d].add(basis[d].mul(coefficient));
                        }
                    }
                }
            }
            work.charge_mut(span_work, cancel)?;
            if !surface.is_rational() {
                weights = [Interval::point(1.0), ZERO, ZERO];
            }
            let weight_hull = hull.ok_or_else(|| conditioning("empty functional control net"))?;
            weights[0] = weights[0].intersect(weight_hull)?;
            if weights[0].contains_zero() {
                return Err(conditioning(
                    "functional rational denominator not excluded from zero",
                ));
            }
            let mut rows = [super::SurfaceFunctionalEnclosure {
                position: ZERO,
                du: ZERO,
                dv: ZERO,
            }; N];
            for row in 0..N {
                let mut position = numerators[row][0].div(weights[0])?;
                // Same-sign weights make the Cartesian scalar a convex
                // combination of these control values. Mixed-sign controls
                // retain the actual quotient even if its denominator is nonzero.
                if control_positions_valid && !weight_hull.contains_zero() {
                    position = position.intersect(control_positions[row].ok_or_else(|| {
                        conditioning("empty Cartesian functional control hull")
                    })?)?;
                }
                let du = numerators[row][1]
                    .sub(position.mul(weights[1]))
                    .div(weights[0])?;
                let dv = numerators[row][2]
                    .sub(position.mul(weights[2]))
                    .div(weights[0])?;
                for v in [position, du, dv] {
                    Interval::new(v.lo, v.hi)?;
                }
                rows[row] = super::SurfaceFunctionalEnclosure { position, du, dv };
            }
            result = Some(match result {
                None => rows,
                Some(old) => std::array::from_fn(|row| super::SurfaceFunctionalEnclosure {
                    position: old[row].position.hull(rows[row].position),
                    du: old[row].du.hull(rows[row].du),
                    dv: old[row].dv.hull(rows[row].dv),
                }),
            });
        }
    }
    result.ok_or_else(|| conditioning("no complete native functional knot span"))
}
