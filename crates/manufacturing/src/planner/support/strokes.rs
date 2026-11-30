// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

use super::anchors::{
    AnchorGap, EdgeCollectScratch, InventoryStats, LowerFloor, NominalAnchorPaths,
};
use super::{AnchorCandidate, AnchorWorkspace};
use crate::check_cancel;
use crate::planner::OFFSET_TOLERANCE_MM;
#[cfg(test)]
use spiling_contracts::manufacturing::WidthProfile;
use spiling_contracts::manufacturing::{
    DepositionEdges, DepositionKind, DepositionPath, MAX_SPARSE_UNSUPPORTED_RUN_WIDTHS,
    ManufacturingError, PlanarPrintRecipe, program_coordinates::XYZ6_PROJECTION_SCREEN_MM,
};
use std::sync::atomic::AtomicBool;

/// Lower capsule edges above which a nominal inventory replaces the
/// per-run linear scan. Selection only; both routes give identical results.
const MIN_ANCHOR_INVENTORY_EDGES: usize = 64;

#[derive(Debug)]
pub(crate) enum GapKind {
    Supported,
    Bridge,
    Contact,
    Demand,
}

pub(crate) fn gap_kind(gap: &AnchorGap, span: f64, width: f64, limit: f64) -> GapKind {
    let left = gap.left;
    let right = gap.right;
    // A fully unanchored tiny sampled edge is not a supported overhang. Anchors
    // must be actual positive intervals or certified endpoint-footprint overlap.
    // An anchored end holds up to half a bead of overhang; anchoring both
    // ends holds at least as much. Replay measures the emitted XYZ6 road with
    // an outward length enclosure, so a span that only ties an allowance in
    // raw arithmetic (lattice-aligned support often does) is not accepted.
    let span = span + XYZ6_PROJECTION_SCREEN_MM;
    if (left || right) && span <= width * 0.5 + 2.0 * OFFSET_TOLERANCE_MM {
        return GapKind::Supported;
    }
    if left && right && span <= limit {
        if gap.direct_ends {
            GapKind::Bridge
        } else {
            GapKind::Contact
        }
    } else {
        GapKind::Demand
    }
}

#[derive(Clone)]
pub(in crate::planner) struct Failure {
    pub(in crate::planner) path: usize,
    pub(in crate::planner) first: usize,
    pub(in crate::planner) last: usize,
    pub(in crate::planner) start: f64,
    pub(in crate::planner) end: f64,
    pub(in crate::planner) span: f64,
}
#[derive(Clone)]
pub(in crate::planner) struct Admission {
    pub(in crate::planner) bridges: Vec<usize>,
    /// Ascending indices of every path with an unsupported span; `failure`
    /// names the first. A path's own analysis fails iff it is listed here.
    pub(in crate::planner) unanchored: Vec<usize>,
    pub(in crate::planner) failure: Option<Failure>,
    pub(in crate::planner) worst_unanchored_mm: f64,
    pub(in crate::planner) worst_unanchored_bounds_mm: Option<spiling_contracts::geometry::AabbMm>,
}

fn span_bounds_mm(
    path: &DepositionPath,
    first: usize,
    last: usize,
    start: f64,
    end: f64,
) -> Option<spiling_contracts::geometry::AabbMm> {
    let a = *path.points_mm.get(first)?;
    let b = *path.points_mm.get(last)?;
    let p0 = [a[0] + (b[0] - a[0]) * start, a[1] + (b[1] - a[1]) * start];
    let p1 = [a[0] + (b[0] - a[0]) * end, a[1] + (b[1] - a[1]) * end];
    let z0 = path.physical_z_mm[0].min(path.physical_z_mm[1]);
    let z1 = path.physical_z_mm[0].max(path.physical_z_mm[1]);
    spiling_contracts::geometry::AabbMm::new(
        [p0[0].min(p1[0]), p0[1].min(p1[1]), z0],
        [p0[0].max(p1[0]), p0[1].max(p1[1]), z1],
    )
    .ok()
}

pub(in crate::planner) fn analyze<'a>(
    paths: &[DepositionPath],
    previous: impl Iterator<Item = &'a DepositionPath> + Clone,
    contacts: impl Iterator<Item = &'a DepositionPath> + Clone,
    recipe: &PlanarPrintRecipe,
    anchors: &mut AnchorWorkspace,
    work: &mut usize,
    cancel: &AtomicBool,
) -> Result<Admission, ManufacturingError> {
    LowerStrokes::new(previous, contacts).analyze(paths, recipe, anchors, work, cancel)
}

/// One fixed borrowed previous/contact lower set for repeated stroke analyses.
/// Each analysis admits the nominal inventory against the workspace exactly as
/// a fresh inventory would be admitted; an admitted inventory is built at most
/// once and released as soon as an analysis would not admit it.
pub(in crate::planner) struct LowerStrokes<'a, P, C> {
    previous: P,
    contacts: C,
    large: Option<bool>,
    stats: Option<Option<InventoryStats>>,
    inventory: Option<NominalAnchorPaths<'a>>,
}

