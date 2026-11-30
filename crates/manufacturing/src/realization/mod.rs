// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Pure normalized-path canonicalization and streamed process realization.
use crate::{check_cancel, error};
use spiling_contracts::manufacturing::program_coordinates::{
    project_xyz6_coordinate_mm, project_xyz6_point_mm,
};
use spiling_contracts::manufacturing::*;
use std::sync::atomic::AtomicBool;

mod connect;
mod lower;
mod schedule;
pub(crate) mod stage;

#[derive(Clone, Copy)]
pub(crate) enum Event {
    /// A scheduled layer begins (its index); dialects with layer markers
    /// write them here, others ignore it.
    Layer(u32),
    /// A declared mid-print pause or manual filament swap (index into
    /// `intent.recipe.layer_pauses`) right before this layer's first motion.
    LayerPause(usize),
    Fan(u8),
    /// Per-role or travel acceleration in integer mm/s² (`M204 S<val>`).
    Acceleration(u32),
    Travel([f64; 3], f64),
    Extrusion(f64, f64),             // stationary absolute E, speed
    WipeRetract([f64; 3], f64, f64), // wipe target XYZ, absolute E, speed
    Deposit([f64; 3], f64, f64),
    /// One planned arc run: target, commanded center, clockwise, absolute E
    /// and speed. Only for a printer that declares arc moves.
    Arc([f64; 3], [f64; 2], bool, f64, f64),
    Waste([f64; 3], f64, f64),
    Barrier,
    SelectTool(u8),
    ResetExtrusion,
    HotendTarget(u8, f64),
    HotendWait(u8, f64),
    /// Single-extruder nozzle/bed targets set without waiting (the
    /// first-layer to later-layer change).
    NozzleTarget(f64),
    BedTarget(f64),
    /// Single-nozzle Bambu AMS support frame on a non-switch layer <= last change.
    AmsTowerFrame {
        layer: u32,
        slot: u8,
        z_mm: f64,
        height_mm: f64,
    },
    /// Single-nozzle Bambu AMS mid-print filament change + flush + optional tower prime.
    AmsSwitch {
        from: u8,
        to: u8,
        layer: u32,
        z_mm: f64,
        height_mm: f64,
        absorbing_volume_mm3: f64,
    },
}
fn distance(a: [f64; 3], b: [f64; 3]) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1]).hypot(a[2] - b[2])
}

/// Optional wipe-while-retracting target along the last deposited segment.
fn wipe_target(
    prev_segment: Option<([f64; 3], [f64; 3])>,
    from: [f64; 3],
    wipe_distance_mm: f64,
    envelope: &spiling_contracts::geometry::AabbMm,
) -> Option<[f64; 3]> {
    if wipe_distance_mm <= 0.0 {
        return None;
    }
    let (p0, p1) = prev_segment?;
    if p1 != from || (p0[2] - p1[2]).abs() > 1e-9 {
        return None;
    }
    let seg_len = (p0[0] - p1[0]).hypot(p0[1] - p1[1]);
    if seg_len < 0.2 {
        return None;
    }
    let d = wipe_distance_mm.min(0.5 * seg_len);
    let t = d / seg_len;
    let wp = [
        p1[0] + (p0[0] - p1[0]) * t,
        p1[1] + (p0[1] - p1[1]) * t,
        p1[2],
    ];
    if (0..3).all(|a| wp[a] >= envelope.min[a] && wp[a] <= envelope.max[a]) {
        Some(wp)
    } else {
        None
    }
}

#[inline]
fn seg_strictly_crosses(a: [f64; 2], b: [f64; 2], p: [f64; 2], q: [f64; 2]) -> bool {
    if a[0].max(b[0]) < p[0].min(q[0])
        || p[0].max(q[0]) < a[0].min(b[0])
        || a[1].max(b[1]) < p[1].min(q[1])
        || p[1].max(q[1]) < a[1].min(b[1])
    {
        return false;
    }
    let orient = |u: [f64; 2], v: [f64; 2], w: [f64; 2]| {
        (v[0] - u[0]) * (w[1] - u[1]) - (v[1] - u[1]) * (w[0] - u[0])
    };
    let d1 = orient(p, q, a);
    let d2 = orient(p, q, b);
    let d3 = orient(a, b, p);
    let d4 = orient(a, b, q);
    if !(((d1 > 1e-9 && d2 < -1e-9) || (d1 < -1e-9 && d2 > 1e-9))
        && ((d3 > 1e-9 && d4 < -1e-9) || (d3 < -1e-9 && d4 > 1e-9)))
    {
        return false;
    }
    // Exclude endpoints within 1e-3 mm so departing/arriving at a wall doesn't count.
    let denom = d1 - d2;
    if denom.abs() < 1e-12 {
        return false;
    }
    let t = d1 / denom;
    let ix = a[0] + t * (b[0] - a[0]);
    let iy = a[1] + t * (b[1] - a[1]);
    (ix - a[0]).hypot(iy - a[1]) > 1e-3 && (ix - b[0]).hypot(iy - b[1]) > 1e-3
}

