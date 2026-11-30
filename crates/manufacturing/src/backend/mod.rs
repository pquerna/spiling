// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use crate::{check_cancel, error};
use spiling_chunks::{ChunkSource, ChunkWriter};
use spiling_contracts::manufacturing::program_coordinates::{
    self, PROGRAM_E_SCALE, PROGRAM_E_TICKS, PROGRAM_F_SCALE, project_xyz6_coordinate_mm,
    project_xyz6_point_mm,
};
use spiling_contracts::manufacturing::*;
use std::fmt::{self, Write};
use std::sync::atomic::AtomicBool;

pub(crate) mod ams;
mod bambu;
mod lifecycle;

#[cfg(test)]
pub(crate) fn emit(
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
) -> Result<ChunkSource, ManufacturingError> {
    check_cancel(cancel)?;
    // Fixture callers supply their own plan and intent. Admit the pair before
    // emission without rebuilding the fixture's authored motion order.
    plan.validate(intent)?;
    let execution = plan.execution_intent(intent)?;
    let intent = execution.as_ref();
    if let JobWorkflow::FixedDualMarlin { job } = &intent.printer.workflow {
        crate::routing::validate_plan(plan, intent, job, cancel)?;
    }
    let estimate = match &intent.printer.workflow {
        JobWorkflow::CompleteMarlin { job }
            if intent.printer.capabilities.output_dialect == OutputDialect::BambuLabGcode3mfV1 =>
        {
            Some(bambu::fixture_estimate(plan, intent, job, cancel)?)
        }
        _ => None,
    };
    emit_body(plan, intent, estimate.as_ref(), program_writer(), cancel)
}

/// Emit the explicit diagnostic, complete single-extruder or fixed-dual
/// workflow in the printer's dialect. Takes the validated construction;
/// independent replay is mandatory.
/// The writer a program is emitted into, at the manufacturing byte limit.
#[cfg(test)]
pub(crate) fn program_writer() -> ChunkWriter {
    ChunkWriter::new(program_writer_limit())
}

/// The raw byte limit every program writer enforces.
pub(crate) fn program_writer_limit() -> u64 {
    u64::from(MAX_MANUFACTURING_PROGRAM_BYTES)
}

/// Emit a prepared plan into a caller's writer, such as a tapped one that a
/// concurrent replay reads while the program is written.
pub(crate) fn emit_prepared_into(
    prepared: &crate::planner::PreparedPlan<'_>,
    writer: ChunkWriter,
    cancel: &AtomicBool,
) -> Result<ChunkSource, ManufacturingError> {
    check_cancel(cancel)?;
    let (plan, intent, estimate) = prepared.emission_inputs();
    let execution = plan.execution_intent(intent)?;
    emit_body(plan, execution.as_ref(), estimate, writer, cancel)
}