impl<'a, P, C> LowerStrokes<'a, P, C>
where
    P: Iterator<Item = &'a DepositionPath> + Clone,
    C: Iterator<Item = &'a DepositionPath> + Clone,
{
    pub(in crate::planner) fn new(previous: P, contacts: C) -> Self {
        Self {
            previous,
            contacts,
            large: None,
            stats: None,
            inventory: None,
        }
    }

    /// The borrowed previous and contact strokes this set queries.
    pub(in crate::planner) fn operands(&self) -> (P, C) {
        (self.previous.clone(), self.contacts.clone())
    }

    /// A second inventory over the same lower strokes, with its own index
    /// and scratch, for queries on another thread.
    pub(in crate::planner) fn fresh(&self) -> Self {
        Self::new(self.previous.clone(), self.contacts.clone())
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.inventory
            .as_ref()
            .map_or(0, NominalAnchorPaths::retained_bytes)
    }

    fn admit_inventory(
        &mut self,
        anchors: &AnchorWorkspace,
        cancel: &AtomicBool,
    ) -> Result<bool, ManufacturingError> {
        let large = match self.large {
            Some(large) => large,
            None => {
                let mut edges = 0usize;
                let large = self
                    .previous
                    .clone()
                    .chain(self.contacts.clone())
                    .any(|path| {
                        edges = edges.saturating_add(path.points_mm.len().saturating_sub(1));
                        edges >= MIN_ANCHOR_INVENTORY_EDGES
                    });
                self.large = Some(large);
                large
            }
        };
        if !large {
            return Ok(false);
        }
        let stats = match self.stats {
            Some(stats) => stats,
            None => {
                let stats =
                    InventoryStats::new(self.previous.clone(), self.contacts.clone(), cancel)?;
                self.stats = Some(stats);
                stats
            }
        };
        let Some(stats) = stats.filter(|stats| stats.admits(anchors)) else {
            self.inventory = None;
            return Ok(false);
        };
        if self.inventory.is_none() {
            self.inventory = Some(NominalAnchorPaths::build(
                self.previous.clone(),
                self.contacts.clone(),
                stats,
                cancel,
            )?);
        }
        if !self
            .inventory
            .as_ref()
            .is_some_and(|inventory| inventory.admitted(anchors))
        {
            self.inventory = None;
            return Ok(false);
        }
        Ok(true)
    }

    /// Gaps of one candidate against direct previous strokes ending at
    /// `lower_z`, plus contact strokes at or below it when `contacts`. The
    /// result equals the filtered linear query over the same borrowed paths.
    pub(in crate::planner) fn gaps<'w>(
        &mut self,
        candidate: AnchorCandidate,
        lower_z: f64,
        contacts: bool,
        anchors: &'w mut AnchorWorkspace,
        work: &mut usize,
        cancel: &AtomicBool,
    ) -> Result<&'w [AnchorGap], ManufacturingError> {
        if self.admit_inventory(anchors, cancel)? {
            let inventory = self.inventory.as_mut().expect("admitted anchor inventory");
            inventory.index_for(1, cancel)?;
            let floor = LowerFloor {
                z: lower_z,
                contacts,
                supplied: false,
            };
            return anchors.gaps_floor(candidate, floor, inventory, work, cancel);
        }
        anchors.gaps(
            candidate,
            self.previous
                .clone()
                .filter(move |lower| lower.physical_z_mm[1] == lower_z),
            self.contacts
                .clone()
                .filter(move |lower| contacts && lower.physical_z_mm[1] <= lower_z),
            work,
            cancel,
        )
    }

    pub(in crate::planner) fn gaps_supplied_contacts<'workspace>(
        &mut self,
        candidate: AnchorCandidate,
        lower_z: f64,
        contacts: bool,
        anchors: &'workspace mut AnchorWorkspace,
        work: &mut usize,
        cancel: &AtomicBool,
    ) -> Result<&'workspace [super::anchors::AnchorGap], ManufacturingError> {
        if self.admit_inventory(anchors, cancel)? {
            let inventory = self.inventory.as_mut().expect("admitted anchor inventory");
            inventory.index_for(1, cancel)?;
            return anchors
                .gaps_supplied_contacts(candidate, lower_z, contacts, inventory, work, cancel);
        }
        anchors.gaps(
            candidate,
            self.previous
                .clone()
                .filter(move |lower| lower.physical_z_mm[1] == lower_z),
            self.contacts.clone().filter(move |_| contacts),
            work,
            cancel,
        )
    }

    /// Admit the nominal inventory, ensure its edge grid is built, and cache
    /// every distinct query floor so `shared_inventory()` can be queried
    /// concurrently across worker threads with zero index duplication.
    pub(super) fn prepare_shared_floors(
        &mut self,
        candidates: usize,
        floors: impl IntoIterator<Item = LowerFloor>,
        anchors: &AnchorWorkspace,
        cancel: &AtomicBool,
    ) -> Result<Option<usize>, ManufacturingError> {
        if !self.admit_inventory(anchors, cancel)? {
            return Ok(None);
        }
        let inventory = self.inventory.as_mut().expect("admitted anchor inventory");
        inventory.index_for(candidates, cancel)?;
        let mut seen: Vec<(u64, bool, bool)> = Vec::new();
        let mut max_eligible = 0usize;
        for floor in floors {
            let key = (floor.z.to_bits(), floor.contacts, floor.supplied);
            if !seen.contains(&key) {
                seen.push(key);
                max_eligible = max_eligible.max(inventory.prepare_floor(floor));
            }
        }
        Ok(Some(max_eligible))
    }

    pub(super) fn shared_inventory(&self) -> Option<&NominalAnchorPaths<'a>> {
        self.inventory.as_ref()
    }

    pub(super) fn prepare_shared(
        &mut self,
        candidates: usize,
        floors: impl IntoIterator<Item = LowerFloor>,
        anchors: &AnchorWorkspace,
        cancel: &AtomicBool,
    ) -> Result<Option<(&NominalAnchorPaths<'a>, usize)>, ManufacturingError> {
        let Some(max_eligible) = self.prepare_shared_floors(candidates, floors, anchors, cancel)?
        else {
            return Ok(None);
        };
        Ok(self
            .inventory
            .as_ref()
            .map(|inventory| (inventory, max_eligible)))
    }

    pub(in crate::planner) fn analyze(
        &mut self,
        paths: &[DepositionPath],
        recipe: &PlanarPrintRecipe,
        anchors: &mut AnchorWorkspace,
        work: &mut usize,
        cancel: &AtomicBool,
    ) -> Result<Admission, ManufacturingError> {
        self.analyze_reusing(paths, recipe, anchors, work, cancel, |_, _| None)
    }

    /// `reuse` returns the bridge verdict only for an already admitted path
    /// under these exact lower operands and recipe. Analyze every other path
    /// in order so the failing-run selection is unchanged.
    pub(super) fn analyze_reusing(
        &mut self,
        paths: &[DepositionPath],
        recipe: &PlanarPrintRecipe,
        anchors: &mut AnchorWorkspace,
        work: &mut usize,
        cancel: &AtomicBool,
        mut reuse: impl FnMut(usize, &DepositionPath) -> Option<bool>,
    ) -> Result<Admission, ManufacturingError> {
        let mut result = Admission {
            bridges: Vec::new(),
            unanchored: Vec::new(),
            failure: None,
            worst_unanchored_mm: 0.0,
            worst_unanchored_bounds_mm: None,
        };
        if paths.is_empty() {
            return Ok(result);
        }
        let mut todo: Vec<usize> = Vec::with_capacity(paths.len());
        let mut reused_bridges: Vec<usize> = Vec::new();
        for (path_index, path) in paths.iter().enumerate() {
            check_cancel(cancel)?;
            if let Some(bridge) = reuse(path_index, path) {
                if bridge {
                    reused_bridges.push(path_index);
                }
            } else {
                todo.push(path_index);
            }
        }
        if todo.is_empty() {
            result.bridges = reused_bridges;
            return Ok(result);
        }
        if todo.len() >= 16
            && let Some((inventory, max_eligible)) = self.prepare_shared(
                todo.len(),
                todo.iter().map(|&idx| LowerFloor {
                    z: paths[idx].physical_z_mm[0],
                    contacts: true,
                    supplied: false,
                }),
                anchors,
                cancel,
            )?
        {
            let groups = (todo.len() / 8).min(rayon::current_num_threads()).min(16);
            if groups >= 2 {
                let worker_budget = anchors.record_limit() / groups;
                let needed_records = inventory
                    .reserved_records()
                    .saturating_add(max_eligible.saturating_mul(2))
                    .saturating_add(64);
                let scratch_bytes = groups
                    .saturating_mul(inventory.edge_count())
                    .saturating_mul(std::mem::size_of::<u32>());
                if worker_budget >= needed_records
                    && scratch_bytes <= crate::working_set::bytes() / 16
                {
                    return analyze_todo_parallel(
                        paths,
                        &todo,
                        reused_bridges,
                        inventory,
                        recipe,
                        groups,
                        worker_budget,
                        work,
                        cancel,
                    );
                }
            }
        }
        let admitted = self.admit_inventory(anchors, cancel)?;
        let Self {
            previous,
            contacts,
            inventory,
            ..
        } = self;
        let mut prepared = if admitted { inventory.as_mut() } else { None };
        let mut reused_iter = reused_bridges.into_iter().peekable();
        for path_index in todo {
            while reused_iter.peek().is_some_and(|&idx| idx < path_index) {
                result.bridges.push(reused_iter.next().expect("peeked"));
            }
            let path = &paths[path_index];
            check_cancel(cancel)?;
            let mut has_bridge = false;
            let mut unanchored = false;
            // A curved Gyroid road cannot become a taut straight bridge merely
            // because its approximation contains short chords. Carry gaps over
            // chord boundaries until an actual positive lower contact resets it.
            // Cathedral loops are whole constructions too: their runs are
            // judged along the road, and they never become bridges.
            let curved_fill = path.kind == DepositionKind::SparseFill
                && matches!(
                    recipe.sparse_infill,
                    spiling_contracts::manufacturing::SparseInfillPolicy::Gyroid
                        | spiling_contracts::manufacturing::SparseInfillPolicy::WebRoof { .. }
                );
            let straight_diagonal_fill = path.kind == DepositionKind::SparseFill
                && matches!(
                    recipe.sparse_infill,
                    spiling_contracts::manufacturing::SparseInfillPolicy::CrossHatch
                        | spiling_contracts::manufacturing::SparseInfillPolicy::Lightning
                );
            let mut curved_gap = 0.0_f64;
            for (first, last, width_mm) in StrokeRuns::for_path(path)? {
                let a = path.points_mm[first];
                let b = path.points_mm[last];
                let length = (b[0] - a[0]).hypot(b[1] - a[1]);
                let mut bridge = false;
                let mut demand = false;
                let candidate = AnchorCandidate {
                    endpoints_mm: [a, b],
                    bead_width_mm: width_mm,
                };
                let gaps = if let Some(prepared) = prepared.as_mut() {
                    prepared.index_for(1, cancel)?;
                    anchors.gaps_nominal(
                        candidate,
                        path.physical_z_mm[0],
                        prepared,
                        work,
                        cancel,
                    )?
                } else {
                    anchors.gaps(
                        candidate,
                        previous
                            .clone()
                            .filter(|lower| lower.physical_z_mm[1] == path.physical_z_mm[0]),
                        contacts
                            .clone()
                            .filter(|lower| lower.physical_z_mm[1] <= path.physical_z_mm[0]),
                        work,
                        cancel,
                    )?
                };
                let mut cursor = 0.0;
                for gap in gaps {
                    let start = gap.start;
                    let end = gap.end;
                    let span = (end - start) * length;
                    if curved_fill {
                        if start > cursor {
                            curved_gap = 0.0;
                        }
                        curved_gap += span;
                        // Only real lower contact can admit a short overhang.
                        // Curves have no straight-bridge process substitution,
                        // but a short unanchored run of hidden sparse infill
                        // prints as is: demand support only beyond the run
                        // independent replay accepts.
                        let exceeded = curved_gap > MAX_SPARSE_UNSUPPORTED_RUN_WIDTHS * width_mm
                            && !matches!(
                                gap_kind(gap, curved_gap, width_mm, 0.0),
                                GapKind::Supported
                            );
                        unanchored |= exceeded;
                        if exceeded
                            && result
                                .failure
                                .as_ref()
                                .is_none_or(|old| curved_gap > old.span)
                        {
                            result.failure = Some(Failure {
                                path: path_index,
                                first,
                                last,
                                start,
                                end,
                                span: curved_gap,
                            });
                            if curved_gap > result.worst_unanchored_mm {
                                result.worst_unanchored_mm = curved_gap;
                                result.worst_unanchored_bounds_mm =
                                    span_bounds_mm(path, first, last, start, end);
                            }
                        }
                        cursor = end;
                        continue;
                    }
                    if path.kind == DepositionKind::SeparatorWall
                        && !matches!(
                            gap_kind(gap, span, width_mm, recipe.process.max_bridge_span_mm),
                            GapKind::Supported
                        )
                    {
                        return Err(crate::error(
                            spiling_contracts::manufacturing::ManufacturingErrorCode::UnsupportedGeometry,
                            "UnsupportedInterface: permanent separator needs actual lower strokes; Bridge/support substitution is not authorized",
                        ));
                    }
                    match gap_kind(gap, span, width_mm, recipe.process.max_bridge_span_mm) {
                        GapKind::Supported => {}
                        // Preserve eligible contact provenance. Only a consumed,
                        // explicitly constructed Bridge uses bridge process here;
                        // ordinary contact-supported rows stay ordinary.
                        GapKind::Contact => bridge |= path.kind == DepositionKind::Bridge,
                        GapKind::Bridge => {
                            // Straight diagonal sparse infill (`CrossHatch`/`Lightning`)
                            // spans perpendicular lower ribs within the bridge limit as
                            // ordinary `SparseFill` (admitted directly by verifier::supports).
                            if !straight_diagonal_fill {
                                bridge = true;
                            }
                        }
                        GapKind::Demand => {
                            if straight_diagonal_fill
                                && span <= MAX_SPARSE_UNSUPPORTED_RUN_WIDTHS * width_mm
                            {
                                continue;
                            }
                            demand = true;
                            unanchored = true;
                            if span > result.worst_unanchored_mm {
                                result.worst_unanchored_mm = span;
                                result.worst_unanchored_bounds_mm =
                                    span_bounds_mm(path, first, last, start, end);
                            }
                            if result.failure.is_none() {
                                result.failure = Some(Failure {
                                    path: path_index,
                                    first,
                                    last,
                                    start,
                                    end,
                                    span,
                                });
                            }
                        }
                    }
                }
                if curved_fill && cursor < 1.0 {
                    curved_gap = 0.0;
                }
                if !demand {
                    has_bridge |= bridge;
                }
            }
            if has_bridge {
                result.bridges.push(path_index);
            }
            if unanchored {
                result.unanchored.push(path_index);
            }
        }
        result.bridges.extend(reused_iter);
        Ok(result)
    }
}