/// Optional interior travel waypoint avoiding exposed outer walls on the same layer.
fn avoid_crossing_waypoint(
    layer: &PrintLayer,
    from: [f64; 3],
    target: [f64; 3],
    envelope: &spiling_contracts::geometry::AabbMm,
) -> Option<[f64; 2]> {
    if (from[2] - target[2]).abs() > 1e-6 {
        return None;
    }
    let a = [from[0], from[1]];
    let b = [target[0], target[1]];
    let direct = (b[0] - a[0]).hypot(b[1] - a[1]);
    if direct < 2.0 {
        return None;
    }
    let crosses_exposed = |u: [f64; 2], v: [f64; 2]| {
        layer.paths.iter().any(|p| {
            p.owner == Some(DepositionOwner::Wall)
                && p.exposed
                && p.points_mm
                    .windows(2)
                    .any(|e| seg_strictly_crosses(u, v, [e[0][0], e[0][1]], [e[1][0], e[1][1]]))
        })
    };
    if !crosses_exposed(a, b) {
        return None;
    }
    let mid = [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1])];
    let mut best: Option<([f64; 2], f64)> = None;
    for path in &layer.paths {
        if path.owner != Some(DepositionOwner::Wall) || !path.exposed || path.points_mm.len() < 4 {
            continue;
        }
        let n = path.points_mm.len() - 1;
        let (mut cx, mut cy) = (0.0, 0.0);
        for p in &path.points_mm[..n] {
            cx += p[0];
            cy += p[1];
        }
        let c = [cx / n as f64, cy / n as f64];
        for cand in [
            c,
            [0.5 * (mid[0] + c[0]), 0.5 * (mid[1] + c[1])],
            [0.25 * mid[0] + 0.75 * c[0], 0.25 * mid[1] + 0.75 * c[1]],
        ] {
            if cand[0] < envelope.min[0]
                || cand[0] > envelope.max[0]
                || cand[1] < envelope.min[1]
                || cand[1] > envelope.max[1]
            {
                continue;
            }
            let len =
                (cand[0] - a[0]).hypot(cand[1] - a[1]) + (b[0] - cand[0]).hypot(b[1] - cand[1]);
            if len > 2.5 * direct || best.is_some_and(|(_, b_len)| len >= b_len) {
                continue;
            }
            if !crosses_exposed(a, cand) && !crosses_exposed(cand, b) {
                best = Some((cand, len));
            }
        }
    }
    best.map(|(wp, _)| wp)
}

/// Transient Bambu display data from the normalized order. It is not part of
/// the serialized plan or used by independent replay.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct BambuEstimate {
    pub starts_s: Vec<f64>,
    pub total_s: f64,
    pub filament_mm: f64,
    pub max_z_mm: f64,
    #[serde(default)]
    pub slot_filament_mm: Vec<f64>,
}

#[cfg(test)]
pub(crate) fn canonicalize(
    plan: &mut NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    canonicalize_with_tool_order(
        plan,
        intent,
        cancel,
        spiling_deposition_routing::ToolOrder::Free,
    )
}

#[cfg(test)]
pub(crate) fn canonicalize_with_tool_order(
    plan: &mut NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
    order: spiling_deposition_routing::ToolOrder,
) -> Result<(), ManufacturingError> {
    let hatch_keys = hatch_alternation_keys(&plan.layers);
    prepare_order(plan, intent, &hatch_keys, cancel, order).map(drop)
}

#[derive(serde::Serialize)]
pub(crate) struct StageWork {
    anchor: usize,
    routing: u64,
    arc_runs: usize,
    lowered_edges: usize,
}

pub(crate) struct StageOutput {
    pub(crate) estimate: Option<BambuEstimate>,
    work: StageWork,
}

/// Deposition order is stored in the normalized plan. The emitter receives
/// only the display estimates in addition to the plan, never a motion buffer.
pub(crate) fn prepare(
    plan: &mut NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    hatch_keys: &[u32],
    cancel: &AtomicBool,
) -> Result<StageOutput, ManufacturingError> {
    prepare_order(
        plan,
        intent,
        hatch_keys,
        cancel,
        spiling_deposition_routing::ToolOrder::Free,
    )
}