fn emit_body(
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    estimate: Option<&crate::realization::BambuEstimate>,
    writer: ChunkWriter,
    cancel: &AtomicBool,
) -> Result<ChunkSource, ManufacturingError> {
    let routed = match &intent.printer.workflow {
        JobWorkflow::FixedDualMarlin { job } => Some(job),
        _ => None,
    };
    let bambu_ams = match &intent.printer.workflow {
        JobWorkflow::CompleteMarlin { job } => {
            if let Some(ams) = job.bambu_ams() {
                ams::validate_ams_plan(plan, intent, job, ams, cancel)?;
                Some((job, ams))
            } else {
                None
            }
        }
        _ => None,
    };
    let mut tower_state = ams::TowerLayerState::default();
    let dialect = intent.printer.capabilities.output_dialect;
    // Bambu programs carry header, executable-block and layer markers.
    let bambu = match &intent.printer.workflow {
        JobWorkflow::CompleteMarlin { .. } if dialect == OutputDialect::BambuLabGcode3mfV1 => {
            let estimate = estimate.ok_or_else(|| {
                error(
                    ManufacturingErrorCode::InvalidSpecification,
                    "Bambu emission requires the construction estimate",
                )
            })?;
            Some(bambu::Survey::new(plan, intent, estimate))
        }
        _ => None,
    };
    let reservations = routed.map_or_else(
        || Ok(crate::routing::Reservations::default()),
        crate::routing::Reservations::new,
    )?;
    let recipe = &intent.recipe;
    let filament_area = std::f64::consts::PI * (recipe.filament_diameter_mm * 0.5).powi(2);
    let travel_feed = recipe.travel_speed_mm_s * 60.0;
    if !travel_feed.is_finite() || travel_feed < 0.000001 {
        return Err(error(
            ManufacturingErrorCode::InvalidSpecification,
            "backend feed or extrusion cannot be represented at declared precision",
        ));
    }
    let mut program = BoundedProgram {
        writer,
        pending: String::new(),
        max_line: dialect.max_line_bytes(),
        line: 0,
        long_line: false,
    };
    // Complete single-extruder dialects take relative E: every E word is the
    // move's exact E8 delta of the tracked absolute target.
    let relative = dialect.relative_extrusion();
    if let Some(survey) = &bambu {
        survey.header(&mut program).map_err(limit)?;
    }
    program
        .write_str(
            "; SOFTWARE VALIDATION ONLY - NOT MACHINE READY; PHYSICAL QUALIFICATION ABSENT\n",
        )
        .map_err(limit)?;
    if bambu.is_some() {
        program
            .write_str("; EXECUTABLE_BLOCK_START\n")
            .map_err(limit)?;
    }
    program
        .write_str(if relative {
            "G21\nG90\nM83\n"
        } else {
            "G21\nG90\nM82\n"
        })
        .map_err(limit)?;
    if routed.is_none() {
        program.write_str("G92 E0\n").map_err(limit)?;
    }
    if let Some(survey) = &bambu {
        survey.progress(0, &mut program).map_err(limit)?;
    }
    let mut extrusion = 0.0f64;
    let mut emitted_extrusion = 0.0f64;
    let mut position = None;
    let mut active_tool = 0u8;
    let mut built_top = intent.printer.build_envelope.min[2];
    let mut travels = 0u32;
    let mut process_events = 0u32;
    let mut deposits = 0u32;
    if let Some(job) = routed {
        program.write_str("M149 C\nM200 D0\nM220 S100\nM221 T0 S100\nM221 T1 S100\nM107\nM218 T0 X0.000 Y0.000 Z0.000\n").map_err(limit)?;
        let offset = job.tools[1].offset_xy_mm;
        if offset
            .iter()
            .any(|coordinate| project_xyz6_coordinate_mm(*coordinate).is_err())
            || project_xyz6_coordinate_mm(offset[0])? != offset[0]
            || project_xyz6_coordinate_mm(offset[1])? != offset[1]
        {
            return Err(error(
                ManufacturingErrorCode::InvalidSpecification,
                "hotend offsets must be exactly representable in the frozen XYZ6 dialect",
            ));
        }
        writeln!(program, "M218 T1 X{:.3} Y{:.3} Z0.000\nT0 S1\nG28\nM420 S0\nG92 E0\nM190 R{:.1}\nM104 T0 S{:.1}\nM104 T1 S{:.1}",
            offset[0], offset[1], job.bed_temperature_c, job.tools[0].standby_temperature_c, job.tools[1].standby_temperature_c).map_err(limit)?;
        let home = project_xyz6_point_mm(job.home_position_mm)?;
        crate::routing::check_motion(home, home, 0, built_top, intent, job, &reservations)?;
        position = Some(home);
    }
    // Highest emitted Z of a complete job: the park lifts above it.
    let mut top_z = f64::NEG_INFINITY;
    let mesh_area = lifecycle::first_layer_mesh_area(plan, &intent.printer);
    let bambu_area = lifecycle::first_layer_bambu_area(plan, &intent.printer);
    if let JobWorkflow::CompleteMarlin { job } = &intent.printer.workflow {
        for step in &job.lifecycle.start {
            match lifecycle::render(step, &intent.printer, job, mesh_area, bambu_area) {
                lifecycle::Emit::Lines(lines) => {
                    for line in lines {
                        writeln!(program, "{line}").map_err(limit)?;
                    }
                }
                lifecycle::Emit::Park => {
                    return Err(error(
                        ManufacturingErrorCode::InvalidSpecification,
                        "park in the start sequence",
                    ));
                }
                lifecycle::Emit::Prime => {
                    let start = project_xyz6_point_mm(job.prime_start_mm)?;
                    let end = project_xyz6_point_mm(job.prime_end_mm)?;
                    writable_position(start, intent)?;
                    writable_position(end, intent)?;
                    if start == end {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "priming collapses at coordinate precision",
                        ));
                    }
                    writeln!(
                        program,
                        "G0 X{:.3} Y{:.3} Z{:.3} F{:.1}",
                        start[0], start[1], start[2], travel_feed
                    )
                    .map_err(limit)?;
                    extrusion = job.prime_filament_length_mm;
                    emitted_extrusion = (extrusion * PROGRAM_E_SCALE).round() / PROGRAM_E_SCALE;
                    if emitted_extrusion <= 0.0 {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "priming extrusion collapses",
                        ));
                    }
                    writeln!(
                        program,
                        "G1 X{:.3} Y{:.3} Z{:.3} E{} F{:.1}",
                        end[0],
                        end[1],
                        end[2],
                        e_word(extrusion, emitted_extrusion, 0.0, relative),
                        job.prime_speed_mm_s * 60.0
                    )
                    .map_err(limit)?;
                    position = Some(end);
                    top_z = start[2].max(end[2]);
                }
            }
        }
    }
    let (last, last_extrusion) = crate::realization::stream(
        plan,
        intent,
        cancel,
        position,
        extrusion,
        |event| {
            use crate::realization::Event;
            match event {
                Event::Layer(index) => {
                    if let Some(survey) = &bambu {
                        survey.layer(index, &mut program).map_err(limit)?;
                    }
                }
                Event::LayerPause(pause_index) => {
                    let pause = &intent.recipe.layer_pauses[pause_index];
                    if let Some(msg) = &pause.message {
                        writeln!(program, "M117 {msg}").map_err(limit)?;
                    }
                    let gcode = dialect.layer_pause_gcode(pause.kind).ok_or_else(|| {
                        error(
                            ManufacturingErrorCode::UnsupportedCapability,
                            "output dialect does not support declared layer pauses",
                        )
                    })?;
                    writeln!(program, "{gcode}").map_err(limit)?;
                }
                Event::Barrier => program.write_str("M400\n").map_err(limit)?,
                Event::HotendTarget(tool, temperature) => {
                    writeln!(program, "M104 T{tool} S{temperature:.1}").map_err(limit)?
                }
                Event::HotendWait(tool, temperature) => {
                    writeln!(program, "M109 T{tool} R{temperature:.1}").map_err(limit)?
                }
                // Single-extruder later-layer targets, integral Celsius.
                Event::NozzleTarget(temperature) => {
                    writeln!(program, "M104 S{temperature:.0}").map_err(limit)?
                }
                Event::BedTarget(temperature) => {
                    writeln!(program, "M140 S{temperature:.0}").map_err(limit)?
                }
                Event::AmsTowerFrame {
                    layer,
                    slot,
                    z_mm,
                    height_mm,
                } => {
                    let (_, ams) = bambu_ams.ok_or_else(|| {
                        error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "AMS prime tower outside Bambu AMS workflow",
                        )
                    })?;
                    ams::emit_tower_frame(
                        &mut program,
                        intent,
                        ams,
                        slot,
                        layer,
                        z_mm,
                        height_mm,
                        travel_feed,
                        &mut tower_state,
                    )?;
                    position = None;
                    emitted_extrusion = 0.0;
                    top_z = top_z.max(z_mm);
                }
                Event::AmsSwitch {
                    from,
                    to,
                    layer,
                    z_mm,
                    height_mm,
                    absorbing_volume_mm3,
                } => {
                    let (job, ams) = bambu_ams.ok_or_else(|| {
                        error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "AMS filament change outside Bambu AMS workflow",
                        )
                    })?;
                    ams::emit_switch(
                        &mut program,
                        intent,
                        job,
                        ams,
                        from,
                        to,
                        layer,
                        z_mm,
                        height_mm,
                        absorbing_volume_mm3,
                        travel_feed,
                        &mut tower_state,
                    )?;
                    active_tool = to;
                    position = None;
                    emitted_extrusion = 0.0;
                    top_z = top_z.max(z_mm);
                }
                Event::ResetExtrusion => {
                    program.write_str("G92 E0\n").map_err(limit)?;
                    emitted_extrusion = 0.0;
                }
                Event::SelectTool(tool) => {
                    let job = routed.ok_or_else(|| {
                        error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "tool selection outside routed workflow",
                        )
                    })?;
                    let from = position.unwrap();
                    let old = job.tools[usize::from(active_tool)].offset_xy_mm;
                    let new = job.tools[usize::from(tool)].offset_xy_mm;
                    let shifted = [
                        from[0] + new[0] - old[0],
                        from[1] + new[1] - old[1],
                        from[2],
                    ];
                    crate::routing::check_motion(
                        shifted,
                        shifted,
                        tool,
                        built_top,
                        intent,
                        job,
                        &reservations,
                    )?;
                    writeln!(program, "T{tool} S1").map_err(limit)?;
                    position = Some(shifted);
                    active_tool = tool;
                }
                Event::Fan(pwm) => writeln!(program, "M106 S{pwm}").map_err(limit)?,
                Event::Acceleration(accel) => writeln!(program, "M204 S{accel}").map_err(limit)?,
                Event::Extrusion(e, speed) => {
                    count_event(&mut process_events)?;
                    let rounded = (e * PROGRAM_E_SCALE).round() / PROGRAM_E_SCALE;
                    let feed = (speed * 60.0 * PROGRAM_F_SCALE).round() / PROGRAM_F_SCALE;
                    if !feed.is_finite()
                        || feed <= 0.0
                        || feed / 60.0 > intent.printer.max_travel_feed_mm_s
                    {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "actual stationary extrusion feed exceeds printer limit",
                        ));
                    }
                    if position.is_none() || !rounded.is_finite() || rounded == emitted_extrusion {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "stationary extrusion collapses or lacks known position",
                        ));
                    }
                    let e = if routed.is_some() { rounded } else { e };
                    writeln!(
                        program,
                        "G1 E{} F{}",
                        e_word(e, rounded, emitted_extrusion, relative),
                        Fixed::<1>(feed)
                    )
                    .map_err(limit)?;
                    emitted_extrusion = rounded;
                }
                Event::WipeRetract(target, e, speed) => {
                    count_event(&mut process_events)?;
                    let to = project_xyz6_point_mm(target)?;
                    writable_position(to, intent)?;
                    let rounded = (e * PROGRAM_E_SCALE).round() / PROGRAM_E_SCALE;
                    let feed = (speed * 60.0 * PROGRAM_F_SCALE).round() / PROGRAM_F_SCALE;
                    if !feed.is_finite()
                        || feed <= 0.0
                        || feed / 60.0 > intent.printer.max_travel_feed_mm_s
                    {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "actual wipe-retract feed exceeds printer limit",
                        ));
                    }
                    if position.is_none() || !rounded.is_finite() || rounded >= emitted_extrusion {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "wipe-retract collapses or lacks known position",
                        ));
                    }
                    writeln!(
                        program,
                        "G1 X{} Y{} Z{} E{} F{}",
                        Fixed::<3>(to[0]),
                        Fixed::<3>(to[1]),
                        Fixed::<3>(to[2]),
                        e_word(e, rounded, emitted_extrusion, relative),
                        Fixed::<1>(feed)
                    )
                    .map_err(limit)?;
                    position = Some(to);
                    emitted_extrusion = rounded;
                }
                Event::Arc(target, center, clockwise, e, speed) => {
                    // Arcs come only from a printer declaring arc moves and
                    // never from routed jobs (rejected by validation).
                    let from = position.ok_or_else(|| {
                        error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "deposition before positioning",
                        )
                    })?;
                    let to = project_xyz6_point_mm(target)?;
                    writable_position(to, intent)?;
                    let arc = program_coordinates::CommandedArc::new(from, to, center, clockwise)?;
                    let [lo, hi] = arc.xy_bounds();
                    writable_position([lo[0], lo[1], to[2]], intent)?;
                    writable_position([hi[0], hi[1], to[2]], intent)?;
                    count_event(&mut deposits)?;
                    built_top = built_top.max(to[2]);
                    let feed = (speed * 60.0 * PROGRAM_F_SCALE).round() / PROGRAM_F_SCALE;
                    if !feed.is_finite()
                        || feed <= 0.0
                        || feed / 60.0 > intent.printer.max_print_feed_mm_s
                    {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "actual emitted feed exceeds printer limit or precision",
                        ));
                    }
                    let rounded = (e * PROGRAM_E_SCALE).round() / PROGRAM_E_SCALE;
                    let delta = rounded - emitted_extrusion;
                    if !rounded.is_finite()
                        || arc.length_mm < program_coordinates::MIN_DEPOSITION_COMMAND_MM
                        || delta <= 0.0
                    {
                        return Err(error(
                            ManufacturingErrorCode::UnsupportedGeometry,
                            "arc deposition collapses at serialized precision",
                        ));
                    }
                    let active_filament_area = bambu_ams.map_or(filament_area, |(_, ams)| {
                        ams.slots[usize::from(active_tool)].filament_area_mm2()
                    });
                    let flow_limit = intent.process_for_tool(None)?.max_volumetric_flow_mm3_s;
                    let flow = delta * active_filament_area * feed / 60.0 / arc.length_mm;
                    let rounding_slack = emitted_flow_slack(
                        flow_limit,
                        active_filament_area,
                        speed,
                        feed,
                        arc.length_mm,
                    );
                    if !flow.is_finite() || flow > flow_limit + rounding_slack {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "actual decoded deposition flow exceeds printer limit",
                        ));
                    }
                    writeln!(
                        program,
                        "{} X{} Y{} Z{} I{} J{} E{} F{}",
                        if clockwise { "G2" } else { "G3" },
                        Fixed::<3>(to[0]),
                        Fixed::<3>(to[1]),
                        Fixed::<3>(to[2]),
                        Fixed::<3>(center[0] - from[0]),
                        Fixed::<3>(center[1] - from[1]),
                        e_word(e, rounded, emitted_extrusion, relative),
                        Fixed::<1>(feed),
                    )
                    .map_err(limit)?;
                    emitted_extrusion = rounded;
                    position = Some(to);
                    top_z = top_z.max(to[2]);
                }
                Event::Travel(target, speed)
                | Event::Deposit(target, _, speed)
                | Event::Waste(target, _, speed) => {
                    let to = project_xyz6_point_mm(target)?;
                    writable_position(to, intent)?;
                    if matches!(event, Event::Deposit(..) | Event::Waste(..)) {
                        count_event(&mut deposits)?;
                        built_top = built_top.max(to[2]);
                    } else {
                        count_event(&mut travels)?;
                    }
                    if let Some(job) = routed {
                        crate::routing::check_motion(
                            position.unwrap(),
                            to,
                            active_tool,
                            built_top,
                            intent,
                            job,
                            &reservations,
                        )?;
                    }
                    let feed = (speed * 60.0 * PROGRAM_F_SCALE).round() / PROGRAM_F_SCALE;
                    let feed_limit = if matches!(event, Event::Travel(..)) {
                        intent.printer.max_travel_feed_mm_s
                    } else {
                        intent.printer.max_print_feed_mm_s
                    };
                    if !feed.is_finite() || feed <= 0.0 || feed / 60.0 > feed_limit {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "actual emitted feed exceeds printer limit or precision",
                        ));
                    }
                    if let Event::Deposit(_, e, _) | Event::Waste(_, e, _) = event {
                        let from = position.ok_or_else(|| {
                            error(
                                ManufacturingErrorCode::InvalidSpecification,
                                "deposition before positioning",
                            )
                        })?;
                        let length = (to[0] - from[0])
                            .hypot(to[1] - from[1])
                            .hypot(to[2] - from[2]);
                        let rounded = (e * PROGRAM_E_SCALE).round() / PROGRAM_E_SCALE;
                        let delta = rounded - emitted_extrusion;
                        if !rounded.is_finite() || length <= 0.0 || delta <= 0.0 {
                            return Err(error(
                                ManufacturingErrorCode::UnsupportedGeometry,
                                format!(
                                    "deposition collapses at serialized precision: from={from:?}, target={target:?}, rounded={to:?}, filament_delta={delta:.12}, filament={e:.12}"
                                ),
                            ));
                        }
                        let filament_area = routed.map_or_else(
                            || {
                                bambu_ams.map_or(filament_area, |(_, ams)| {
                                    ams.slots[usize::from(active_tool)].filament_area_mm2()
                                })
                            },
                            |job| {
                                std::f64::consts::PI
                                    * (job.tools[usize::from(active_tool)].filament_diameter_mm
                                        * 0.5)
                                        .powi(2)
                            },
                        );
                        if let (Some(job), Event::Waste(..)) = (routed, event)
                            && delta * filament_area
                                < job.tools[usize::from(active_tool)].minimum_reprime_volume_mm3
                        {
                            return Err(error(
                                ManufacturingErrorCode::InvalidSpecification,
                                "actual E8 waste volume is below declared reprime minimum",
                            ));
                        }
                        let flow_limit = intent
                            .process_for_tool(routed.map(|_| active_tool))?
                            .max_volumetric_flow_mm3_s;
                        let flow = delta * filament_area * feed / 60.0 / length;
                        let rounding_slack =
                            emitted_flow_slack(flow_limit, filament_area, speed, feed, length);
                        if !flow.is_finite() || flow > flow_limit + rounding_slack {
                            return Err(error(
                                ManufacturingErrorCode::InvalidSpecification,
                                "actual decoded deposition flow exceeds printer limit",
                            ));
                        }
                        let e = if routed.is_some() { rounded } else { e };
                        writeln!(
                            program,
                            "G1 X{} Y{} Z{} E{} F{}",
                            Fixed::<3>(to[0]),
                            Fixed::<3>(to[1]),
                            Fixed::<3>(to[2]),
                            e_word(e, rounded, emitted_extrusion, relative),
                            Fixed::<1>(feed)
                        )
                        .map_err(limit)?;
                        emitted_extrusion = rounded;
                    } else {
                        writeln!(
                            program,
                            "G0 X{} Y{} Z{} F{}",
                            Fixed::<3>(to[0]),
                            Fixed::<3>(to[1]),
                            Fixed::<3>(to[2]),
                            Fixed::<1>(feed)
                        )
                        .map_err(limit)?;
                    }
                    position = Some(to);
                    top_z = top_z.max(to[2]);
                }
            }
            Ok(())
        },
    )?;
    if let JobWorkflow::CompleteMarlin { job } = &intent.printer.workflow {
        let mut last = last.ok_or_else(|| {
            error(
                ManufacturingErrorCode::InvalidSpecification,
                "park without a known position",
            )
        })?;
        for step in &job.lifecycle.end {
            match lifecycle::render(step, &intent.printer, job, mesh_area, bambu_area) {
                lifecycle::Emit::Lines(lines) => {
                    for line in lines {
                        writeln!(program, "{line}").map_err(limit)?;
                    }
                }
                lifecycle::Emit::Prime => {
                    return Err(error(
                        ManufacturingErrorCode::InvalidSpecification,
                        "prime in the end sequence",
                    ));
                }
                lifecycle::Emit::Park => {
                    // Lift above everything emitted, never to a fixed height.
                    let height = (top_z.max(last[2]) + job.park_clearance_mm)
                        .min(intent.printer.build_envelope.max[2]);
                    let lift = project_xyz6_point_mm([last[0], last[1], height])?;
                    let park =
                        project_xyz6_point_mm([job.park_xy_mm[0], job.park_xy_mm[1], height])?;
                    writable_position(lift, intent)?;
                    writable_position(park, intent)?;
                    if lift[2] <= project_xyz6_coordinate_mm(last[2])? || lift[2] <= top_z {
                        return Err(error(
                            ManufacturingErrorCode::InvalidSpecification,
                            "park clearance above the highest emitted Z collapses within the envelope",
                        ));
                    }
                    for target in [lift, park] {
                        writeln!(
                            program,
                            "G0 X{:.3} Y{:.3} Z{:.3} F{:.1}",
                            target[0], target[1], target[2], travel_feed
                        )
                        .map_err(limit)?;
                    }
                    last = park;
                }
            }
        }
    }
    if let Some(job) = routed {
        let last = position.unwrap();
        let tool = &job.tools[usize::from(active_tool)];
        let retract = last_extrusion - tool.retract_filament_mm;
        let rounded = (retract * PROGRAM_E_SCALE).round() / PROGRAM_E_SCALE;
        if !rounded.is_finite() || rounded >= emitted_extrusion {
            return Err(error(
                ManufacturingErrorCode::InvalidSpecification,
                "final feeder retract collapses at E8 precision",
            ));
        }
        let park = project_xyz6_point_mm(job.park_position_mm)?;
        let lift = [last[0], last[1], park[2]];
        let retract_feed =
            (tool.retract_speed_mm_s * 60.0 * PROGRAM_F_SCALE).round() / PROGRAM_F_SCALE;
        if !retract_feed.is_finite()
            || retract_feed <= 0.0
            || retract_feed / 60.0 > intent.printer.max_travel_feed_mm_s
        {
            return Err(error(
                ManufacturingErrorCode::InvalidSpecification,
                "final feeder retract feed exceeds actual command envelope",
            ));
        }
        crate::routing::check_motion(
            last,
            lift,
            active_tool,
            built_top,
            intent,
            job,
            &reservations,
        )?;
        crate::routing::check_motion(
            lift,
            park,
            active_tool,
            built_top,
            intent,
            job,
            &reservations,
        )?;
        for _ in 0..2 {
            count_event(&mut travels)?;
        }
        count_event(&mut process_events)?;
        writeln!(program, "M400\nG1 E{rounded:.6} F{:.1}\nG0 X{:.3} Y{:.3} Z{:.3} F{travel_feed:.1}\nG0 X{:.3} Y{:.3} Z{:.3} F{travel_feed:.1}\nM400\nM104 T0 S0\nM104 T1 S0\nM140 S0\nM107\nM84",
            retract_feed, lift[0], lift[1], lift[2], park[0], park[1], park[2]).map_err(limit)?;
    }
    if let Some(survey) = &bambu {
        survey.progress(usize::MAX, &mut program).map_err(limit)?;
        program
            .write_str("; EXECUTABLE_BLOCK_END\n")
            .map_err(limit)?;
    }
    check_cancel(cancel)?;
    if program.long_line {
        return Err(error(
            ManufacturingErrorCode::UnsupportedCapability,
            "a command line exceeds the firmware's command buffer (Marlin/Prusa MAX_CMD_SIZE, 95 bytes)",
        ));
    }
    program.flush().map_err(limit)?;
    program.writer.finish().map_err(|_| {
        error(
            ManufacturingErrorCode::ResourceLimit,
            "emitted program byte limit exceeded",
        )
    })
}
/// The E word of an extruding command. Absolute dialects write the target;
/// relative dialects write the exact E8 delta between the rounded target and
/// the previously emitted rounded position, so the firmware's running sum of
/// deltas equals the absolute E8 lattice position without float drift.
fn e_word(target: f64, rounded: f64, emitted: f64, relative: bool) -> ExtrusionWord {
    if !relative {
        return ExtrusionWord::Absolute(target);
    }
    let units =
        (rounded * PROGRAM_E_SCALE).round() as i64 - (emitted * PROGRAM_E_SCALE).round() as i64;
    ExtrusionWord::Relative(units)
}