struct PathAnalysis {
    path_index: usize,
    has_bridge: bool,
    unanchored: bool,
    is_curved: bool,
    worst_unanchored_mm: f64,
    worst_unanchored_bounds_mm: Option<spiling_contracts::geometry::AabbMm>,
    failure: Option<Failure>,
    error: Option<ManufacturingError>,
}

/// Non-speculative parallel stroke analysis over one shared immutable
/// `NominalAnchorPaths`. Every path in `todo` is analyzed exactly once (1.00x
/// total work) and reduced in ascending `path_index` order so bridges,
/// unanchored indices, failure selection, worst span, errors, and work charges
/// match the serial pass bit-for-bit.
#[expect(
    clippy::too_many_arguments,
    reason = "Explicit shared inventory, recipe, worker budget and work accounting"
)]
fn analyze_todo_parallel(
    paths: &[DepositionPath],
    todo: &[usize],
    reused_bridges: Vec<usize>,
    inventory: &NominalAnchorPaths<'_>,
    recipe: &PlanarPrintRecipe,
    groups: usize,
    worker_budget: usize,
    work: &mut usize,
    cancel: &AtomicBool,
) -> Result<Admission, ManufacturingError> {
    use rayon::prelude::*;
    let working_set = crate::working_set::current();
    let per_group: Vec<(Vec<PathAnalysis>, usize)> = (0..groups)
        .into_par_iter()
        .map(|group| {
            crate::working_set::scope(working_set, || {
                let mut local_anchors = AnchorWorkspace::default();
                local_anchors.set_budget(worker_budget);
                let mut scratch = EdgeCollectScratch::default();
                let mut local_work = 0usize;
                let mut outcomes = Vec::with_capacity(todo.len().div_ceil(groups));
                for slot in (group..todo.len()).step_by(groups) {
                    let path_index = todo[slot];
                    let path = &paths[path_index];
                    if let Err(err) = check_cancel(cancel) {
                        outcomes.push(PathAnalysis {
                            path_index,
                            has_bridge: false,
                            unanchored: false,
                            is_curved: false,
                            worst_unanchored_mm: 0.0,
                            worst_unanchored_bounds_mm: None,
                            failure: None,
                            error: Some(err),
                        });
                        break;
                    }
                    let curved_fill = path.kind == DepositionKind::SparseFill
                        && matches!(
                            recipe.sparse_infill,
                            spiling_contracts::manufacturing::SparseInfillPolicy::Gyroid
                                | spiling_contracts::manufacturing::SparseInfillPolicy::WebRoof { .. }
                        );
                    let straight_diagonal_fill = path.kind == DepositionKind::SparseFill
                        && matches!(
                            recipe.sparse_infill,
                            spiling_contracts::manufacturing::SparseInfillPolicy::CrossHatch
                                | spiling_contracts::manufacturing::SparseInfillPolicy::Lightning
                        );
                    let mut has_bridge = false;
                    let mut unanchored = false;
                    let mut worst_unanchored_mm = 0.0_f64;
                    let mut worst_unanchored_bounds_mm = None;
                    let mut failure: Option<Failure> = None;
                    let mut curved_gap = 0.0_f64;
                    let mut path_error = None;
                    let runs = match StrokeRuns::for_path(path) {
                        Ok(runs) => runs,
                        Err(err) => {
                            outcomes.push(PathAnalysis {
                                path_index,
                                has_bridge: false,
                                unanchored: false,
                                is_curved: curved_fill,
                                worst_unanchored_mm: 0.0,
                                worst_unanchored_bounds_mm: None,
                                failure: None,
                                error: Some(err),
                            });
                            continue;
                        }
                    };
                    'runs: for (first, last, width_mm) in runs {
                        let a = path.points_mm[first];
                        let b = path.points_mm[last];
                        let length = (b[0] - a[0]).hypot(b[1] - a[1]);
                        let mut bridge = false;
                        let mut demand = false;
                        let candidate = AnchorCandidate {
                            endpoints_mm: [a, b],
                            bead_width_mm: width_mm,
                        };
                        let gaps = match local_anchors.gaps_nominal_shared(
                            candidate,
                            path.physical_z_mm[0],
                            inventory,
                            &mut scratch,
                            &mut local_work,
                            cancel,
                        ) {
                            Ok(gaps) => gaps,
                            Err(err) => {
                                path_error = Some(err);
                                break 'runs;
                            }
                        };
                        let mut cursor = 0.0;
                        for gap in gaps {
                            let start = gap.start;
                            let end = gap.end;
                            let span = (end - start) * length;
                            if curved_fill {
                                if start > cursor {
                                    curved_gap = 0.0;
                                }
                                curved_gap += span;
                                let exceeded =
                                    curved_gap > MAX_SPARSE_UNSUPPORTED_RUN_WIDTHS * width_mm
                                        && !matches!(
                                            gap_kind(gap, curved_gap, width_mm, 0.0),
                                            GapKind::Supported
                                        );
                                unanchored |= exceeded;
                                if exceeded
                                    && failure.as_ref().is_none_or(|old| curved_gap > old.span)
                                {
                                    failure = Some(Failure {
                                        path: path_index,
                                        first,
                                        last,
                                        start,
                                        end,
                                        span: curved_gap,
                                    });
                                    if curved_gap > worst_unanchored_mm {
                                        worst_unanchored_mm = curved_gap;
                                        worst_unanchored_bounds_mm =
                                            span_bounds_mm(path, first, last, start, end);
                                    }
                                }
                                cursor = end;
                                continue;
                            }
                            if path.kind == DepositionKind::SeparatorWall
                                && !matches!(
                                    gap_kind(
                                        gap,
                                        span,
                                        width_mm,
                                        recipe.process.max_bridge_span_mm
                                    ),
                                    GapKind::Supported
                                )
                            {
                                path_error = Some(crate::error(
                                    spiling_contracts::manufacturing::ManufacturingErrorCode::UnsupportedGeometry,
                                    "UnsupportedInterface: permanent separator needs actual lower strokes; Bridge/support substitution is not authorized",
                                ));
                                break 'runs;
                            }
                            match gap_kind(gap, span, width_mm, recipe.process.max_bridge_span_mm) {
                                GapKind::Supported => {}
                                GapKind::Contact => bridge |= path.kind == DepositionKind::Bridge,
                                GapKind::Bridge => {
                                    if !straight_diagonal_fill {
                                        bridge = true;
                                    }
                                }
                                GapKind::Demand => {
                                    if straight_diagonal_fill
                                        && span <= MAX_SPARSE_UNSUPPORTED_RUN_WIDTHS * width_mm
                                    {
                                        continue;
                                    }
                                    demand = true;
                                    unanchored = true;
                                    if span > worst_unanchored_mm {
                                        worst_unanchored_mm = span;
                                        worst_unanchored_bounds_mm =
                                            span_bounds_mm(path, first, last, start, end);
                                    }
                                    if failure.is_none() {
                                        failure = Some(Failure {
                                            path: path_index,
                                            first,
                                            last,
                                            start,
                                            end,
                                            span,
                                        });
                                    }
                                }
                            }
                        }
                        if curved_fill && cursor < 1.0 {
                            curved_gap = 0.0;
                        }
                        if !demand {
                            has_bridge |= bridge;
                        }
                    }
                    outcomes.push(PathAnalysis {
                        path_index,
                        has_bridge,
                        unanchored,
                        is_curved: curved_fill,
                        worst_unanchored_mm,
                        worst_unanchored_bounds_mm,
                        failure,
                        error: path_error,
                    });
                }
                (outcomes, local_work)
            })
        })
        .collect();

    let mut ordered: Vec<Option<PathAnalysis>> = (0..todo.len()).map(|_| None).collect();
    let mut total_work = 0usize;
    for (group, (outcomes, local_work)) in per_group.into_iter().enumerate() {
        total_work = total_work.checked_add(local_work).ok_or_else(|| {
            crate::error(
                spiling_contracts::manufacturing::ManufacturingErrorCode::ResourceLimit,
                "cumulative deposited-stroke anchor work counter overflow",
            )
        })?;
        for (k, outcome) in outcomes.into_iter().enumerate() {
            let slot = group + k * groups;
            ordered[slot] = Some(outcome);
        }
    }
    let mut result = Admission {
        bridges: Vec::new(),
        unanchored: Vec::new(),
        failure: None,
        worst_unanchored_mm: 0.0,
        worst_unanchored_bounds_mm: None,
    };
    let mut reused_iter = reused_bridges.into_iter().peekable();
    for entry in ordered {
        let Some(p) = entry else {
            return Err(crate::error(
                spiling_contracts::manufacturing::ManufacturingErrorCode::Cancelled,
                "support stroke analysis cancelled",
            ));
        };
        if let Some(err) = p.error {
            return Err(err);
        }
        while reused_iter.peek().is_some_and(|&idx| idx < p.path_index) {
            result.bridges.push(reused_iter.next().expect("peeked"));
        }
        if p.has_bridge {
            result.bridges.push(p.path_index);
        }
        if p.unanchored {
            result.unanchored.push(p.path_index);
        }
        if p.is_curved {
            if let Some(f) = p.failure
                && result.failure.as_ref().is_none_or(|old| f.span > old.span)
            {
                if f.span > result.worst_unanchored_mm {
                    result.worst_unanchored_mm = f.span;
                    result.worst_unanchored_bounds_mm = p.worst_unanchored_bounds_mm;
                }
                result.failure = Some(f);
            }
        } else {
            if p.worst_unanchored_mm > result.worst_unanchored_mm {
                result.worst_unanchored_mm = p.worst_unanchored_mm;
                result.worst_unanchored_bounds_mm = p.worst_unanchored_bounds_mm;
            }
            if result.failure.is_none() {
                result.failure = p.failure;
            }
        }
    }
    result.bridges.extend(reused_iter);
    super::anchors::charge_pairs(work, total_work)?;
    Ok(result)
}