fn prepare_order(
    plan: &mut NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    hatch_keys: &[u32],
    cancel: &AtomicBool,
    order: spiling_deposition_routing::ToolOrder,
) -> Result<StageOutput, ManufacturingError> {
    let routed = match &intent.printer.workflow {
        JobWorkflow::FixedDualMarlin { job } => {
            crate::routing::validate_plan(plan, intent, job, cancel)?;
            Some(job)
        }
        _ => None,
    };
    let position = match &intent.printer.workflow {
        JobWorkflow::DiagnosticBodyOnly => None,
        JobWorkflow::CompleteMarlin { job } => Some(project_xyz6_point_mm(job.prime_end_mm)?),
        JobWorkflow::FixedDualMarlin { .. } => None,
    };
    let anchor = connect::connect_roads(plan, intent, routed.is_some(), hatch_keys, cancel)?;
    // Hidden walls, skins, bridges and interface are the structure class:
    // their lowering budget is the class tolerance less the section's own
    // profile tolerance (RFC 11). Exposed walls and top skin are the surface
    // class and keep every point.
    let lowered = lower::structure_roads(
        plan,
        intent,
        intent.recipe.road_tolerances.structure_mm - PROFILE_TOLERANCE_MM,
        cancel,
    )?;
    let (mut estimate, routing) = schedule::apply(plan, intent, routed, position, cancel, order)?;
    let arc_runs = lower_arcs(plan, intent, estimate.as_mut(), cancel)?;
    Ok(StageOutput {
        estimate,
        work: StageWork {
            anchor,
            routing,
            arc_runs,
            lowered_edges: lowered,
        },
    })
}

fn filament_area(diameter_mm: f64) -> f64 {
    std::f64::consts::PI * (diameter_mm * 0.5).powi(2)
}

fn bead_area(width: f64, height: f64, flow: f64) -> f64 {
    ((width - height) * height + std::f64::consts::PI * (height * 0.5).powi(2)) * flow
}

fn commanded_arc(
    points: &[[f64; 3]],
    run: &ArcRun,
) -> Result<([f64; 2], program_coordinates::CommandedArc), ManufacturingError> {
    let from = project_xyz6_point_mm(points[run.first as usize])?;
    let to = project_xyz6_point_mm(points[run.last as usize])?;
    let center = [
        project_xyz6_coordinate_mm(run.center_mm[0])?,
        project_xyz6_coordinate_mm(run.center_mm[1])?,
    ];
    Ok((
        center,
        program_coordinates::CommandedArc::new(from, to, center, run.clockwise)?,
    ))
}

pub(crate) fn arc_firmware(intent: &ManufacturingIntent) -> Option<ArcFirmware> {
    let capabilities = &intent.printer.capabilities;
    ArcFirmware::for_dialect(capabilities.output_dialect).filter(|_| {
        capabilities.arc_moves
            && !matches!(intent.printer.workflow, JobWorkflow::FixedDualMarlin { .. })
    })
}

