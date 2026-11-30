// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

use crate::{check_cancel, error};
use spiling_contracts::manufacturing::{
    DepositionPath, ManufacturingError, ManufacturingErrorCode,
    program_coordinates::{MAX_XYZ6_COORDINATE_MM, XYZ6_PROJECTION_SCREEN_MM},
};
use std::sync::atomic::AtomicBool;

mod batch;
mod nominal;
mod prepared;
#[cfg(test)]
mod projected;
pub(super) use nominal::{EdgeCollectScratch, InventoryStats, LowerFloor, NominalAnchorPaths};
pub(super) use prepared::PreparedLayer;
#[cfg(test)]
pub(crate) use projected::ProjectedAnchorPaths;

/// Exact centerline intersection with previous nominal deposited capsules plus
/// separately certified positive-area overlap of actual candidate endpoint disks.
/// No source-material anchor, polygonized circle or overlay tolerance expansion.
#[derive(Debug)]
pub(crate) struct AnchorGap {
    pub(crate) start: f64,
    pub(crate) end: f64,
    pub(crate) left: bool,
    pub(crate) right: bool,
    pub(crate) direct_ends: bool,
}

#[derive(Default)]
struct EndpointAnchor {
    present: bool,
    direct: bool,
    projected: Option<ProjectedAnchorPoint>,
}

struct SegmentCapsule {
    c: [f64; 2],
    d: [f64; 2],
    unit: [f64; 2],
    length: f64,
    radius: f64,
}

/// A nominal candidate bead segment in world millimetres. Only its endpoint
/// coordinates are copied; previous/contact path arrays remain borrowed.
#[derive(Clone, Copy)]
pub(crate) struct AnchorCandidate {
    pub(crate) endpoints_mm: [[f64; 3]; 2],
    pub(crate) bead_width_mm: f64,
}

impl AnchorCandidate {
    /// Connectivity on one rectilinear current emitted row only. Identical
    /// projected fixed coordinates name the same physical decimal coordinate.
    /// This supplies no previous/contact anchor or unsupported-span authority.
    pub(in crate::planner) fn emitted_endpoint_footprint_overlaps(
        &self,
        endpoint_mm: [f64; 3],
        endpoint_bead_width_mm: f64,
    ) -> Result<bool, ManufacturingError> {
        let radius = self.bead_width_mm * 0.5;
        let endpoint_radius = endpoint_bead_width_mm * 0.5;
        if !radius.is_finite()
            || radius <= 0.0
            || !endpoint_radius.is_finite()
            || endpoint_radius <= 0.0
        {
            return Err(error(
                ManufacturingErrorCode::UnsupportedGeometry,
                "invalid current nominal row footprint width",
            ));
        }
        use spiling_contracts::manufacturing::program_coordinates::{
            enclosed_vertical_gap_mm, project_xyz6_point_mm,
        };
        let a = project_xyz6_point_mm(self.endpoints_mm[0])?;
        let b = project_xyz6_point_mm(self.endpoints_mm[1])?;
        let endpoint = project_xyz6_point_mm(endpoint_mm)?;
        let along = if a[1] == b[1] && a[0] != b[0] {
            0
        } else if a[0] == b[0] && a[1] != b[1] {
            1
        } else {
            return Ok(false);
        };
        if endpoint[1 - along] != a[1 - along] {
            return Ok(false);
        }
        let lo = a[along].min(b[along]);
        let hi = a[along].max(b[along]);
        let (above, below) = if endpoint[along] < lo {
            (lo, endpoint[along])
        } else if endpoint[along] > hi {
            (endpoint[along], hi)
        } else {
            // XYZ6 ordering is unique: this physical decimal point is inside
            // the actual row segment, so positive-radius footprints overlap.
            return Ok(true);
        };
        let separation_upper = -emitted_coordinate_separation_lower_mm(below, above)?;
        let reach_lower = enclosed_vertical_gap_mm(radius, -endpoint_radius)?;
        Ok(separation_upper < reach_lower)
    }
}

/// Physical-decimal separation lower bound for already projected XYZ6
/// coordinates. Negating the reversed bound gives the corresponding upper
/// bound. This is representation/difference enclosure, not policy slack.
pub(super) fn emitted_coordinate_separation_lower_mm(
    above: f64,
    below: f64,
) -> Result<f64, ManufacturingError> {
    use spiling_contracts::manufacturing::program_coordinates::{
        enclosed_vertical_gap_mm, xyz6_coordinate_error_mm,
    };
    let mut lower = enclosed_vertical_gap_mm(above, below)?;
    for coordinate in [above, below] {
        let error = xyz6_coordinate_error_mm(coordinate)?;
        lower = enclosed_vertical_gap_mm(lower, error)?;
    }
    Ok(lower)
}