/// Maximal straight strokes, including across the seam of a closed contour.
/// Native points are never removed or moved. Only floating arithmetic roundoff
/// in the two-product cross product admits collinearity; curved edges stay distinct.
pub(crate) struct StrokeRuns<'a> {
    points: &'a [[f64; 3]],
    widths: DepositionEdges<'a>,
    closed: bool,
    seam: usize,
    consumed: usize,
    segments: usize,
}
impl<'a> StrokeRuns<'a> {
    pub(crate) fn for_path(path: &'a DepositionPath) -> Result<Self, ManufacturingError> {
        let widths = path.checked_edges()?;
        let points = &path.points_mm;
        let segments = widths.len();
        let mut result = Self {
            points,
            widths,
            segments,
            closed: segments > 1 && points.first() == points.last(),
            seam: 0,
            consumed: 0,
        };
        if result.closed {
            result.seam = (0..result.segments)
                .find(|&i| {
                    let previous = (i + result.segments - 1) % result.segments;
                    result.width(previous) != result.width(i)
                        || !straight(
                            result.points[previous],
                            result.points[i],
                            result.points[(i + 1) % result.segments],
                        )
                })
                .unwrap_or(0);
        }
        Ok(result)
    }
    fn width(&self, edge: usize) -> f64 {
        self.widths
            .edge(edge)
            .expect("stroke run stays within its validated edge view")
            .width_mm
    }
    fn vertex(&self, offset: usize) -> usize {
        if self.closed {
            (self.seam + offset) % self.segments
        } else {
            offset
        }
    }
}
impl Iterator for StrokeRuns<'_> {
    type Item = (usize, usize, f64);
    fn next(&mut self) -> Option<Self::Item> {
        if self.consumed == self.segments {
            return None;
        }
        let first = self.vertex(self.consumed);
        let width_mm = self.width(first);
        self.consumed += 1;
        let mut last = self.vertex(self.consumed);
        while self.consumed < self.segments {
            let next = self.vertex(self.consumed + 1);
            if self.width(last) != width_mm
                || !straight(self.points[first], self.points[last], self.points[next])
            {
                break;
            }
            self.consumed += 1;
            last = next;
        }
        Some((first, last, width_mm))
    }
}
fn straight(a: [f64; 3], b: [f64; 3], c: [f64; 3]) -> bool {
    let u = [b[0] - a[0], b[1] - a[1]];
    let v = [c[0] - b[0], c[1] - b[1]];
    let p = u[0] * v[1];
    let q = u[1] * v[0];
    u[0] * v[0] + u[1] * v[1] > 0.0 && (p - q).abs() <= 8.0 * f64::EPSILON * (p.abs() + q.abs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supplied_contact_inventory_matches_linear_queries_and_optional_decline() {
        use spiling_contracts::manufacturing::{DepositionKind, WidthProfile};
        let make_path = |index: usize, top: f64| DepositionPath {
            material_domain: None,
            kind: DepositionKind::Perimeter,
            width: WidthProfile::PerEdge {
                widths_mm: vec![0.4, 0.8],
            },
            physical_z_mm: [top - 0.2, top],
            owner: None,
            points_mm: vec![
                [index as f64 * 3.0, -2.0, top],
                [index as f64 * 3.0, 0.0, top],
                [index as f64 * 3.0, 2.0, top],
            ],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        let cancel = AtomicBool::new(false);
        for malformed in [false, true] {
            let mut previous = (0..1024)
                .map(|index| make_path(index, if index % 2 == 0 { 0.2 } else { 0.4 }))
                .collect::<Vec<_>>();
            if malformed {
                previous[40].width = WidthProfile::PerEdge {
                    widths_mm: Vec::new(),
                };
            }
            let contacts = (0..16)
                .map(|index| make_path(index, 0.6))
                .collect::<Vec<_>>();
            for budget in [32, usize::MAX] {
                let mut lower = LowerStrokes::new(previous.iter(), contacts.iter());
                let mut scalar = AnchorWorkspace::default();
                let mut prepared = AnchorWorkspace::default();
                scalar.set_budget(budget);
                prepared.set_budget(budget);
                for floor in [0.2, 0.4] {
                    for with_contacts in [false, true] {
                        for offset in [-10.0, 0.0, 4.0, 10_000.0] {
                            let candidate = AnchorCandidate {
                                endpoints_mm: [[offset, -1.0, 0.8], [offset + 10.0, 1.0, 0.8]],
                                bead_width_mm: 0.6,
                            };
                            let fields = |gaps: &[super::super::anchors::AnchorGap]| {
                                gaps.iter()
                                    .map(|gap| {
                                        (gap.start, gap.end, gap.left, gap.right, gap.direct_ends)
                                    })
                                    .collect::<Vec<_>>()
                            };
                            let mut scalar_work = 0;
                            let mut prepared_work = 0;
                            let expected = scalar
                                .gaps(
                                    candidate,
                                    previous
                                        .iter()
                                        .filter(|path| path.physical_z_mm[1] == floor),
                                    contacts.iter().filter(|_| with_contacts),
                                    &mut scalar_work,
                                    &cancel,
                                )
                                .map(fields)
                                .map_err(|error| (error.code, error.message));
                            let actual = lower
                                .gaps_supplied_contacts(
                                    candidate,
                                    floor,
                                    with_contacts,
                                    &mut prepared,
                                    &mut prepared_work,
                                    &cancel,
                                )
                                .map(fields)
                                .map_err(|error| (error.code, error.message));
                            assert_eq!(actual, expected);
                            assert_eq!(prepared_work, scalar_work);
                        }
                    }
                }
                assert_eq!(lower.inventory.is_some(), budget == usize::MAX);
            }
        }
    }

    #[test]
    fn final_unanchored_extent_is_independent_of_the_first_construction_failure() {
        let recipe = crate::planner::tests::recipe(1.0);
        let path = |length| DepositionPath {
            material_domain: None,
            kind: DepositionKind::Perimeter,
            width: WidthProfile::Constant { width_mm: 0.6 },
            physical_z_mm: [0.4, 0.8],
            owner: Some(spiling_contracts::manufacturing::DepositionOwner::Wall),
            points_mm: vec![[0.0, 0.0, 0.8], [length, 0.0, 0.8]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        for lengths in [[1.0, 20.0], [20.0, 1.0]] {
            let paths = lengths.map(path);
            let admission = analyze(
                &paths,
                std::iter::empty(),
                std::iter::empty(),
                &recipe,
                &mut AnchorWorkspace::default(),
                &mut 0,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(admission.failure.unwrap().span, lengths[0]);
            assert_eq!(admission.worst_unanchored_mm, 20.0);
        }
    }

    #[test]
    fn sampled_closed_straight_strokes_cross_the_original_seam_without_mutation() {
        let points = [
            [21.0, 0.3, 8.4],
            [23.0, 0.3, 8.4],
            [30.7, 0.3, 8.4],
            [30.7, 9.7, 8.4],
            [11.3, 9.7, 8.4],
            [11.3, 0.3, 8.4],
            [20.0, 0.3, 8.4],
            [21.0, 0.3, 8.4],
        ];
        let path = DepositionPath {
            material_domain: None,
            kind: DepositionKind::Perimeter,
            owner: Some(spiling_contracts::manufacturing::DepositionOwner::Wall),
            width: WidthProfile::Constant { width_mm: 0.6 },
            physical_z_mm: [8.0, 8.4],
            points_mm: points.to_vec(),
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        let runs: Vec<_> = StrokeRuns::for_path(&path).unwrap().collect();
        assert_eq!(runs, [(2, 3, 0.6), (3, 4, 0.6), (4, 5, 0.6), (5, 2, 0.6)]);
        assert_eq!(points.first(), points.last());
        let anchors = [
            DepositionPath {
                material_domain: None,
                kind: spiling_contracts::manufacturing::DepositionKind::SolidFill,
                width: WidthProfile::Constant { width_mm: 0.6 },
                physical_z_mm: [7.6, 8.0],
                owner: None,
                points_mm: vec![[0.3, 0.3, 8.0], [19.7, 0.3, 8.0]],
                arcs: Vec::new(),
                exposed: false,
                connectors: Vec::new(),
                overhangs: Vec::new(),
                ams_slot: None,
            },
            DepositionPath {
                material_domain: None,
                kind: spiling_contracts::manufacturing::DepositionKind::SolidFill,
                width: WidthProfile::Constant { width_mm: 0.6 },
                physical_z_mm: [7.6, 8.0],
                owner: None,
                points_mm: vec![[23.3, 0.3, 8.0], [42.7, 0.3, 8.0]],
                arcs: Vec::new(),
                exposed: false,
                connectors: Vec::new(),
                overhangs: Vec::new(),
                ams_slot: None,
            },
        ];
        let mut query = AnchorWorkspace::default();
        let gaps = query
            .gaps(
                AnchorCandidate {
                    endpoints_mm: [points[5], points[2]],
                    bead_width_mm: 0.6,
                },
                anchors.iter(),
                std::iter::empty(),
                &mut 0,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(gaps.len(), 1);
        assert!(((gaps[0].end - gaps[0].start) * 19.4 - 3.0).abs() < 1e-12);
        assert!(gaps[0].direct_ends);
    }

    #[test]
    fn curved_strokes_are_not_flattened_by_native_sample_aggregation() {
        let points = [[0.0, 0.0, 0.4], [1.0, 0.001, 0.4], [2.0, 0.0, 0.4]];
        let path = DepositionPath {
            material_domain: None,
            kind: DepositionKind::Perimeter,
            owner: Some(spiling_contracts::manufacturing::DepositionOwner::Wall),
            width: WidthProfile::Constant { width_mm: 0.6 },
            physical_z_mm: [0.0, 0.4],
            points_mm: points.to_vec(),
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        assert_eq!(
            StrokeRuns::for_path(&path).unwrap().collect::<Vec<_>>(),
            [(0, 1, 0.6), (1, 2, 0.6)]
        );
    }

    #[test]
    fn gyroid_chords_accumulate_unanchored_length_and_never_become_straight_bridges() {
        let path = DepositionPath {
            material_domain: None,
            kind: DepositionKind::SparseFill,
            owner: Some(
                spiling_contracts::manufacturing::DepositionOwner::Regional { region_index: 0 },
            ),
            width: WidthProfile::Constant { width_mm: 0.45 },
            physical_z_mm: [0.2, 0.4],
            points_mm: (0..=100)
                .map(|i| {
                    let x = i as f64 * 0.1;
                    [x, 0.1 * x.sin(), 0.4]
                })
                .collect(),
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        let mut recipe = crate::planner::tests::recipe(0.15);
        recipe.sparse_infill = spiling_contracts::manufacturing::SparseInfillPolicy::Gyroid;
        let admission = analyze(
            &[path],
            std::iter::empty(),
            std::iter::empty(),
            &recipe,
            &mut AnchorWorkspace::default(),
            &mut 0,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(admission.bridges.is_empty());
        let failure = admission
            .failure
            .expect("unsupported curved road must be reported");
        assert!(
            failure.span > 10.0,
            "short chords hid the continuous unsupported span"
        );
        assert_eq!(
            failure.last - failure.first,
            1,
            "support demand must retain an actual chord, not flatten the curved road"
        );
    }

    #[test]
    fn a_stub_that_only_ties_its_allowance_is_not_supported() {
        // Lattice-aligned support often lands an end stub exactly on the
        // half-bead allowance; replay's outward length enclosure rejects the
        // tie, so the planner must too.
        let gap = AnchorGap {
            start: 0.5,
            end: 1.0,
            left: true,
            right: false,
            direct_ends: true,
        };
        let width = 0.45;
        let allowance = width * 0.5 + 2.0 * OFFSET_TOLERANCE_MM;
        assert!(matches!(
            gap_kind(&gap, allowance, width, 5.0),
            GapKind::Demand
        ));
        assert!(matches!(
            gap_kind(
                &gap,
                allowance - 2.0 * XYZ6_PROJECTION_SCREEN_MM,
                width,
                5.0
            ),
            GapKind::Supported
        ));
    }

    #[test]
    fn contact_spans_keep_the_same_limit_without_false_direct_bridge_role() {
        let classify = |start: f64, end: f64, span, direct_ends, width, limit| {
            gap_kind(
                &AnchorGap {
                    start,
                    end,
                    left: start > 1e-8,
                    right: end < 1.0 - 1e-8,
                    direct_ends,
                },
                span,
                width,
                limit,
            )
        };
        assert!(matches!(
            classify(0.23, 0.77, 5.4, false, 0.6, 6.0),
            GapKind::Contact
        ));
        assert!(matches!(
            classify(0.23, 0.77, 5.4, true, 0.6, 6.0),
            GapKind::Bridge
        ));
        assert!(matches!(
            classify(0.23, 0.77, 5.4, false, 0.6, 5.0),
            GapKind::Demand
        ));
        assert!(matches!(
            classify(0.0, 1.0, 0.001, false, 0.6, 6.0),
            GapKind::Demand
        ));
        assert!(matches!(
            classify(0.0, 0.1, 0.1, false, 0.6, 6.0),
            GapKind::Supported
        ));
    }

    #[test]
    fn endpoint_footprint_positive_area_certifies_bridge_without_dilating_interior_capsules() {
        use spiling_contracts::manufacturing::DepositionKind;
        let previous = [0.0, 2.0].map(|x| DepositionPath {
            material_domain: None,
            kind: DepositionKind::SparseFill,
            width: WidthProfile::Constant { width_mm: 0.5 },
            physical_z_mm: [0.0, 0.4],
            owner: None,
            points_mm: vec![[x, -2.0, 0.4], [x, 2.0, 0.4]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        });
        let path = DepositionPath {
            material_domain: None,
            kind: DepositionKind::TopSkin,
            width: WidthProfile::Constant { width_mm: 0.5 },
            physical_z_mm: [0.4, 0.8],
            owner: Some(
                spiling_contracts::manufacturing::DepositionOwner::MandatorySkin {
                    skin: spiling_contracts::manufacturing::ProcessSkinKind::TopSkin,
                },
            ),
            points_mm: vec![[0.4, 0.0, 0.8], [1.6, 0.0, 0.8]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        let cancel = AtomicBool::new(false);
        let mut query = AnchorWorkspace::default();
        let gaps = query
            .gaps(
                AnchorCandidate {
                    endpoints_mm: [path.points_mm[0], path.points_mm[1]],
                    bead_width_mm: 0.5,
                },
                previous.iter(),
                std::iter::empty(),
                &mut 0,
                &cancel,
            )
            .unwrap();
        assert_eq!(gaps.len(), 1);
        // Neither centerline enters an original half-width .25 anchor capsule.
        // Both actual endpoint disks overlap positively at distance .4 < .5.
        assert_eq!((gaps[0].start, gaps[0].end), (0.0, 1.0));
        assert!(gaps[0].left && gaps[0].right && gaps[0].direct_ends);
        let mut recipe = crate::planner::tests::recipe(1.0);
        recipe.bead_width_mm = 0.5;
        recipe.process.max_bridge_span_mm = 1.25;
        let admitted = analyze(
            std::slice::from_ref(&path),
            previous.iter(),
            std::iter::empty(),
            &recipe,
            &mut query,
            &mut 0,
            &cancel,
        )
        .unwrap();
        assert!(admitted.failure.is_none());
        assert_eq!(admitted.bridges, [0]);
        recipe.process.max_bridge_span_mm = 1.0;
        let refused = analyze(
            std::slice::from_ref(&path),
            previous.iter(),
            std::iter::empty(),
            &recipe,
            &mut query,
            &mut 0,
            &cancel,
        )
        .unwrap();
        assert!((refused.failure.unwrap().span - 1.2).abs() < 1e-12);
        assert!(refused.bridges.is_empty());
        recipe.process.max_bridge_span_mm = 1.25;
        let contact = analyze(
            std::slice::from_ref(&path),
            previous[..1].iter(),
            previous[1..].iter(),
            &recipe,
            &mut query,
            &mut 0,
            &cancel,
        )
        .unwrap();
        assert!(contact.failure.is_none());
        assert!(contact.bridges.is_empty());
        assert_eq!(path.kind, DepositionKind::TopSkin);
    }

    #[test]
    fn endpoint_footprint_tangency_and_absence_never_certify_unanchored_strokes() {
        use spiling_contracts::manufacturing::DepositionKind;
        let previous = [0.0, 2.0].map(|x| DepositionPath {
            material_domain: None,
            kind: DepositionKind::SparseFill,
            width: WidthProfile::Constant { width_mm: 0.5 },
            physical_z_mm: [0.0, 0.4],
            owner: None,
            points_mm: vec![[x, -2.0, 0.4], [x, 2.0, 0.4]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        });
        let cancel = AtomicBool::new(false);
        let mut query = AnchorWorkspace::default();
        let mut recipe = crate::planner::tests::recipe(1.0);
        recipe.bead_width_mm = 0.5;
        recipe.process.max_bridge_span_mm = 10.0;
        for (a, b) in [(0.5, 1.5), (0.51, 1.49)] {
            let path = DepositionPath {
                material_domain: None,
                kind: DepositionKind::TopSkin,
                width: WidthProfile::Constant { width_mm: 0.5 },
                physical_z_mm: [0.4, 0.8],
                owner: Some(
                    spiling_contracts::manufacturing::DepositionOwner::MandatorySkin {
                        skin: spiling_contracts::manufacturing::ProcessSkinKind::TopSkin,
                    },
                ),
                points_mm: vec![[a, 0.0, 0.8], [b, 0.0, 0.8]],
                arcs: Vec::new(),
                exposed: false,
                connectors: Vec::new(),
                overhangs: Vec::new(),
                ams_slot: None,
            };
            let gaps = query
                .gaps(
                    AnchorCandidate {
                        endpoints_mm: [path.points_mm[0], path.points_mm[1]],
                        bead_width_mm: 0.5,
                    },
                    previous.iter(),
                    std::iter::empty(),
                    &mut 0,
                    &cancel,
                )
                .unwrap();
            assert_eq!(gaps.len(), 1);
            assert_eq!((gaps[0].start, gaps[0].end), (0.0, 1.0));
            assert!(!gaps[0].left && !gaps[0].right && !gaps[0].direct_ends);
            let refused = analyze(
                std::slice::from_ref(&path),
                previous.iter(),
                std::iter::empty(),
                &recipe,
                &mut query,
                &mut 0,
                &cancel,
            )
            .unwrap();
            assert!(refused.failure.is_some());
            assert!(refused.bridges.is_empty());
        }
    }

    #[test]
    fn decimal_endpoint_tangency_is_no_anchor_whatever_its_binary_difference() {
        use spiling_contracts::manufacturing::DepositionKind;
        // 154.85 - 154.4 is 0.44999999999998863 in binary, but the emitted
        // decimals are exactly a bead apart: tangent, as replay decodes them.
        let previous = [DepositionPath {
            material_domain: None,
            kind: DepositionKind::Support,
            width: WidthProfile::Constant { width_mm: 0.45 },
            physical_z_mm: [0.0, 0.4],
            owner: None,
            points_mm: vec![[170.3, 154.3, 0.4], [170.3, 154.4, 0.4]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        }];
        let cancel = AtomicBool::new(false);
        let mut query = AnchorWorkspace::default();
        let gaps = query
            .gaps(
                AnchorCandidate {
                    endpoints_mm: [[170.3, 154.85, 0.8], [170.2, 154.85, 0.8]],
                    bead_width_mm: 0.45,
                },
                previous.iter(),
                std::iter::empty(),
                &mut 0,
                &cancel,
            )
            .unwrap();
        assert_eq!(gaps.len(), 1);
        assert!(!gaps[0].left && !gaps[0].right);
        // A hundredth closer overlaps positively.
        let gaps = query
            .gaps(
                AnchorCandidate {
                    endpoints_mm: [[170.3, 154.84, 0.8], [170.2, 154.84, 0.8]],
                    bead_width_mm: 0.45,
                },
                previous.iter(),
                std::iter::empty(),
                &mut 0,
                &cancel,
            )
            .unwrap();
        assert!(gaps[0].left && !gaps[0].right);
    }
}

#[cfg(test)]
mod dimension_tests {
    use super::*;

    #[test]
    fn admission_uses_actual_width_and_only_physically_adjacent_direct_strokes() {
        let cancel = AtomicBool::new(false);
        let mut recipe = crate::planner::tests::recipe(1.0);
        recipe.bead_width_mm = 0.8;
        let path = DepositionPath {
            material_domain: None,
            kind: DepositionKind::SparseFill,
            owner: Some(
                spiling_contracts::manufacturing::DepositionOwner::Regional { region_index: 0 },
            ),
            width: WidthProfile::Constant { width_mm: 0.2 },
            physical_z_mm: [0.4, 0.5],
            points_mm: vec![[0.0, 0.0, 0.5], [0.4, 0.0, 0.5]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        let mut lower = DepositionPath {
            material_domain: None,
            kind: DepositionKind::SparseFill,
            owner: Some(
                spiling_contracts::manufacturing::DepositionOwner::Regional { region_index: 0 },
            ),
            width: WidthProfile::Constant { width_mm: 0.2 },
            physical_z_mm: [0.3, 0.4],
            points_mm: vec![[0.0, -1.0, 0.4], [0.0, 1.0, 0.4]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        let mut anchors = AnchorWorkspace::default();
        let first = analyze(
            std::slice::from_ref(&path),
            std::iter::once(&lower),
            std::iter::empty(),
            &recipe,
            &mut anchors,
            &mut 0,
            &cancel,
        )
        .unwrap();
        assert!(
            first.failure.is_some(),
            "recipe width must not authorize a narrower stroke's overhang"
        );
        lower.width = WidthProfile::Constant { width_mm: 1.0 };
        let adjacent = analyze(
            std::slice::from_ref(&path),
            std::iter::once(&lower),
            std::iter::empty(),
            &recipe,
            &mut anchors,
            &mut 0,
            &cancel,
        )
        .unwrap();
        assert!(adjacent.failure.is_none());
        lower.physical_z_mm = [0.2, 0.3];
        lower.points_mm.iter_mut().for_each(|point| point[2] = 0.3);
        let separated = analyze(
            std::slice::from_ref(&path),
            std::iter::once(&lower),
            std::iter::empty(),
            &recipe,
            &mut anchors,
            &mut 0,
            &cancel,
        )
        .unwrap();
        assert!(
            separated.failure.is_some(),
            "a nonadjacent previous capsule is not a direct anchor"
        );
    }

    #[test]
    fn parallel_analyze_matches_serial_bit_for_bit() {
        let cancel = AtomicBool::new(false);
        let mut recipe = crate::planner::tests::recipe(0.2);
        recipe.process.max_bridge_span_mm = 4.0;
        recipe.sparse_infill = spiling_contracts::manufacturing::SparseInfillPolicy::Gyroid;
        // >= 64 lower edges so NominalAnchorPaths + EdgeGrid is admitted.
        let lower: Vec<DepositionPath> = (0..72)
            .map(|i| {
                let x = i as f64 * 2.0;
                DepositionPath {
                    material_domain: None,
                    kind: DepositionKind::Perimeter,
                    owner: None,
                    width: WidthProfile::Constant { width_mm: 0.4 },
                    physical_z_mm: [0.0, 0.2],
                    points_mm: vec![[x, -2.0, 0.2], [x, 10.0, 0.2]],
                    arcs: Vec::new(),
                    exposed: false,
                    connectors: Vec::new(),
                    overhangs: Vec::new(),
                    ams_slot: None,
                }
            })
            .collect();
        // 40 upper candidates exercising supported, bridge, demand, gyroid, and reuse.
        let upper: Vec<DepositionPath> = (0..40)
            .map(|i| {
                let (kind, pts) = match i % 5 {
                    // Fully anchored along x = 2*k
                    0 => {
                        let x = (i as f64) * 2.0;
                        (
                            DepositionKind::Perimeter,
                            vec![[x, 0.0, 0.4], [x, 4.0, 0.4]],
                        )
                    }
                    // Bridge spanning 2mm gap between lower ribs
                    1 => (
                        DepositionKind::SolidFill,
                        vec![[0.0, (i as f64) * 0.2, 0.4], [2.0, (i as f64) * 0.2, 0.4]],
                    ),
                    // Demand (span > max_bridge_span_mm off the right edge)
                    2 => (
                        DepositionKind::SolidFill,
                        vec![
                            [142.0, (i as f64) * 0.2, 0.4],
                            [150.0 + i as f64 * 0.1, (i as f64) * 0.2, 0.4],
                        ],
                    ),
                    // Curved Gyroid fill with unanchored run
                    3 => (
                        DepositionKind::SparseFill,
                        vec![
                            [142.0, (i as f64) * 0.2, 0.4],
                            [147.0, (i as f64) * 0.2, 0.4],
                            [152.0 + i as f64 * 0.1, (i as f64) * 0.2, 0.4],
                        ],
                    ),
                    // Reused bridge slot
                    _ => (
                        DepositionKind::SolidFill,
                        vec![[0.0, 1.0, 0.4], [2.0, 1.0, 0.4]],
                    ),
                };
                DepositionPath {
                    material_domain: None,
                    kind,
                    owner: None,
                    width: WidthProfile::Constant { width_mm: 0.4 },
                    physical_z_mm: [0.2, 0.4],
                    points_mm: pts,
                    arcs: Vec::new(),
                    exposed: false,
                    connectors: Vec::new(),
                    overhangs: Vec::new(),
                    ams_slot: None,
                }
            })
            .collect();

        let reuse_fn = |idx: usize, _path: &DepositionPath| -> Option<bool> {
            (idx % 5 == 4).then_some(idx.is_multiple_of(2))
        };

        let mut par_lower = LowerStrokes::new(lower.iter(), std::iter::empty());
        let mut par_anchors = AnchorWorkspace::default();
        let mut par_work = 0usize;
        let par = par_lower
            .analyze_reusing(
                &upper,
                &recipe,
                &mut par_anchors,
                &mut par_work,
                &cancel,
                reuse_fn,
            )
            .unwrap();

        // Force serial by checking one path at a time or via analyze_reusing on a
        // budget just below parallel threshold (actually compare against explicit
        // sequential single-path-reuse simulation).
        let mut ser_lower = LowerStrokes::new(lower.iter(), std::iter::empty());
        let mut ser_anchors = AnchorWorkspace::default();
        let mut ser_work = 0usize;
        let mut ser_bridges = Vec::new();
        let mut ser_unanchored = Vec::new();
        let mut ser_failure: Option<Failure> = None;
        let mut ser_worst = 0.0_f64;
        for (idx, path) in upper.iter().enumerate() {
            if let Some(b) = reuse_fn(idx, path) {
                if b {
                    ser_bridges.push(idx);
                }
                continue;
            }
            let one = ser_lower
                .analyze(
                    std::slice::from_ref(path),
                    &recipe,
                    &mut ser_anchors,
                    &mut ser_work,
                    &cancel,
                )
                .unwrap();
            if !one.bridges.is_empty() {
                ser_bridges.push(idx);
            }
            if !one.unanchored.is_empty() {
                ser_unanchored.push(idx);
            }
            let is_curved = path.kind == DepositionKind::SparseFill;
            if is_curved {
                if let Some(mut f) = one.failure
                    && ser_failure.as_ref().is_none_or(|old| f.span > old.span)
                {
                    f.path = idx;
                    ser_worst = ser_worst.max(f.span);
                    ser_failure = Some(f);
                }
            } else {
                ser_worst = ser_worst.max(one.worst_unanchored_mm);
                if ser_failure.is_none()
                    && let Some(mut f) = one.failure
                {
                    f.path = idx;
                    ser_failure = Some(f);
                }
            }
        }

        assert_eq!(par.bridges, ser_bridges);
        assert_eq!(par.unanchored, ser_unanchored);
        assert_eq!(par.worst_unanchored_mm.to_bits(), ser_worst.to_bits());
        assert_eq!(par_work, ser_work);
        match (par.failure, ser_failure) {
            (Some(a), Some(b)) => {
                assert_eq!(a.path, b.path);
                assert_eq!(a.first, b.first);
                assert_eq!(a.last, b.last);
                assert_eq!(a.start.to_bits(), b.start.to_bits());
                assert_eq!(a.end.to_bits(), b.end.to_bits());
                assert_eq!(a.span.to_bits(), b.span.to_bits());
            }
            (None, None) => {}
            _ => panic!("parallel and serial failure presence differed"),
        }
    }
}