/// Keep only the arc runs this printer will execute faithfully, after seams
/// have split them. A run its firmware would segment beyond the recorded
/// profile tolerance, or too short to name its direction safely, stays the
/// chords its points already are. The stored plan is exactly what the
/// emitter writes. Bambu also accounts for the retained projected arcs here.
fn lower_arcs(
    plan: &mut NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    mut estimate: Option<&mut BambuEstimate>,
    cancel: &AtomicBool,
) -> Result<usize, ManufacturingError> {
    let mut runs = 0;
    let firmware = arc_firmware(intent);
    for layer in &mut plan.layers {
        check_cancel(cancel)?;
        for path in &mut layer.paths {
            if path.arcs.is_empty() {
                continue;
            }
            runs += path.arcs.len();
            let Some(firmware) = firmware else {
                path.arcs.clear();
                continue;
            };
            let points = &path.points_mm;
            let overhangs = &path.overhangs;
            let band_at = |edge_idx: usize| -> u8 {
                if overhangs.is_empty() {
                    return 0;
                }
                let target = edge_idx as u32;
                overhangs
                    .iter()
                    .find(|r| r.first <= target && target < r.last)
                    .map_or(0, |r| r.band)
            };
            let scarf_prefix =
                if matches!(intent.printer.workflow, JobWorkflow::FixedDualMarlin { .. }) {
                    0
                } else {
                    scarf_prefix_edge_count(intent.recipe.scarf_seam, layer.index, path)
                };
            path.arcs.retain(|run| {
                let (first, last) = (run.first as usize, run.last as usize);
                if first < scarf_prefix {
                    return false;
                }
                let first_band = band_at(first);
                if (first + 1..last).any(|i| band_at(i) != first_band) {
                    return false;
                }
                let radius = run.radius_mm(points);
                let sweep: f64 = (first..last)
                    .map(|i| run.step_radians(points[i], points[i + 1]))
                    .sum();
                let (a, b) = (points[first], points[last]);
                // Segment counts are whole numbers: decide on the worst count
                // that output rounding of the ends and center could produce.
                let worst = [1.0 - 1e-5, 1.0 + 1e-5]
                    .into_iter()
                    .flat_map(|r| [1.0 - 1e-5, 1.0 + 1e-5].map(|t| (r, t)))
                    .map(|(r, t)| firmware.deviation_mm(radius * r, sweep * t))
                    .fold(0.0, f64::max);
                (a[0] - b[0]).hypot(a[1] - b[1]) >= MIN_ARC_CHORD_MM
                    && worst <= MAX_FIRMWARE_ARC_DEVIATION_MM
            });
            if let Some(estimate) = estimate.as_deref_mut()
                && !path.arcs.is_empty()
            {
                // The scheduler counted XYZ6 chords. Replace just the
                // chords covered by retained commanded arcs, after seams.
                let edges = path.checked_edges()?;
                let process = intent.process_for_path(path)?;
                let flow = speeds::flow_factor(&intent.recipe, &process, path.kind, layer.index);
                let bambu_ams = match &intent.printer.workflow {
                    JobWorkflow::CompleteMarlin { job } => job.bambu_ams(),
                    _ => None,
                };
                let slot = bambu_ams.map_or(0u8, |ams| ams.slot_for_path(path));
                let area = bambu_ams.map_or_else(
                    || filament_area(intent.recipe.filament_diameter_mm),
                    |ams| ams.slots[usize::from(slot)].filament_area_mm2(),
                );
                for run in &path.arcs {
                    check_cancel(cancel)?;
                    let (_, arc) = commanded_arc(points, run)?;
                    let first = run.first as usize;
                    let width = edges.edge(first).unwrap().width_mm;
                    let mut chord_length = 0.0;
                    for edge in edges.skip(first).take((run.last - run.first) as usize) {
                        chord_length += distance(
                            project_xyz6_point_mm(edge.points_mm[0])?,
                            project_xyz6_point_mm(edge.points_mm[1])?,
                        );
                    }
                    let delta = (arc.length_mm - chord_length)
                        * bead_area(width, path.height_mm(), flow)
                        / area;
                    estimate.filament_mm += delta;
                    if let Some(entry) = estimate.slot_filament_mm.get_mut(usize::from(slot)) {
                        *entry += delta;
                    }
                }
            }
        }
    }
    Ok(runs)
}

/// Streamed counts are u32 on the wire; their width is the only count limit.
fn count_event(counter: &mut u32) -> Result<(), ManufacturingError> {
    *counter = counter.checked_add(1).ok_or_else(|| {
        error(
            ManufacturingErrorCode::ResourceLimit,
            "realized event count exceeds its u32 representation",
        )
    })?;
    Ok(())
}