enum ExtrusionWord {
    Absolute(f64),
    Relative(i64),
}

impl fmt::Display for ExtrusionWord {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Absolute(target) => Fixed::<6>(target).fmt(out),
            Self::Relative(units) => {
                let sign = if units < 0 { "-" } else { "" };
                let magnitude = units.unsigned_abs();
                write!(
                    out,
                    "{sign}{}.{:06}",
                    magnitude / PROGRAM_E_TICKS,
                    magnitude % PROGRAM_E_TICKS
                )
            }
        }
    }
}
/// Flow a command may exceed its limit by through the emitted words' own
/// rounding alone: half an F step relative to the feed, two coordinate steps
/// of length, and one E step of filament.
fn emitted_flow_slack(
    flow_limit: f64,
    filament_area: f64,
    speed: f64,
    feed: f64,
    length: f64,
) -> f64 {
    let relative = 0.5 / PROGRAM_F_SCALE / feed.max(f64::MIN_POSITIVE)
        + 2.0 * std::f64::consts::SQRT_2 * program_coordinates::XYZ6_QUANTUM_MM / length;
    flow_limit * relative + filament_area * speed / PROGRAM_E_SCALE / length
}

fn writable_position(
    point: [f64; 3],
    intent: &ManufacturingIntent,
) -> Result<(), ManufacturingError> {
    let b = intent.printer.build_envelope;
    if (0..3).any(|a| !point[a].is_finite() || point[a] < b.min[a] || point[a] > b.max[a]) {
        return Err(error(
            ManufacturingErrorCode::InvalidSpecification,
            "rounded emitted coordinate exceeds build envelope",
        ));
    }
    Ok(())
}
/// Program text compressed frame by frame as it is emitted, refusing output
/// beyond the program byte limit and recording any line longer than the
/// dialect's firmware command buffer.
struct BoundedProgram {
    writer: ChunkWriter,
    /// Lines not yet handed to `writer`, which takes whole buffers rather
    /// than each formatted fragment.
    pending: String,
    max_line: Option<usize>,
    line: usize,
    long_line: bool,
}
impl Write for BoundedProgram {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if let Some(max) = self.max_line {
            for byte in s.bytes() {
                if byte == b'\n' {
                    self.line = 0;
                } else {
                    self.line += 1;
                    self.long_line |= self.line > max;
                }
            }
        }
        if self.pending.capacity() == 0 {
            self.pending
                .try_reserve_exact(PENDING_PROGRAM_BYTES)
                .map_err(|_| fmt::Error)?;
        }
        self.pending.push_str(s);
        if self.pending.len() >= PENDING_PROGRAM_BYTES {
            self.flush()?;
        }
        Ok(())
    }
}
const PENDING_PROGRAM_BYTES: usize = 64 * 1024;
impl BoundedProgram {
    fn flush(&mut self) -> fmt::Result {
        let result = std::io::Write::write_all(&mut self.writer, self.pending.as_bytes());
        self.pending.clear();
        result.map_err(|_| fmt::Error)
    }
}