/// Per-query-layer broad phase over borrowed paths, not another motion plan.
/// Bounds use the same projected endpoints and the largest local bead radius.
/// Rejection grants no support; remaining edges use the unchanged capsule proof.
pub(crate) struct PreparedAnchorPaths<'a> {
    paths: Vec<PreparedAnchorPath<'a>>,
}
struct PreparedAnchorPath<'a> {
    path: &'a DepositionPath,
    bounds: [[f64; 2]; 2],
    max_radius: f64,
    edges: usize,
}
impl<'a> PreparedAnchorPaths<'a> {
    pub(crate) fn new(
        paths: impl Iterator<Item = &'a DepositionPath>,
        cancel: &AtomicBool,
    ) -> Result<Self, ManufacturingError> {
        let mut prepared = Vec::new();
        for path in paths {
            check_cancel(cancel)?;
            let edges = path.checked_edges()?;
            let edge_count = edges.len();
            if prepared.len() >= crate::working_set::units() {
                return Err(error(
                    ManufacturingErrorCode::ResourceLimit,
                    "prepared anchor path inventory exceeds segment budget",
                ));
            }
            let mut bounds = [[f64::INFINITY; 2], [f64::NEG_INFINITY; 2]];
            for &point in &path.points_mm {
                check_cancel(cancel)?;
                let point =
                    spiling_contracts::manufacturing::program_coordinates::project_xyz6_point_mm(
                        point,
                    )?;
                for axis in 0..2 {
                    bounds[0][axis] = bounds[0][axis].min(point[axis]);
                    bounds[1][axis] = bounds[1][axis].max(point[axis]);
                }
            }
            let mut max_radius = 0.0_f64;
            for edge in edges {
                check_cancel(cancel)?;
                max_radius = max_radius.max(edge.width_mm * 0.5);
            }
            // Grow geometrically within the row ceiling; coordinates remain borrowed.
            if prepared.len() == prepared.capacity() {
                let growth = prepared
                    .capacity()
                    .max(16)
                    .min(crate::working_set::units().saturating_sub(prepared.len()));
                prepared.try_reserve_exact(growth).map_err(|_| {
                    error(
                        ManufacturingErrorCode::ResourceLimit,
                        "prepared anchor path allocation failed",
                    )
                })?;
            }
            prepared.push(PreparedAnchorPath {
                path,
                bounds,
                max_radius,
                edges: edge_count,
            });
        }
        Ok(Self { paths: prepared })
    }
    fn inputs(&self, candidate: AnchorCandidate) -> impl Iterator<Item = AnchorInput> + '_ {
        Self::inputs_from(candidate, self.paths.iter())
    }
    fn inputs_from<'borrow>(
        candidate: AnchorCandidate,
        mut paths: impl Iterator<Item = &'borrow PreparedAnchorPath<'a>> + 'borrow,
    ) -> impl Iterator<Item = AnchorInput> + 'borrow
    where
        'a: 'borrow,
    {
        let [a, b] = candidate.endpoints_mm;
        let radius = candidate.bead_width_mm * 0.5;
        let mut current: Option<spiling_contracts::manufacturing::DepositionEdges<'_>> = None;
        std::iter::from_fn(move || {
            loop {
                if let Some(edge) = current.as_mut().and_then(Iterator::next) {
                    let project = spiling_contracts::manufacturing::program_coordinates::project_xyz6_point_mm;
                    return Some(AnchorInput::Edge((
                        (|| Ok([project(edge.points_mm[0])?, project(edge.points_mm[1])?]))(),
                        true,
                        edge.width_mm,
                    )));
                }
                let next = paths.next()?;
                let reach = radius + next.max_radius;
                if (0..2).any(|axis| {
                    a[axis].min(b[axis]) > next.bounds[1][axis] + reach
                        || a[axis].max(b[axis]) < next.bounds[0][axis] - reach
                }) {
                    return Some(AnchorInput::Skipped(next.edges));
                }
                // The immutable borrowed path was checked at preparation. Keep typed failures.
                match next.path.checked_edges() {
                    Ok(edges) => current = Some(edges),
                    Err(error) => return Some(AnchorInput::Edge((Err(error), true, 0.0))),
                }
            }
        })
    }
}
enum AnchorInput {
    Edge((Result<[[f64; 3]; 2], ManufacturingError>, bool, f64)),
    Skipped(usize),
}
pub(super) fn charge_pairs(work: &mut usize, count: usize) -> Result<(), ManufacturingError> {
    if let Some(next) = work.checked_add(count) {
        *work = next;
        return Ok(());
    }
    // Match the per-edge counter at its first refusal, including partial batches.
    *work = usize::MAX;
    Err(error(
        ManufacturingErrorCode::ResourceLimit,
        "cumulative deposited-stroke anchor work counter overflow",
    ))
}

pub(crate) struct AnchorWorkspace {
    intervals: Vec<(f64, f64, bool)>,
    uncovered: Vec<AnchorGap>,
    record_limit: usize,
    prepared: Option<PreparedLayer>,
}

impl Default for AnchorWorkspace {
    fn default() -> Self {
        Self {
            intervals: Vec::new(),
            uncovered: Vec::new(),
            record_limit: crate::working_set::units(),
            prepared: None,
        }
    }
}

/// Borrow every local-width capsule, propagating a malformed path before any
/// of its edges rather than dropping a failed checked iterator.
pub(crate) fn nominal_edges<'a>(
    paths: impl Iterator<Item = &'a DepositionPath>,
    direct: bool,
) -> impl Iterator<Item = (Result<[[f64; 3]; 2], ManufacturingError>, bool, f64)> {
    paths.flat_map(move |path| {
        let (edges, failure) = match path.checked_edges() {
            Ok(edges) => (Some(edges), None),
            Err(failure) => (None, Some(failure)),
        };
        failure
            .into_iter()
            .map(move |failure| (Err(failure), direct, 0.0))
            .chain(edges.into_iter().flatten().map(move |edge| {
                (
                    Ok([edge.points_mm[0], edge.points_mm[1]]),
                    direct,
                    edge.width_mm,
                )
            }))
    })
}

pub(crate) fn projected_edges<'a>(
    paths: impl Iterator<Item = &'a DepositionPath>,
    direct: bool,
) -> impl Iterator<Item = (Result<[[f64; 3]; 2], ManufacturingError>, bool, f64)> {
    let project = spiling_contracts::manufacturing::program_coordinates::project_xyz6_point_mm;
    nominal_edges(paths, direct).map(move |(points, direct, width)| {
        (
            points.and_then(|[a, b]| Ok([project(a)?, project(b)?])),
            direct,
            width,
        )
    })
}

impl AnchorWorkspace {
    pub(crate) fn set_budget(&mut self, remaining_records: usize) {
        self.intervals.clear();
        self.uncovered.clear();
        self.record_limit = remaining_records.min(crate::working_set::units());
    }

    pub(in crate::planner::support) fn record_limit(&self) -> usize {
        self.record_limit
    }

    #[cfg(test)]
    pub(crate) fn admit_beside(&mut self, owned_bytes: usize) -> Result<(), ManufacturingError> {
        let remaining = crate::working_set::bytes()
            .checked_sub(owned_bytes)
            .ok_or_else(|| {
                error(
                    ManufacturingErrorCode::ResourceLimit,
                    "deposited-anchor owners exceed live byte allowance",
                )
            })?;
        let stride =
            2 * std::mem::size_of::<AnchorGap>().max(std::mem::size_of::<(f64, f64, bool)>());
        let records = (remaining / stride).min(crate::working_set::units());
        if self
            .intervals
            .capacity()
            .saturating_add(self.uncovered.capacity())
            > records
        {
            self.intervals = Vec::new();
            self.uncovered = Vec::new();
        }
        self.set_budget(records);
        Ok(())
    }

    pub(in crate::planner) fn retained_records(&self) -> usize {
        self.intervals.capacity() + self.uncovered.capacity()
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.intervals.capacity() * std::mem::size_of::<(f64, f64, bool)>()
            + self.uncovered.capacity() * std::mem::size_of::<AnchorGap>()
    }