pub(crate) fn stream(
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
    mut position: Option<[f64; 3]>,
    mut extrusion: f64,
    mut emit: impl FnMut(Event) -> Result<(), ManufacturingError>,
) -> Result<(Option<[f64; 3]>, f64), ManufacturingError> {
    let recipe = &intent.recipe;
    let filament_area = filament_area(recipe.filament_diameter_mm);
    let routed = match &intent.printer.workflow {
        JobWorkflow::FixedDualMarlin { job } => Some(job),
        _ => None,
    };
    let bambu_ams = match &intent.printer.workflow {
        JobWorkflow::CompleteMarlin { job } => job.bambu_ams(),
        _ => None,
    };
    let last_ams_change =
        bambu_ams.and_then(|ams| crate::backend::ams::last_change_layer(plan, ams));
    let safe_z = routed
        .map(|job| crate::routing::safe_z(plan, job))
        .transpose()?;
    let router = routed.map(|job| job.router()).transpose()?;
    let mut active_tool = 0u8;
    let mut debt = [0.0f64; 2];
    let mut fan = None;
    let mut active_accel: Option<u32> = None;
    let mut prev_segment: Option<([f64; 3], [f64; 3])> = None;
    let mut travels = 0u32;
    let mut process_events = 0u32;
    // Later-layer temperature targets are set before the first path above
    // the first layer.
    let single_job = match &intent.printer.workflow {
        JobWorkflow::CompleteMarlin { job } => Some(job),
        _ => None,
    };
    let mut later_nozzle_done = false;
    let mut later_bed_done = false;
    let outer_sheen_cap = speeds::uniform_outer_wall_cap_mm_s(intent, plan)?;
    for layer in &plan.layers {
        check_cancel(cancel)?;
        emit(Event::Layer(layer.index))?;
        if let Some(pause_index) = intent
            .recipe
            .layer_pauses
            .iter()
            .position(|lp| lp.layer_index == layer.index)
        {
            emit(Event::LayerPause(pause_index))?;
        }
        if let Some(ams) = bambu_ams
            && ams.prime_tower.is_some()
            && last_ams_change.is_some_and(|lc| layer.index <= lc)
            && !crate::backend::ams::layer_has_switch(layer, ams, active_tool)
        {
            emit(Event::AmsTowerFrame {
                layer: layer.index,
                slot: active_tool,
                z_mm: layer.z_mm,
                height_mm: layer.z_mm - layer.lower_z_mm,
            })?;
            position = None;
            extrusion = 0.0;
            active_accel = None;
            prev_segment = None;
        }
        // The declared speed rule's cooling decision for this layer.
        let cooling = speeds::layer_cooling(intent, layer, layer.index)?;
        let order: &[u8] = if routed.is_some() {
            plan.routing_tool_orders
                .get(layer.index as usize)
                .ok_or_else(|| {
                    error(
                        ManufacturingErrorCode::InvalidSpecification,
                        "missing scheduled tool order",
                    )
                })?
        } else {
            &[0]
        };
        for &tool in order {
            if let Some(job) = routed {
                let [start, end] = crate::routing::waste_points(job, tool, layer.z_mm)?;
                let switched = active_tool != tool;
                if switched {
                    let old = &job.tools[usize::from(active_tool)];
                    emit(Event::Barrier)?;
                    let before = (extrusion * program_coordinates::PROGRAM_E_SCALE).round();
                    extrusion -= old.retract_filament_mm;
                    let after = (extrusion * program_coordinates::PROGRAM_E_SCALE).round();
                    debt[usize::from(active_tool)] +=
                        (before - after) / program_coordinates::PROGRAM_E_SCALE;
                    emit(Event::Extrusion(extrusion, old.retract_speed_mm_s))?;
                    let from = position.unwrap();
                    let lifted = [from[0], from[1], safe_z.unwrap()];
                    emit(Event::Travel(lifted, recipe.travel_speed_mm_s))?;
                    let incoming = job.tools[usize::from(tool)].offset_xy_mm;
                    // Stage the same carriage at the incoming waste lane
                    // while coordinates still name the outgoing hotend.
                    emit(Event::Travel(
                        [
                            start[0] + old.offset_xy_mm[0] - incoming[0],
                            start[1] + old.offset_xy_mm[1] - incoming[1],
                            safe_z.unwrap(),
                        ],
                        recipe.travel_speed_mm_s,
                    ))?;
                    emit(Event::Barrier)?;
                    emit(Event::HotendTarget(active_tool, old.standby_temperature_c))?;
                    emit(Event::SelectTool(tool))?;
                    emit(Event::ResetExtrusion)?;
                    extrusion = 0.0;
                } else {
                    let from = position.unwrap();
                    emit(Event::HotendWait(
                        tool,
                        job.tools[usize::from(tool)].nozzle_temperature_c,
                    ))?;
                    emit(Event::Travel(
                        [from[0], from[1], safe_z.unwrap()],
                        recipe.travel_speed_mm_s,
                    ))?;
                }
                active_tool = tool;
                let loaded = &job.tools[usize::from(tool)];
                if switched {
                    emit(Event::HotendWait(tool, loaded.nozzle_temperature_c))?;
                }
                let owed = debt[usize::from(tool)];
                if owed > 0.0 {
                    extrusion += owed;
                    emit(Event::Extrusion(extrusion, loaded.retract_speed_mm_s))?;
                    debt[usize::from(tool)] = 0.0;
                }
                if !switched {
                    emit(Event::Travel(
                        [start[0], start[1], safe_z.unwrap()],
                        recipe.travel_speed_mm_s,
                    ))?;
                }
                emit(Event::Travel(start, recipe.travel_speed_mm_s))?;
                let process = intent.process_for_tool(Some(tool))?;
                let height = layer.z_mm - layer.lower_z_mm;
                let flow = process.flow_multiplier
                    * if layer.index == 0 {
                        process.policy.first_layer_flow_factor
                    } else {
                        1.0
                    };
                let speed = process.speed_mm_s
                    * if layer.index == 0 {
                        process.policy.first_layer_speed_factor
                    } else {
                        1.0
                    };
                let length = distance(start, end);
                let area = ((loaded.waste_bead_width_mm - height) * height
                    + std::f64::consts::PI * (height * 0.5).powi(2))
                    * flow;
                let loaded_area =
                    std::f64::consts::PI * (loaded.filament_diameter_mm * 0.5).powi(2);
                extrusion += length * area / loaded_area;
                emit(Event::Waste(end, extrusion, speed))?;
                position = Some(end);
            }
            for (path_index, path) in layer.paths.iter().enumerate() {
                check_cancel(cancel)?;
                if let Some(job) = &router
                    && job.tool_for_path(path)? != tool
                {
                    continue;
                }
                if let Some(ams) = bambu_ams {
                    let needed = ams.slot_for_path(path);
                    if needed != active_tool {
                        let absorbing_volume_mm3 =
                            ams.absorbing_volume_mm3(layer, path_index, needed);
                        emit(Event::AmsSwitch {
                            from: active_tool,
                            to: needed,
                            layer: layer.index,
                            z_mm: layer.z_mm,
                            height_mm: layer.z_mm - layer.lower_z_mm,
                            absorbing_volume_mm3,
                        })?;
                        active_tool = needed;
                        fan = Some(0);
                        active_accel = None;
                        prev_segment = None;
                        position = None;
                        extrusion = 0.0;
                        if layer.index > 0 {
                            // Switch already settled M109 to later-layer target for `needed`.
                            later_nozzle_done = true;
                        }
                    }
                }
                if layer.index > 0
                    && let Some(job) = single_job
                {
                    if !later_nozzle_done {
                        later_nozzle_done = true;
                        let (nozzle_c, first_nozzle_c) = match bambu_ams {
                            Some(ams) => {
                                let s = &ams.slots[usize::from(active_tool)];
                                (s.nozzle_temperature_c, s.first_layer_nozzle_temperature_c)
                            }
                            None => (
                                job.nozzle_temperature_c,
                                job.first_layer_nozzle_temperature_c,
                            ),
                        };
                        if nozzle_c != first_nozzle_c {
                            emit(Event::NozzleTarget(nozzle_c))?;
                        }
                    }
                    if !later_bed_done {
                        later_bed_done = true;
                        if job.bed_temperature_c != job.first_layer_bed_temperature_c {
                            emit(Event::BedTarget(job.bed_temperature_c))?;
                        }
                    }
                }
                let process = intent.process_for_path(path)?;
                let scarf = if routed.is_some() {
                    None
                } else {
                    scarf_ramp_plan(recipe.scarf_seam, layer.index, path)
                };
                let target = if let Some(ref sr) = scarf {
                    let p0 = path.points_mm[0];
                    [
                        p0[0],
                        p0[1],
                        path.physical_z_mm[0] + sr.start_height_fraction * path.height_mm(),
                    ]
                } else {
                    path.points_mm[0]
                };
                let role = speeds::speed_role(recipe, layer, path.kind, path.owner);
                let pwm =
                    speeds::path_fan_pwm(process.policy, role, layer.index, cooling.fan_blend);
                if fan != Some(pwm) {
                    emit(Event::Fan(pwm))?;
                    fan = Some(pwm);
                }
                if routed.is_none()
                    && let Some(accels) = &recipe.role_accelerations
                {
                    let travel_accel = accels.travel_mm_s2.round() as u32;
                    if active_accel != Some(travel_accel) {
                        emit(Event::Acceleration(travel_accel))?;
                        active_accel = Some(travel_accel);
                    }
                }
                if let Some(safe) = safe_z {
                    let from = position.unwrap();
                    for point in [
                        [from[0], from[1], safe],
                        [target[0], target[1], safe],
                        target,
                    ] {
                        count_event(&mut travels)?;
                        emit(Event::Travel(point, recipe.travel_speed_mm_s))?;
                    }
                }
                let retract = match (position, &recipe.process.retraction) {
                    (
                        Some(from),
                        RetractionPolicy::Enabled {
                            minimum_travel_mm, ..
                        },
                    ) => distance(from, target) >= *minimum_travel_mm,
                    _ => false,
                };
                if routed.is_some() {
                    // The route above owns the lifted entry; body retraction is
                    // explicitly disabled and feeder debt belongs to selections.
                } else if !retract {
                    if recipe.process.avoid_crossing_walls
                        && let Some(from) = position
                        && let Some(wp) = avoid_crossing_waypoint(
                            layer,
                            from,
                            target,
                            &intent.printer.build_envelope,
                        )
                    {
                        count_event(&mut travels)?;
                        emit(Event::Travel(
                            [wp[0], wp[1], target[2]],
                            recipe.travel_speed_mm_s,
                        ))?;
                    }
                    count_event(&mut travels)?;
                    emit(Event::Travel(target, recipe.travel_speed_mm_s))?;
                } else {
                    let RetractionPolicy::Enabled {
                        distance_mm,
                        speed_mm_s,
                        z_hop_mm,
                        wipe_distance_mm,
                        z_hop_style,
                        ..
                    } = recipe.process.retraction
                    else {
                        unreachable!()
                    };
                    count_event(&mut process_events)?;
                    count_event(&mut process_events)?;
                    let from = position.unwrap();
                    let travel_start = if let Some(wp) = wipe_target(
                        prev_segment,
                        from,
                        wipe_distance_mm,
                        &intent.printer.build_envelope,
                    ) {
                        emit(Event::WipeRetract(wp, extrusion - distance_mm, speed_mm_s))?;
                        wp
                    } else {
                        emit(Event::Extrusion(extrusion - distance_mm, speed_mm_s))?;
                        from
                    };
                    let base_z = travel_start[2].max(target[2]);
                    let hop_z = base_z + z_hop_mm;
                    if z_hop_mm > 0.0
                        && (!hop_z.is_finite()
                            || project_xyz6_coordinate_mm(hop_z)?
                                <= project_xyz6_coordinate_mm(base_z)?)
                    {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "Z hop collapses at emitted precision",
                        ));
                    }
                    let corridor = if recipe.process.avoid_crossing_walls {
                        avoid_crossing_waypoint(
                            layer,
                            travel_start,
                            target,
                            &intent.printer.build_envelope,
                        )
                    } else {
                        None
                    };
                    let targets: [Option<[f64; 3]>; 4] = if z_hop_mm > 0.0 {
                        let lift = if z_hop_style == ZHopStyle::Sloped {
                            let aim = corridor.unwrap_or([target[0], target[1]]);
                            let d_xy = (aim[0] - travel_start[0]).hypot(aim[1] - travel_start[1]);
                            if d_xy > 0.5 {
                                let ramp = (2.0 * z_hop_mm).min(0.25 * d_xy);
                                [
                                    travel_start[0] + (aim[0] - travel_start[0]) * (ramp / d_xy),
                                    travel_start[1] + (aim[1] - travel_start[1]) * (ramp / d_xy),
                                    hop_z,
                                ]
                            } else {
                                [travel_start[0], travel_start[1], hop_z]
                            }
                        } else {
                            [travel_start[0], travel_start[1], hop_z]
                        };
                        [
                            Some(lift),
                            corridor.map(|wp| [wp[0], wp[1], hop_z]),
                            Some([target[0], target[1], hop_z]),
                            Some(target),
                        ]
                    } else {
                        [
                            corridor.map(|wp| [wp[0], wp[1], target[2]]),
                            Some(target),
                            None,
                            None,
                        ]
                    };
                    for p in targets.into_iter().flatten() {
                        count_event(&mut travels)?;
                        emit(Event::Travel(p, recipe.travel_speed_mm_s))?;
                    }
                    emit(Event::Extrusion(extrusion, speed_mm_s))?;
                }
                if routed.is_none()
                    && let Some(accels) = &recipe.role_accelerations
                {
                    let role_accel =
                        accels.for_role(role, path.exposed, layer.index).round() as u32;
                    if active_accel != Some(role_accel) {
                        emit(Event::Acceleration(role_accel))?;
                        active_accel = Some(role_accel);
                    }
                }
                // Role speed, overhang slowdown, then the flow ceiling per
                // edge width, then the layer's cooling scale ([`speeds`]).
                let base =
                    speeds::base_speed_mm_s(recipe, &process, role, path.exposed, layer.index)
                        .min(intent.printer.max_print_feed_mm_s);
                let flow = speeds::flow_factor(&intent.recipe, &process, path.kind, layer.index);
                let height = path.height_mm();
                let edge_speed = |width: f64, band: u8| {
                    let edge_base = if routed.is_some() {
                        base
                    } else {
                        speeds::overhang_edge_speed_mm_s(
                            base,
                            recipe.priority,
                            band,
                            recipe.process.minimum_print_speed_mm_s,
                        )
                    };
                    let (unslowed, _) = speeds::flow_limited_speed_mm_s(
                        edge_base,
                        width,
                        height,
                        flow,
                        process.max_volumetric_flow_mm3_s,
                        routed.is_some(),
                    );
                    let cooled =
                        cooling.speed_mm_s(unslowed, recipe.process.minimum_print_speed_mm_s);
                    speeds::apply_outer_sheen_cap(
                        cooled,
                        path.kind,
                        path.exposed,
                        layer.index,
                        outer_sheen_cap,
                    )
                };
                let mut runs = if intent.printer.capabilities.arc_moves && routed.is_none() {
                    path.arcs.as_slice()
                } else {
                    &[]
                }
                .iter()
                .peekable();
                let mut resume = 0usize;
                for (index, edge) in path.checked_edges()?.enumerate() {
                    check_cancel(cancel)?;
                    if index < resume {
                        continue;
                    }
                    let band = if routed.is_some() {
                        0
                    } else {
                        path.overhang_band(index)
                    };
                    let edge_pwm = speeds::edge_fan_pwm(
                        process.policy,
                        role,
                        layer.index,
                        cooling.fan_blend,
                        band,
                    );
                    if fan != Some(edge_pwm) {
                        emit(Event::Fan(edge_pwm))?;
                        fan = Some(edge_pwm);
                    }
                    if let Some(run) = runs.next_if(|run| run.first as usize == index) {
                        let last = run.last as usize;
                        let (center, arc) = commanded_arc(&path.points_mm, run)?;
                        let area = bead_area(edge.width_mm, height, flow);
                        let active_filament_area = bambu_ams.map_or(filament_area, |ams| {
                            ams.slots[usize::from(active_tool)].filament_area_mm2()
                        });
                        // The bead follows the commanded arc, so its length
                        // owns the extrusion.
                        extrusion += arc.length_mm * area / active_filament_area;
                        emit(Event::Arc(
                            path.points_mm[last],
                            center,
                            run.clockwise,
                            extrusion,
                            edge_speed(edge.width_mm, band),
                        ))?;
                        resume = last;
                        continue;
                    }
                    let (p0, p1, scarf_frac) = if let Some(ref sr) = scarf
                        && index < sr.prefix_edges
                    {
                        let z0 = path.physical_z_mm[0] + sr.vertex_height_fraction(index) * height;
                        let z1 = if index + 1 == sr.prefix_edges {
                            path.physical_z_mm[1]
                        } else {
                            path.physical_z_mm[0] + sr.vertex_height_fraction(index + 1) * height
                        };
                        (
                            [edge.points_mm[0][0], edge.points_mm[0][1], z0],
                            [edge.points_mm[1][0], edge.points_mm[1][1], z1],
                            sr.ramp_edge_fraction(index),
                        )
                    } else {
                        (edge.points_mm[0], edge.points_mm[1], 1.0)
                    };
                    let from = project_xyz6_point_mm(p0)?;
                    let to = project_xyz6_point_mm(p1)?;
                    let command_length = distance(from, to);
                    if !program_coordinates::meets_minimum_command(command_length) {
                        return Err(error(
                            ManufacturingErrorCode::UnsupportedGeometry,
                            format!(
                                "deposition edge is below the declared software minimum command length: layer={} kind={:?} source={:?} xyz6={from:?}->{to:?} length_mm={command_length:.17e} minimum_mm={:.17e}",
                                layer.index,
                                path.kind,
                                [p0, p1],
                                program_coordinates::MIN_DEPOSITION_COMMAND_MM,
                            ),
                        ));
                    }
                    let area = bead_area(edge.width_mm, height, flow * scarf_frac);
                    // Constant-section G1 deposits along the actual XYZ6 chord,
                    // not its unrounded source proposal. Otherwise a circular bead
                    // can become wholly sub-circular merely through XY rounding.
                    let filament_area = routed.map_or_else(
                        || {
                            bambu_ams.map_or(filament_area, |ams| {
                                ams.slots[usize::from(active_tool)].filament_area_mm2()
                            })
                        },
                        |job| {
                            std::f64::consts::PI
                                * (job.tools[usize::from(active_tool)].filament_diameter_mm * 0.5)
                                    .powi(2)
                        },
                    );
                    extrusion += command_length * area / filament_area;
                    emit(Event::Deposit(
                        p1,
                        extrusion,
                        edge_speed(edge.width_mm, band),
                    ))?;
                }
                if let Some(ref sr) = scarf {
                    let active_filament_area = bambu_ams.map_or(filament_area, |ams| {
                        ams.slots[usize::from(active_tool)].filament_area_mm2()
                    });
                    let edges = path.checked_edges()?;
                    for index in 0..sr.prefix_edges {
                        check_cancel(cancel)?;
                        let edge = edges.edge(index).unwrap();
                        let from = project_xyz6_point_mm(edge.points_mm[0])?;
                        let to = project_xyz6_point_mm(edge.points_mm[1])?;
                        let command_length = distance(from, to);
                        let tail_frac = 1.0 - sr.ramp_edge_fraction(index);
                        let area = bead_area(edge.width_mm, height, flow * tail_frac);
                        extrusion += command_length * area / active_filament_area;
                        emit(Event::Deposit(
                            edge.points_mm[1],
                            extrusion,
                            edge_speed(edge.width_mm, 0),
                        ))?;
                    }
                    let k = sr.prefix_edges;
                    prev_segment = Some((path.points_mm[k - 1], path.points_mm[k]));
                    position = Some(path.points_mm[k]);
                } else {
                    let plen = path.points_mm.len();
                    prev_segment =
                        (plen >= 2).then(|| (path.points_mm[plen - 2], path.points_mm[plen - 1]));
                    position = path.points_mm.last().copied();
                }
            }
        }
    }
    Ok((position, extrusion))
}