/// A finite value written with exactly `DIGITS` fractional digits, the same
/// text as `{:.DIGITS}`. Program words are already on their decimal lattice,
/// so when the scaled value is within a quarter step of an integer (and small
/// enough that the scaling itself cannot move it past half a step) the
/// digits are that integer's; anything else takes the exact formatter.
struct Fixed<const DIGITS: u32>(f64);
impl<const DIGITS: u32> fmt::Display for Fixed<DIGITS> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scale = 10u64.pow(DIGITS);
        let scaled = self.0 * scale as f64;
        let units = scaled.round();
        if !((scaled - units).abs() < 0.25 && units.abs() < (1u64 << 50) as f64) {
            return write!(out, "{:.*}", DIGITS as usize, self.0);
        }
        let magnitude = units.abs() as u64;
        let mut text = [0u8; 24];
        let mut at = text.len();
        let mut rest = magnitude;
        for digit in 0..DIGITS.max(1) + 19 {
            if digit == DIGITS && digit > 0 {
                at -= 1;
                text[at] = b'.';
            }
            at -= 1;
            text[at] = b'0' + (rest % 10) as u8;
            rest /= 10;
            if rest == 0 && digit >= DIGITS {
                break;
            }
        }
        if self.0.is_sign_negative() {
            at -= 1;
            text[at] = b'-';
        }
        out.write_str(std::str::from_utf8(&text[at..]).map_err(|_| fmt::Error)?)
    }
}
fn limit(_: fmt::Error) -> ManufacturingError {
    error(
        ManufacturingErrorCode::ResourceLimit,
        "emitted program byte limit exceeded",
    )
}