    /// Uncovered normalized centerline intervals with actual endpoint-anchor presence
    /// and provenance. Candidate endpoint disks may certify positive-area anchors;
    /// they do not enlarge interior intervals or shorten measured unsupported spans.
    /// Stroke-pair work is cumulative across queries, not workspace-local.
    pub(crate) fn gaps<'a>(
        &mut self,
        candidate: AnchorCandidate,
        previous: impl Iterator<Item = &'a DepositionPath>,
        contacts: impl Iterator<Item = &'a DepositionPath>,
        work: &mut usize,
        cancel: &AtomicBool,
    ) -> Result<&[AnchorGap], ManufacturingError> {
        self.gaps_edges(
            candidate,
            nominal_edges(previous, true).chain(nominal_edges(contacts, false)),
            work,
            cancel,
        )
    }

    /// Borrow/project already byte-associated segment endpoints without making
    /// a second motion stream. Shared math supplies no planner join authority.
    pub(crate) fn gaps_edges(
        &mut self,
        candidate: AnchorCandidate,
        edges: impl Iterator<Item = (Result<[[f64; 3]; 2], ManufacturingError>, bool, f64)>,
        work: &mut usize,
        cancel: &AtomicBool,
    ) -> Result<&[AnchorGap], ManufacturingError> {
        self.gaps_inputs(candidate, edges.map(AnchorInput::Edge), work, cancel)
    }
    #[cfg(test)]
    pub(crate) fn gaps_projected<'a>(
        &mut self,
        candidate: AnchorCandidate,
        previous: impl Iterator<Item = &'a DepositionPath>,
        contacts: impl Iterator<Item = &'a DepositionPath>,
        work: &mut usize,
        cancel: &AtomicBool,
    ) -> Result<&[AnchorGap], ManufacturingError> {
        use spiling_contracts::manufacturing::program_coordinates::{
            MAX_XYZ6_COORDINATE_MM, XYZ6_PROJECTION_SCREEN_MM, project_xyz6_point_mm,
        };
        let inputs = nominal_edges(previous, true)
            .chain(nominal_edges(contacts, false))
            .map(move |(points, direct, width)| {
                if let Ok([a, b]) = points.as_ref()
                    && a.iter()
                        .chain(b)
                        .all(|value| value.is_finite() && value.abs() <= MAX_XYZ6_COORDINATE_MM)
                    && width.is_finite()
                    && width * 0.5 > 0.0
                    && (0..2)
                        .any(|axis| (a[axis] - b[axis]).abs() > 2.0 * XYZ6_PROJECTION_SCREEN_MM)
                {
                    let reach = ((candidate.bead_width_mm * 0.5 + width * 0.5).next_up()
                        + XYZ6_PROJECTION_SCREEN_MM)
                        .next_up();
                    let [first, last] = candidate.endpoints_mm;
                    if (0..2).any(|axis| {
                        first[axis].min(last[axis]) > (a[axis].max(b[axis]) + reach).next_up()
                            || first[axis].max(last[axis])
                                < (a[axis].min(b[axis]) - reach).next_down()
                    }) {
                        return AnchorInput::Skipped(1);
                    }
                }
                AnchorInput::Edge((
                    points.and_then(|[a, b]| {
                        Ok([project_xyz6_point_mm(a)?, project_xyz6_point_mm(b)?])
                    }),
                    direct,
                    width,
                ))
            });
        self.gaps_inputs(candidate, inputs, work, cancel)
    }
    pub(crate) fn gaps_prepared(
        &mut self,
        candidate: AnchorCandidate,
        paths: &PreparedAnchorPaths<'_>,
        work: &mut usize,
        cancel: &AtomicBool,
    ) -> Result<&[AnchorGap], ManufacturingError> {
        self.gaps_inputs(candidate, paths.inputs(candidate), work, cancel)
    }
    fn gaps_inputs(
        &mut self,
        candidate: AnchorCandidate,
        edges: impl Iterator<Item = AnchorInput>,
        work: &mut usize,
        cancel: &AtomicBool,
    ) -> Result<&[AnchorGap], ManufacturingError> {
        let [a, b] = candidate.endpoints_mm;
        check_cancel(cancel)?;
        let delta = [b[0] - a[0], b[1] - a[1]];
        let length = delta[0].hypot(delta[1]);
        let radius = candidate.bead_width_mm * 0.5;
        if !length.is_finite()
            || length <= 0.0
            || !radius.is_finite()
            || radius <= 0.0
            || a.iter().chain(&b).any(|x| !x.is_finite())
        {
            return Err(error(
                ManufacturingErrorCode::UnsupportedGeometry,
                "nonfinite or zero nominal anchor query",
            ));
        }
        let direction = [delta[0] / length, delta[1] / length];
        let prepared = self
            .prepared
            .as_ref()
            .and_then(|layer| layer.find(candidate));
        self.intervals.clear();
        self.uncovered.clear();
        let mut endpoints = [EndpointAnchor::default(), EndpointAnchor::default()];
        for input in edges {
            let (edge, direct, previous_width) = match input {
                AnchorInput::Edge(edge) => edge,
                AnchorInput::Skipped(count) => {
                    check_cancel(cancel)?;
                    charge_pairs(work, count)?;
                    continue;
                }
            };
            let edge = edge?;
            let previous_radius = previous_width * 0.5;
            if !previous_radius.is_finite() || previous_radius <= 0.0 {
                return Err(error(
                    ManufacturingErrorCode::UnsupportedGeometry,
                    "nonfinite or zero deposited anchor bead width",
                ));
            }
            check_cancel(cancel)?;
            charge_pairs(work, 1)?;
            let c = [edge[0][0], edge[0][1]];
            let d = [edge[1][0], edge[1][1]];
            if c.iter().chain(&d).any(|x| !x.is_finite()) {
                return Err(error(
                    ManufacturingErrorCode::UnsupportedGeometry,
                    "nonfinite deposited anchor segment",
                ));
            }
            // A broad-phase box may reject only when both the original-radius
            // centerline and the two endpoint-disk footprints cannot intersect.
            let endpoint_reach = radius + previous_radius;
            if a[0].min(b[0]) > c[0].max(d[0]) + endpoint_reach
                || a[0].max(b[0]) < c[0].min(d[0]) - endpoint_reach
                || a[1].min(b[1]) > c[1].max(d[1]) + endpoint_reach
                || a[1].max(b[1]) < c[1].min(d[1]) - endpoint_reach
            {
                continue;
            }
            let cached = prepared
                .as_ref()
                .and_then(|row| row.find(c, d, previous_width));
            let capsule = if cached.is_none() {
                Some(SegmentCapsule::new(c, d, previous_radius)?)
            } else {
                None
            };
            let mut projected_segment = None;
            for (endpoint_index, (endpoint, point)) in endpoints
                .iter_mut()
                .zip([[a[0], a[1]], [b[0], b[1]]])
                .enumerate()
            {
                if endpoint.present && (!direct || endpoint.direct) {
                    continue;
                }
                if let Some(cached) = &cached {
                    if cached.endpoints & (1 << endpoint_index) != 0 {
                        endpoint.present = true;
                        endpoint.direct |= direct;
                    }
                    continue;
                }
                if capsule
                    .as_ref()
                    .expect("uncached edge")
                    .excludes_projected_endpoint(point, endpoint_reach)
                {
                    continue;
                }
                let projected_point = match endpoint.projected {
                    Some(projected) => projected,
                    None => {
                        let projected = ProjectedAnchorPoint::new([point[0], point[1], 0.0])?;
                        endpoint.projected = Some(projected);
                        projected
                    }
                };
                let segment = match &projected_segment {
                    Some(segment) => segment,
                    None => projected_segment.insert(ProjectedAnchorSegment::new([
                        [c[0], c[1], 0.0],
                        [d[0], d[1], 0.0],
                    ])?),
                };
                let (distance, enclosure) = segment.distance_enclosed(projected_point)?;
                if (distance + enclosure).next_up() < previous_radius + radius {
                    endpoint.present = true;
                    endpoint.direct |= direct;
                }
            }
            let interval = if let Some(cached) = cached {
                cached.interval()
            } else {
                capsule
                    .expect("uncached edge")
                    .interval([a[0], a[1]], direction, length)?
            };
            if let Some((start, end)) = interval {
                if self.intervals.len() >= self.record_limit {
                    return Err(error(
                        ManufacturingErrorCode::ResourceLimit,
                        "retained deposited-anchor interval budget exceeded",
                    ));
                }
                super::reserve_component_record(
                    &mut self.intervals,
                    1,
                    self.uncovered.capacity(),
                    self.record_limit,
                )?;
                self.intervals.push((start / length, end / length, direct));
            }
        }
        self.intervals
            .sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let mut covered_until: f64 = 0.0;
        let mut direct_until: f64 = 0.0;
        for index in 0..self.intervals.len() {
            let (start, end, direct) = self.intervals[index];
            check_cancel(cancel)?;
            if start > covered_until {
                let direct_right = self.intervals[index..]
                    .iter()
                    .take_while(|interval| interval.0 == start)
                    .any(|interval| interval.2);
                let left_direct = if covered_until > 0.0 {
                    direct_until >= covered_until
                } else {
                    endpoints[0].direct
                };
                self.push_gap(AnchorGap {
                    start: covered_until,
                    end: start,
                    left: covered_until > 0.0 || endpoints[0].present,
                    right: true,
                    direct_ends: left_direct && direct_right,
                })?;
            }
            covered_until = covered_until.max(end);
            if direct {
                direct_until = direct_until.max(end);
            }
        }
        if covered_until < 1.0 {
            let left_direct = if covered_until > 0.0 {
                direct_until >= covered_until
            } else {
                endpoints[0].direct
            };
            self.push_gap(AnchorGap {
                start: covered_until,
                end: 1.0,
                left: covered_until > 0.0 || endpoints[0].present,
                right: endpoints[1].present,
                direct_ends: left_direct && endpoints[1].direct,
            })?;
        }
        Ok(&self.uncovered)
    }

    #[expect(clippy::too_many_arguments)]
    fn gaps_grid_fast(
        &mut self,
        candidate: AnchorCandidate,
        length: f64,
        hits: &[u32],
        edges: &[nominal::GridEdge],
        paths: &[nominal::NominalPath<'_>],
        total_eligible: usize,
        work: &mut usize,
        cancel: &AtomicBool,
    ) -> Result<(), ManufacturingError> {
        check_cancel(cancel)?;
        charge_pairs(work, total_eligible)?;
        let [a, b] = candidate.endpoints_mm;
        let radius = candidate.bead_width_mm * 0.5;
        let direction = [(b[0] - a[0]) / length, (b[1] - a[1]) / length];
        self.intervals.clear();
        self.uncovered.clear();
        let mut covered_from_zero = 0.0_f64;
        let mut covered_to_one = 1.0_f64;
        for (idx, &hit) in hits.iter().enumerate() {
            if idx & 63 == 0 {
                check_cancel(cancel)?;
            }
            let edge = &edges[hit as usize];
            let capsule = SegmentCapsule {
                c: edge.c,
                d: edge.d,
                unit: edge.unit,
                length: edge.length,
                radius: edge.width * 0.5,
            };
            if let Some((start, end)) = capsule.interval([a[0], a[1]], direction, length)? {
                let s = start / length;
                let e = end / length;
                if s <= covered_from_zero {
                    covered_from_zero = covered_from_zero.max(e);
                }
                if e >= covered_to_one {
                    covered_to_one = covered_to_one.min(s);
                }
                if covered_from_zero >= covered_to_one {
                    self.intervals.clear();
                    return Ok(());
                }
                super::reserve_component_record(
                    &mut self.intervals,
                    1,
                    self.uncovered.capacity(),
                    self.record_limit,
                )?;
                self.intervals
                    .push((s, e, paths[edge.path as usize].direct));
            }
        }
        self.intervals
            .sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let need_left = self.intervals.first().is_none_or(|iv| iv.0 > 0.0);
        let mut endpoints = [EndpointAnchor::default(), EndpointAnchor::default()];
        let check_endpoint =
            |endpoint: &mut EndpointAnchor, point: [f64; 2]| -> Result<(), ManufacturingError> {
                for &hit in hits {
                    if endpoint.present && endpoint.direct {
                        break;
                    }
                    let edge = &edges[hit as usize];
                    let direct = paths[edge.path as usize].direct;
                    if endpoint.present && !direct {
                        continue;
                    }
                    let previous_radius = edge.width * 0.5;
                    let endpoint_reach = radius + previous_radius;
                    let capsule = SegmentCapsule {
                        c: edge.c,
                        d: edge.d,
                        unit: edge.unit,
                        length: edge.length,
                        radius: previous_radius,
                    };
                    if capsule.excludes_projected_endpoint(point, endpoint_reach) {
                        continue;
                    }
                    let projected_point = match endpoint.projected {
                        Some(projected) => projected,
                        None => {
                            let projected = ProjectedAnchorPoint::new([point[0], point[1], 0.0])?;
                            endpoint.projected = Some(projected);
                            projected
                        }
                    };
                    let segment = ProjectedAnchorSegment::new([
                        [edge.c[0], edge.c[1], 0.0],
                        [edge.d[0], edge.d[1], 0.0],
                    ])?;
                    let (distance, enclosure) = segment.distance_enclosed(projected_point)?;
                    if (distance + enclosure).next_up() < endpoint_reach {
                        endpoint.present = true;
                        endpoint.direct |= direct;
                    }
                }
                Ok(())
            };
        if need_left {
            check_endpoint(&mut endpoints[0], [a[0], a[1]])?;
        }
        let mut covered_until: f64 = 0.0;
        let mut direct_until: f64 = 0.0;
        for index in 0..self.intervals.len() {
            let (start, end, direct) = self.intervals[index];
            check_cancel(cancel)?;
            if start > covered_until {
                let direct_right = self.intervals[index..]
                    .iter()
                    .take_while(|interval| interval.0 == start)
                    .any(|interval| interval.2);
                let left_direct = if covered_until > 0.0 {
                    direct_until >= covered_until
                } else {
                    endpoints[0].direct
                };
                self.push_gap(AnchorGap {
                    start: covered_until,
                    end: start,
                    left: covered_until > 0.0 || endpoints[0].present,
                    right: true,
                    direct_ends: left_direct && direct_right,
                })?;
            }
            covered_until = covered_until.max(end);
            if direct {
                direct_until = direct_until.max(end);
            }
        }
        if covered_until < 1.0 {
            check_endpoint(&mut endpoints[1], [b[0], b[1]])?;
            let left_direct = if covered_until > 0.0 {
                direct_until >= covered_until
            } else {
                endpoints[0].direct
            };
            self.push_gap(AnchorGap {
                start: covered_until,
                end: 1.0,
                left: covered_until > 0.0 || endpoints[0].present,
                right: endpoints[1].present,
                direct_ends: left_direct && endpoints[1].direct,
            })?;
        }
        Ok(())
    }

    fn push_gap(&mut self, gap: AnchorGap) -> Result<(), ManufacturingError> {
        if self.intervals.len() + self.uncovered.len() >= self.record_limit {
            return Err(error(
                ManufacturingErrorCode::ResourceLimit,
                "combined retained anchor interval budget exceeded",
            ));
        }
        super::reserve_component_record(
            &mut self.uncovered,
            1,
            self.intervals.capacity(),
            self.record_limit,
        )?;
        self.uncovered.push(gap);
        Ok(())
    }
}

fn endpoint_distance_enclosed(
    point: [f64; 3],
    segment: [[f64; 3]; 2],
) -> Result<(f64, f64), ManufacturingError> {
    let point = ProjectedAnchorPoint::new(point)?;
    ProjectedAnchorSegment::new(segment)?.distance_enclosed(point)
}

#[derive(Clone, Copy)]
struct ProjectedAnchorPoint {
    point: [f64; 3],
    error_mm: f64,
}

impl ProjectedAnchorPoint {
    fn new(point: [f64; 3]) -> Result<Self, ManufacturingError> {
        use spiling_contracts::manufacturing::program_coordinates::{
            project_xyz6_point_mm, xyz6_coordinate_error_mm,
        };
        let point = project_xyz6_point_mm(point)?;
        let error_mm =
            xyz6_coordinate_error_mm(point[0])?.hypot(xyz6_coordinate_error_mm(point[1])?);
        Ok(Self { point, error_mm })
    }
}

struct ProjectedAnchorSegment {
    capsule: SegmentCapsule,
    scale: f64,
    error_mm: f64,
}

impl ProjectedAnchorSegment {
    fn new([a, b]: [[f64; 3]; 2]) -> Result<Self, ManufacturingError> {
        let a = ProjectedAnchorPoint::new(a)?;
        let b = ProjectedAnchorPoint::new(b)?;
        let scale = a
            .point
            .into_iter()
            .chain(b.point)
            .fold(1_f64, |scale, coordinate| scale.max(coordinate.abs()));
        let capsule = SegmentCapsule::new([a.point[0], a.point[1]], [b.point[0], b.point[1]], 0.0)?;
        Ok(Self {
            capsule,
            scale,
            error_mm: a.error_mm.max(b.error_mm),
        })
    }