/// Program counts are u32 on the wire; their width is the only count limit.
/// Memory is bounded by the streamed program's byte format.
fn count_event(counter: &mut u32) -> Result<(), ManufacturingError> {
    *counter = counter.checked_add(1).ok_or_else(|| {
        error(
            ManufacturingErrorCode::ResourceLimit,
            "program event count exceeds its u32 representation",
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod fixed_tests {
    use super::Fixed;

    fn check<const DIGITS: u32>(value: f64) {
        assert_eq!(
            Fixed::<DIGITS>(value).to_string(),
            format!("{:.*}", DIGITS as usize, value),
            "{value:e} at {DIGITS} digits"
        );
    }

    #[test]
    fn fixed_matches_the_exact_formatter() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut values = vec![
            0.0,
            -0.0,
            0.0004,
            -0.0004,
            0.0005,
            -0.0005,
            0.00049999999,
            1e15,
            -1e15,
            1.0e300,
            f64::MIN_POSITIVE,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ];
        for _ in 0..200_000 {
            let bits = next();
            let units = (bits >> 11) as i64 % 400_000_000 - 200_000_000;
            values.push(units as f64 / 1000.0);
            values.push(units as f64 / 1_000_000.0);
            values.push(units as f64 / 10.0);
            values.push((units as f64 + 0.5) / 1000.0);
            values.push(f64::from_bits(bits));
            values.push(f64::from_bits(bits >> 2 | 0x3f00_0000_0000_0000));
        }
        for value in values {
            check::<0>(value);
            check::<1>(value);
            check::<3>(value);
            check::<6>(value);
        }
    }
}