    fn distance_enclosed(
        &self,
        point: ProjectedAnchorPoint,
    ) -> Result<(f64, f64), ManufacturingError> {
        let scale = point
            .point
            .into_iter()
            .fold(self.scale, |scale, coordinate| scale.max(coordinate.abs()));
        let enclosure = point.error_mm + self.error_mm + scale * 64. * f64::EPSILON;
        let distance = self
            .capsule
            .endpoint_distance([point.point[0], point.point[1]])?;
        Ok((distance, enclosure))
    }
}

pub(crate) fn strict_capsule_point(
    point: [f64; 3],
    segment: [[f64; 3]; 2],
    radius_mm: f64,
) -> Result<bool, ManufacturingError> {
    if !radius_mm.is_finite() || radius_mm <= 0.0 {
        return Ok(false);
    }
    let (distance, enclosure) = endpoint_distance_enclosed(point, segment)?;
    Ok((distance + enclosure).next_up() < radius_mm)
}

/// Canonical decimal dimensions admit exact rational capsule comparison.
/// Doubled micrometres represent both XYZ6 points and a half-bead radius.
/// Checked overflow/noncanonical dimensions use the outward floating proof.
fn exact_decimal_bond(
    point: [f64; 3],
    segment: [[f64; 3]; 2],
    width: f64,
) -> Result<Option<bool>, ManufacturingError> {
    use spiling_contracts::manufacturing::program_coordinates::project_xyz6_point_mm;
    let grid = |value: f64| {
        let integer = (value * 1_000_000.).round();
        if integer.is_finite() && integer / 1_000_000. == value {
            (integer as i128).checked_mul(2)
        } else {
            None
        }
    };
    let p = project_xyz6_point_mm(point)?;
    let a = project_xyz6_point_mm(segment[0])?;
    let b = project_xyz6_point_mm(segment[1])?;
    let ([Some(px), Some(py)], [Some(ax), Some(ay)], [Some(bx), Some(by)], Some(radius)) = (
        [p[0], p[1]].map(grid),
        [a[0], a[1]].map(grid),
        [b[0], b[1]].map(grid),
        grid(width),
    ) else {
        return Ok(None);
    };
    let proof = || -> Option<bool> {
        let v = [bx - ax, by - ay];
        let q = [px - ax, py - ay];
        let square = |v: [i128; 2]| v[0].checked_mul(v[0])?.checked_add(v[1].checked_mul(v[1])?);
        let length = square(v)?;
        if length == 0 {
            return Some(false);
        }
        let dot = q[0]
            .checked_mul(v[0])?
            .checked_add(q[1].checked_mul(v[1])?)?;
        let (numerator, denominator) = if dot <= 0 {
            (square(q)?, 1)
        } else if dot >= length {
            (square([px - bx, py - by])?, 1)
        } else {
            let cross = q[0]
                .checked_mul(v[1])?
                .checked_sub(q[1].checked_mul(v[0])?)?;
            (cross.checked_mul(cross)?, length)
        };
        let half = radius / 2;
        Some(
            numerator >= half.checked_mul(half)?.checked_mul(denominator)?
                && numerator < radius.checked_mul(radius)?.checked_mul(denominator)?,
        )
    };
    Ok(proof())
}

/// Maximum nominal overlap is half a bead. The separately returned Cartesian
/// representation enclosure is not a source-to-projection manufacturing slack.
pub(crate) fn endpoint_bond(
    point: [f64; 3],
    segment: [[f64; 3]; 2],
    width: f64,
) -> Result<bool, ManufacturingError> {
    if let Some(bonded) = exact_decimal_bond(point, segment, width)? {
        return Ok(bonded);
    }
    let (distance, enclosure) = endpoint_distance_enclosed(point, segment)?;
    Ok(distance + enclosure < width && distance - enclosure >= width * 0.5)
}

pub(in crate::planner) fn condition_skin_bond_endpoint(
    endpoint: [f64; 3],
    other: [f64; 3],
    wall: [[f64; 3]; 2],
    width: f64,
) -> Result<Option<[f64; 3]>, ManufacturingError> {
    use spiling_contracts::manufacturing::program_coordinates::{
        MIN_DEPOSITION_COMMAND_MM, XYZ6_QUANTUM_MM, project_xyz6_coordinate_mm,
    };
    let along = if endpoint[0] == other[0] {
        1
    } else if endpoint[1] == other[1] {
        0
    } else {
        return Ok(None);
    };
    let (distance, enclosure) = endpoint_distance_enclosed(endpoint, wall)?;
    if distance + enclosure >= width * 0.5 || distance < width * 0.5 - 2.0 * XYZ6_QUANTUM_MM {
        return Ok(None);
    }
    let raw_distance =
        SegmentCapsule::new([wall[0][0], wall[0][1]], [wall[1][0], wall[1][1]], 0.0)?
            .endpoint_distance([endpoint[0], endpoint[1]])?;
    if raw_distance < width * 0.5 || raw_distance >= width {
        return Ok(None);
    }
    let start = project_xyz6_coordinate_mm(endpoint[along])?;
    let limit = project_xyz6_coordinate_mm(other[along])?;
    let direction = (limit - start).signum();
    for steps in [1.0, 2.0] {
        let mut candidate = endpoint;
        candidate[along] = project_xyz6_coordinate_mm(start + direction * steps * XYZ6_QUANTUM_MM)?;
        if direction * (limit - candidate[along]) >= MIN_DEPOSITION_COMMAND_MM
            && endpoint_bond(candidate, wall, width)?
        {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

pub(in crate::planner) fn inward_bond_endpoint(
    endpoint: [f64; 3],
    other: [f64; 3],
    witness: [[f64; 3]; 2],
    width: f64,
) -> Result<Option<[f64; 3]>, ManufacturingError> {
    if endpoint_bond(endpoint, witness, width)? {
        return Ok(Some(endpoint));
    }
    let (distance, enclosure) = endpoint_distance_enclosed(endpoint, witness)?;
    if distance + enclosure >= width {
        return Ok(None);
    }
    let delta = [other[0] - endpoint[0], other[1] - endpoint[1]];
    let length = delta[0].hypot(delta[1]);
    if !length.is_finite() || length <= 0. {
        return Ok(None);
    }
    let direction = [delta[0] / length, delta[1] / length];
    let capsule = SegmentCapsule::new(
        [witness[0][0], witness[0][1]],
        [witness[1][0], witness[1][1]],
        width * 0.75,
    )?;
    let Some((_, exit)) = capsule.interval([endpoint[0], endpoint[1]], direction, length)? else {
        return Ok(None);
    };
    if exit >= length * 0.5 {
        return Ok(None);
    }
    let candidate = [
        endpoint[0] + direction[0] * exit,
        endpoint[1] + direction[1] * exit,
        endpoint[2],
    ];
    Ok(endpoint_bond(candidate, witness, width)?.then_some(candidate))
}

// A capsule is convex: its rectangle and two endpoint disks yield one connected
// interval on a line. Their interval hull is therefore its exact intersection.
impl SegmentCapsule {
    fn new(c: [f64; 2], d: [f64; 2], radius: f64) -> Result<Self, ManufacturingError> {
        let delta = [d[0] - c[0], d[1] - c[1]];
        let length = delta[0].hypot(delta[1]);
        if !length.is_finite() || length <= 0.0 {
            return Err(error(
                ManufacturingErrorCode::UnsupportedGeometry,
                "zero or nonfinite deposited anchor segment",
            ));
        }
        Ok(Self {
            c,
            d,
            unit: [delta[0] / length, delta[1] / length],
            length,
            radius,
        })
    }

    fn excludes_projected_endpoint(&self, point: [f64; 2], reach: f64) -> bool {
        let reach = (reach + XYZ6_PROJECTION_SCREEN_MM).next_up();
        let outside = (0..2).any(|axis| {
            point[axis] < (self.c[axis].min(self.d[axis]) - reach).next_down()
                || point[axis] > (self.c[axis].max(self.d[axis]) + reach).next_up()
        });
        // The expanded box covers coordinate projection on both operands.
        // Keep the ordered projection proof whenever projection could refuse
        // a coordinate or collapse the lower edge to a point.
        outside
            && self
                .c
                .iter()
                .chain(&self.d)
                .chain(&point)
                .all(|coordinate| coordinate.abs() <= MAX_XYZ6_COORDINATE_MM)
            && (0..2).any(|axis| (self.d[axis] - self.c[axis]).abs() > XYZ6_PROJECTION_SCREEN_MM)
    }

    fn endpoint_distance(&self, point: [f64; 2]) -> Result<f64, ManufacturingError> {
        let q = [point[0] - self.c[0], point[1] - self.c[1]];
        let along = dot(q, self.unit).clamp(0.0, self.length);
        let distance = (q[0] - along * self.unit[0]).hypot(q[1] - along * self.unit[1]);
        if !distance.is_finite() {
            return Err(error(
                ManufacturingErrorCode::UnsupportedGeometry,
                "nonfinite nominal endpoint-footprint distance",
            ));
        }
        Ok(distance)
    }

    fn interval(
        &self,
        a: [f64; 2],
        u: [f64; 2],
        length: f64,
    ) -> Result<Option<(f64, f64)>, ManufacturingError> {
        let c = self.c;
        let d = self.d;
        let v = self.unit;
        let anchor_length = self.length;
        let radius = self.radius;
        let q = [a[0] - c[0], a[1] - c[1]];
        let mut interval = None;
        let mut strip = (0.0, length);
        if restrict(&mut strip, dot(q, v), dot(u, v), 0.0, anchor_length)
            && restrict(&mut strip, cross(v, q), cross(v, u), -radius, radius)
        {
            include(&mut interval, strip);
        }
        for center in [c, d] {
            let q = [center[0] - a[0], center[1] - a[1]];
            let along = dot(q, u);
            let perpendicular = cross(q, u);
            let discriminant = radius * radius - perpendicular * perpendicular;
            if !along.is_finite() || !discriminant.is_finite() {
                return Err(error(
                    ManufacturingErrorCode::UnsupportedGeometry,
                    "nominal anchor intersection exceeds finite range",
                ));
            }
            if discriminant >= 0.0 {
                let extent = discriminant.sqrt();
                include(
                    &mut interval,
                    ((along - extent).max(0.0), (along + extent).min(length)),
                );
            }
        }
        // A single tangent point does not provide a positive-length anchor interval.
        Ok(interval.filter(|(start, end)| end > start))
    }
}

fn restrict(interval: &mut (f64, f64), value: f64, slope: f64, min: f64, max: f64) -> bool {
    if slope == 0.0 {
        return value >= min && value <= max;
    }
    let a = (min - value) / slope;
    let b = (max - value) / slope;
    interval.0 = interval.0.max(a.min(b));
    interval.1 = interval.1.min(a.max(b));
    interval.1 >= interval.0
}
fn include(into: &mut Option<(f64, f64)>, interval: (f64, f64)) {
    if interval.1 < interval.0 {
        return;
    }
    if let Some(existing) = into {
        existing.0 = existing.0.min(interval.0);
        existing.1 = existing.1.max(interval.1);
    } else {
        *into = Some(interval);
    }
}
fn dot(a: [f64; 2], b: [f64; 2]) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}
fn cross(a: [f64; 2], b: [f64; 2]) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}

#[cfg(test)]
mod dimension_tests {
    use super::*;

    #[test]
    fn skin_bond_conditioning_recovers_only_lattice_rounding_loss() {
        let wall = [
            [101.02507516227035, 118.09875803040211, 9.021666666666668],
            [120.08945079647431, 118.09285109699714, 9.021666666666668],
        ];
        // 0.22525 mm from the wall raw, but 0.22485 mm once Y rounds to 117.872.
        let endpoint = [107.857, 117.8716, wall[0][2]];
        let other = [endpoint[0], 116.94286889582592, endpoint[2]];
        assert!(!endpoint_bond(endpoint, wall, 0.45).unwrap());
        let conditioned = condition_skin_bond_endpoint(endpoint, other, wall, 0.45)
            .unwrap()
            .unwrap();
        assert_eq!(conditioned, [endpoint[0], 117.871, endpoint[2]]);
        assert!(endpoint_bond(conditioned, wall, 0.45).unwrap());
        assert!(
            condition_skin_bond_endpoint(conditioned, other, wall, 0.45)
                .unwrap()
                .is_none()
        );
        let outside = [endpoint[0], endpoint[1] - 0.3, endpoint[2]];
        let excess_overlap = [endpoint[0], endpoint[1] + 0.0009, endpoint[2]];
        let too_short = [endpoint[0], endpoint[1] - 0.01, endpoint[2]];
        for (start, finish) in [
            (outside, other),
            (excess_overlap, other),
            (endpoint, too_short),
        ] {
            assert!(
                condition_skin_bond_endpoint(start, finish, wall, 0.45)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn endpoint_screen_preserves_refusal_when_lower_edge_collapses_on_projection() {
        let candidate = AnchorCandidate {
            endpoints_mm: [[0.0, 0.0, 0.4], [2.0, 0.0, 0.4]],
            bead_width_mm: 0.4,
        };
        let edge = [[1.0, 0.0, 0.2], [1.0000001, 0.0, 0.2]];
        let mut work = 0;
        let failure = AnchorWorkspace::default()
            .gaps_edges(
                candidate,
                std::iter::once((Ok(edge), true, 0.4)),
                &mut work,
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert_eq!(failure.code, ManufacturingErrorCode::UnsupportedGeometry);
        assert_eq!(work, 1);
    }

    #[test]
    fn projected_screens_preserve_contact_provenance_and_invalid_far_edges() {
        use spiling_contracts::manufacturing::{DepositionKind, WidthProfile};
        let cancel = AtomicBool::new(false);
        let candidate = AnchorCandidate {
            endpoints_mm: [[-2.0, 0.0, 0.4], [2.0, 0.0, 0.4]],
            bead_width_mm: 0.4,
        };
        let path = |x, width_mm| DepositionPath {
            material_domain: None,
            kind: DepositionKind::SolidFill,
            owner: None,
            width: WidthProfile::Constant { width_mm },
            physical_z_mm: [0.0, 0.2],
            points_mm: vec![[x, -1.0, 0.2], [x, 1.0, 0.2]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        let summarize = |rows: &[AnchorGap]| {
            rows.iter()
                .map(|gap| (gap.start, gap.end, gap.left, gap.right, gap.direct_ends))
                .collect::<Vec<_>>()
        };
        let contacts = [path(-2.0, 0.4), path(2.0, 0.4)];
        for x in [0.0000005, 20.0, f64::INFINITY] {
            for width in [0.4, f64::from_bits(1)] {
                let previous = [path(x, width)];
                let mut original = AnchorWorkspace::default();
                let mut screened = AnchorWorkspace::default();
                let (mut old_work, mut new_work) = (0, 0);
                let expected = original
                    .gaps_edges(
                        candidate,
                        projected_edges(previous.iter(), true)
                            .chain(projected_edges(contacts.iter(), false)),
                        &mut old_work,
                        &cancel,
                    )
                    .map(summarize)
                    .map_err(|failure| (failure.code, failure.message));
                let actual = screened
                    .gaps_projected(
                        candidate,
                        previous.iter(),
                        contacts.iter(),
                        &mut new_work,
                        &cancel,
                    )
                    .map(summarize)
                    .map_err(|failure| (failure.code, failure.message));
                assert_eq!(actual, expected);
                assert_eq!(new_work, old_work);
            }
        }
    }

    #[test]
    fn prepared_paths_match_all_edge_gaps_and_cumulative_work() {
        use spiling_contracts::manufacturing::{DepositionKind, WidthProfile};
        let mut paths = (0..32)
            .map(|i| {
                let x = f64::from(i) * 12.0 - 48.0;
                DepositionPath {
                    material_domain: None,
                    kind: DepositionKind::SolidFill,
                    owner: None,
                    width: WidthProfile::PerEdge {
                        widths_mm: vec![0.4, 1.2],
                    },
                    physical_z_mm: [0.0, 0.2],
                    points_mm: vec![
                        [x, -2.0, 0.2],
                        [x + 0.0000005, 2.0, 0.2],
                        [x + 3.0, -2.0, 0.2],
                    ],
                    arcs: Vec::new(),
                    exposed: false,
                    connectors: Vec::new(),
                    overhangs: Vec::new(),
                    ams_slot: None,
                }
            })
            .collect::<Vec<_>>();
        // Internal vertices, rather than just path endpoints, may supply support.
        paths[31].points_mm[1] = [-0.0, 0.0, 0.2];
        let cancel = AtomicBool::new(false);
        let prepared = PreparedAnchorPaths::new(paths.iter(), &cancel).unwrap();
        let gaps = |rows: &[AnchorGap]| {
            rows.iter()
                .map(|g| (g.start, g.end, g.left, g.right, g.direct_ends))
                .collect::<Vec<_>>()
        };
        for x in [
            -60.0, -48.0, -0.0000005, -0.0, 0.0000005, 12.0, 200.0, 400.0,
        ] {
            for width in [0.2, 0.4, 1.2, 4.0] {
                let candidate = AnchorCandidate {
                    endpoints_mm: [[x, -3.0, 0.4], [x + 1.0, 3.0, 0.4]],
                    bead_width_mm: width,
                };
                assert!(
                    prepared
                        .inputs(candidate)
                        .any(|entry| matches!(entry, AnchorInput::Skipped(_)))
                );
                for initial in [0, usize::MAX - 64, usize::MAX - 63, usize::MAX] {
                    let (mut original, mut indexed, mut screened) = (
                        AnchorWorkspace::default(),
                        AnchorWorkspace::default(),
                        AnchorWorkspace::default(),
                    );
                    let (mut old_work, mut new_work, mut screened_work) =
                        (initial, initial, initial);
                    let expected = original
                        .gaps_edges(
                            candidate,
                            projected_edges(paths.iter(), true),
                            &mut old_work,
                            &cancel,
                        )
                        .map(gaps)
                        .map_err(|e| (e.code, e.message));
                    let actual = indexed
                        .gaps_prepared(candidate, &prepared, &mut new_work, &cancel)
                        .map(gaps)
                        .map_err(|e| (e.code, e.message));
                    assert_eq!(actual, expected, "x={x}, width={width}, initial={initial}");
                    assert_eq!(new_work, old_work);
                    let screened = screened
                        .gaps_projected(
                            candidate,
                            paths.iter(),
                            std::iter::empty(),
                            &mut screened_work,
                            &cancel,
                        )
                        .map(gaps)
                        .map_err(|e| (e.code, e.message));
                    assert_eq!(screened, expected);
                    assert_eq!(screened_work, old_work);
                }
            }
        }
    }
    #[test]
    fn prepared_paths_preserve_invalid_candidate_and_cancellation_refusals() {
        let cancel = AtomicBool::new(false);
        let prepared = PreparedAnchorPaths::new(std::iter::empty(), &cancel).unwrap();
        let candidate = AnchorCandidate {
            endpoints_mm: [[0.0; 3], [1.0, 0.0, 0.0]],
            bead_width_mm: 0.0,
        };
        let mut workspace = AnchorWorkspace::default();
        assert!(
            workspace
                .gaps_prepared(candidate, &prepared, &mut 0, &cancel)
                .is_err()
        );
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(matches!(
            workspace.gaps_prepared(candidate, &prepared, &mut 0, &cancel),
            Err(ManufacturingError {
                code: ManufacturingErrorCode::Cancelled,
                ..
            })
        ));
    }

    #[test]
    fn preparation_rejects_malformed_paths_even_far_outside_the_query() {
        use spiling_contracts::manufacturing::{DepositionKind, WidthProfile};
        let path = DepositionPath {
            material_domain: None,
            kind: DepositionKind::SolidFill,
            owner: None,
            width: WidthProfile::Constant { width_mm: 0.4 },
            physical_z_mm: [0.0, 0.2],
            points_mm: vec![[1000.0, 1000.0, 0.2], [1001.0, 1000.0, 0.2]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        let cancel = AtomicBool::new(false);
        for invalid in 0..3 {
            let mut path = path.clone();
            match invalid {
                0 => path.points_mm[1][0] = f64::NAN,
                1 => path.width = WidthProfile::Constant { width_mm: f64::NAN },
                _ => path.width = WidthProfile::PerEdge { widths_mm: vec![] },
            }
            assert!(PreparedAnchorPaths::new(std::iter::once(&path), &cancel).is_err());
        }
    }

    #[test]
    fn previous_capsule_radius_is_independent_of_candidate_endpoint_radius() {
        let cancel = AtomicBool::new(false);
        let mut workspace = AnchorWorkspace::default();
        let candidate = AnchorCandidate {
            endpoints_mm: [[0.0, 0.0, 0.7], [2.0, 0.0, 0.7]],
            bead_width_mm: 0.8,
        };
        for (width, start, end) in [(0.4, 0.4, 0.6), (1.2, 0.2, 0.8)] {
            let gaps = workspace
                .gaps_edges(
                    candidate,
                    std::iter::once((Ok([[1.0, -1.0, 0.4], [1.0, 1.0, 0.4]]), true, width)),
                    &mut 0,
                    &cancel,
                )
                .unwrap();
            assert_eq!(gaps.len(), 2);
            assert!((gaps[0].end - start).abs() < 1e-12);
            assert!((gaps[1].start - end).abs() < 1e-12);
        }
    }
}
