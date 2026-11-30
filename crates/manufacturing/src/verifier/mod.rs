// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Software-only replay of actual program bytes, independent of the backend.

use std::io::{BufRead, Read};
use std::sync::atomic::{AtomicBool, Ordering};

use spiling_chunks::ChunkSource;
use spiling_contracts::geometry::SourceHash;

use spiling_contracts::manufacturing::program_coordinates::{
    project_xyz6_coordinate_mm, project_xyz6_point_mm,
};
use spiling_contracts::manufacturing::*;

mod adhesion;
mod ams;
mod bambu;
mod bed_exclusion;
mod bridge_split;
mod connectors;
#[cfg(test)]
pub(crate) fn connectors_for_tests(plan: &NormalizedPrintPlan) -> Result<(), ManufacturingError> {
    connectors::verify(plan, &mut 0, &AtomicBool::new(false))
}
mod construction;
mod cost;
mod expected;
mod grid;
mod gyroid;
mod infill;
mod joins;
mod lifecycle;
pub(crate) mod package;
mod parallel;
mod replay;
#[cfg(test)]
mod supports;
pub(crate) use replay::ReplaySink;

const XYZ_HALF_STEP: f64 = 0.5 / program_coordinates::PROGRAM_XYZ_SCALE;
const E_HALF_STEP: f64 = 0.5 / program_coordinates::PROGRAM_E_SCALE;
const F_HALF_STEP: f64 = 0.5 / program_coordinates::PROGRAM_F_SCALE;
const MAX_LINE_BYTES: usize = 512;

/// Bounded line reader over the actual program bytes, matching `str::lines`:
/// lines end at `\n` or `\r\n`, and a final unterminated line is included.
/// A line longer than [`MAX_LINE_BYTES`] refuses before more of it is read.
struct ProgramLines<R> {
    reader: R,
    buf: Vec<u8>,
    index: usize,
}
impl<R: BufRead> ProgramLines<R> {
    fn new(reader: R) -> Self {
        Self {
            reader,
            buf: Vec::with_capacity(MAX_LINE_BYTES + 2),
            index: 0,
        }
    }
    fn next(&mut self) -> Result<Option<(usize, &str)>, ManufacturingError> {
        self.buf.clear();
        let read = (&mut self.reader)
            .take(MAX_LINE_BYTES as u64 + 2)
            .read_until(b'\n', &mut self.buf)
            .map_err(|e| failed(format!("program bytes could not be read: {e}")))?;
        if read == 0 {
            return Ok(None);
        }
        let index = self.index;
        self.index += 1;
        if self.buf.last() == Some(&b'\n') {
            self.buf.pop();
            if self.buf.last() == Some(&b'\r') {
                self.buf.pop();
            }
        }
        if self.buf.len() > MAX_LINE_BYTES {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::ResourceLimit,
                format!("program line {} exceeds byte limit", index + 1),
            ));
        }
        let line = std::str::from_utf8(&self.buf)
            .map_err(|_| failed(format!("program line {}: invalid UTF-8", index + 1)))?;
        Ok(Some((index, line)))
    }
}

fn failed(message: impl AsRef<str>) -> ManufacturingError {
    ManufacturingError::new(ManufacturingErrorCode::VerificationFailed, message)
}

fn constant_width(path: &DepositionPath) -> Result<f64, ManufacturingError> {
    path.checked_edges()?;
    path.width
        .constant_width_mm()
        .ok_or_else(|| failed("straight-row verification received a varying-width profile"))
}

fn cancelled(cancel: &AtomicBool) -> Result<(), ManufacturingError> {
    if cancel.load(Ordering::Relaxed) {
        Err(ManufacturingError::new(
            ManufacturingErrorCode::Cancelled,
            "emitted-program verification cancelled",
        ))
    } else {
        Ok(())
    }
}

fn arithmetic_slack(value: f64) -> f64 {
    32.0 * f64::EPSILON * value.abs().max(1.0)
}

#[inline]
fn distance(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    let m = dx.abs().max(dy.abs()).max(dz.abs());
    if m == 0.0 {
        0.0
    } else if (1e-100..=1e100).contains(&m) {
        (dx * dx + dy * dy + dz * dz).sqrt()
    } else {
        dx.hypot(dy).hypot(dz)
    }
}

#[inline]
fn xyz_endpoint_error(point: [f64; 3]) -> Result<f64, ManufacturingError> {
    let ex = program_coordinates::xyz6_coordinate_error_mm(point[0])?;
    let ey = program_coordinates::xyz6_coordinate_error_mm(point[1])?;
    let ez = program_coordinates::xyz6_coordinate_error_mm(point[2])?;
    let sum = ex * ex + ey * ey + ez * ez;
    if sum == 0.0 {
        Ok(0.0_f64.next_up())
    } else {
        Ok(sum.sqrt().next_up())
    }
}

/// Binary parsing uncertainty of an actual decoded E8 endpoint, not the
/// quantization bin of the producer's intended unrounded accumulator.
/// G92 E0 and exactly represented stationary recovery remain exact.
#[inline]
fn e8_endpoint_error(value: f64) -> f64 {
    if value.abs() <= (1_u64 << 52) as f64 / program_coordinates::PROGRAM_E_SCALE
        && (value * program_coordinates::PROGRAM_E_DYADIC).fract() == 0.0
    {
        0.0
    } else {
        (value.next_up() - value)
            .max(value - value.next_down())
            .next_up()
    }
}

#[derive(Clone, Copy)]
struct CommandedWallEdge {
    width: [f64; 2],
    length_lower: f64,
}

fn verify_wall_gradient(
    previous: CommandedWallEdge,
    next: CommandedWallEdge,
) -> Result<(), ManufacturingError> {
    // Each width interval is what the decoded E words can represent, rounding
    // included; the gradient holds when some width each edge represents is
    // within it. Lower actual-length bounds cannot grant extra slope.
    let change = (previous.width[0] - next.width[1])
        .max(next.width[0] - previous.width[1])
        .max(0.0)
        .next_up();
    let transition = ((previous.length_lower + next.length_lower).next_down() * 0.5).next_down();
    let allowed = (program_coordinates::MAX_WALL_WIDTH_GRADIENT * transition).next_down();
    if change > allowed {
        return Err(failed(format!(
            "decoded continuing wall width exceeds the maximum command-space gradient: widths [{:.6}, {:.6}] -> [{:.6}, {:.6}] mm over edges of at least {:.6} and {:.6} mm (change {:.6} > allowed {:.6})",
            previous.width[0],
            previous.width[1],
            next.width[0],
            next.width[1],
            previous.length_lower,
            next.length_lower,
            change,
            allowed
        )));
    }
    Ok(())
}

fn verify_region_volume(
    layer: &PrintLayer,
    volume: f64,
    support_volume: f64,
) -> Result<(), ManufacturingError> {
    let declared = layer.region_coverage.nominal_deposition_volume_mm3;
    let support_declared = layer.region_coverage.support_nominal_deposition_volume_mm3;
    if !volume.is_finite()
        || (declared - volume).abs() > 1e-9 * volume.max(1.0) + arithmetic_slack(volume)
        || !support_volume.is_finite()
        || (support_declared - support_volume).abs()
            > 1e-9 * support_volume.max(1.0) + arithmetic_slack(support_volume)
    {
        return Err(failed(
            "region nominal deposition volume disagrees with decoded path semantics",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Millimetres,
    AbsolutePosition,
    AbsoluteExtrusion,
    RelativeExtrusion,
    ResetExtrusion,
    Travel,
    Deposit,
    VolumetricOff,
    FeedScale,
    FlowScale,
    FanOff,
    Fan,
    Acceleration,
    Recovery,
    Home,
    LevelingOff,
    WaitBed,
    WaitNozzle,
    Barrier,
    NozzleOff,
    BedOff,
    MotorsOff,
    Celsius,
    SelectTool(u8),
    HotendOffset,
    /// G2 (clockwise) or G3: a horizontal circular deposition.
    Arc(bool),
    /// `M117 <text>`: operator display message before a layer pause.
    DisplayMessage,
    /// `M0`: Marlin single-extruder pause.
    PauseMarlin,
    /// `M601`: Prusa Buddy firmware pause.
    PausePrusa,
    /// `PAUSE`: Klipper pause macro.
    PauseKlipper,
    /// `M600`: Marlin/Prusa/Klipper manual filament change.
    FilamentChange,
    /// `M400 U1`: Bambu Lab firmware pause / manual filament swap.
    PauseBambu,
}

fn verify_display_message_line(
    decoded: &Decoded,
    line: &str,
    pause: &LayerPause,
) -> Result<(), ManufacturingError> {
    let Some(expected_msg) = &pause.message else {
        return Err(failed(
            "unexpected M117 display message without declared pause message",
        ));
    };
    if decoded.command != Command::DisplayMessage {
        return Err(failed(format!(
            "expected M117 display message before layer {} pause",
            pause.layer_index
        )));
    }
    let code = line.split_once(';').map_or(line, |(c, _)| c).trim();
    let Some(actual_msg) = code.strip_prefix("M117").map(str::trim_start) else {
        return Err(failed("malformed M117 display message"));
    };
    if actual_msg != expected_msg {
        return Err(failed(format!(
            "M117 display message at layer {} differs from declared pause message",
            pause.layer_index
        )));
    }
    Ok(())
}

fn verify_layer_pause_command(
    decoded: &Decoded,
    dialect: OutputDialect,
    pause: &LayerPause,
) -> Result<(), ManufacturingError> {
    let expected_cmd = match (dialect, pause.kind) {
        (OutputDialect::Marlin2SingleExtruderGcodeV1, LayerPauseKind::Pause) => {
            Command::PauseMarlin
        }
        (OutputDialect::PrusaMarlinSingleExtruderGcodeV1, LayerPauseKind::Pause) => {
            Command::PausePrusa
        }
        (OutputDialect::KlipperSingleExtruderGcodeV1, LayerPauseKind::Pause) => {
            Command::PauseKlipper
        }
        (
            OutputDialect::Marlin2SingleExtruderGcodeV1
            | OutputDialect::PrusaMarlinSingleExtruderGcodeV1
            | OutputDialect::KlipperSingleExtruderGcodeV1,
            LayerPauseKind::FilamentChange,
        ) => Command::FilamentChange,
        (
            OutputDialect::BambuLabGcode3mfV1,
            LayerPauseKind::Pause | LayerPauseKind::FilamentChange,
        ) => Command::PauseBambu,
        _ => {
            return Err(failed(
                "declared layer pause is unsupported for this output dialect",
            ));
        }
    };
    if decoded.command != expected_cmd {
        return Err(failed(format!(
            "missing or wrong pause command at layer {}",
            pause.layer_index
        )));
    }
    Ok(())
}

/// One decoded G2/G3, replayed against the planned run it must match.
struct ArcReplay {
    arc: program_coordinates::CommandedArc,
    clockwise: bool,
    end: [f64; 3],
    start_e: f64,
    end_e: f64,
    feed: f64,
    edges: Option<u32>,
    consumed: u32,
    angle: f64,
    firmware_deviation_mm: f64,
    last_deviation_mm: f64,
    /// Nominal filament before the arc; each edge's nominal total is taken
    /// from here along the swept length, as the emitter computes it once.
    expected_start: Option<f64>,
}

/// One planned edge of a decoded arc.
#[derive(Clone, Copy)]
struct ArcSegment {
    /// Arc length swept for this edge.
    length: f64,
    /// Distance between this edge's arc and its chord.
    sagitta: f64,
    /// Distance of the planned point from the decoded circle.
    deviation: f64,
    grid_deviation_mm: f64,
    /// Arc length swept from the start through this edge.
    swept: f64,
}

impl ArcReplay {
    fn new(
        decoded: &Decoded,
        clockwise: bool,
        state: &MotionState,
        intent: &ManufacturingIntent,
    ) -> Result<Self, ManufacturingError> {
        let Some(firmware) = ArcFirmware::for_dialect(intent.printer.capabilities.output_dialect)
            .filter(|_| intent.printer.capabilities.arc_moves)
        else {
            return Err(failed("arc move for a printer that declares no arc moves"));
        };
        let start = state
            .position
            .ok_or_else(|| failed("arc move before positioning"))?;
        let field = |index: usize| decoded.fields[index].ok_or_else(|| failed("arc field absent"));
        let end = [field(0)?, field(1)?, field(2)?];
        let center = [start[0] + field(9)?, start[1] + field(10)?];
        let arc = program_coordinates::CommandedArc::new(start, end, center, clockwise)
            .map_err(|e| failed(e.message))?;
        // Both ends are XYZ6 values; their radii may differ by that rounding
        // beyond the planned point allowance.
        if (arc.end_radius_mm - arc.radius_mm).abs()
            > MAX_ARC_POINT_DEVIATION_MM + 4.0 * XYZ_HALF_STEP
            || arc.sweep_radians > MAX_ARC_SWEEP_RADIANS + 1e-9
            || arc.length_mm < program_coordinates::MIN_DEPOSITION_COMMAND_MM
        {
            return Err(failed("decoded arc is not one bounded circular move"));
        }
        // Declared firmware segmentation, recomputed from the decoded move:
        // this checks the printer declaration is honoured, not the machine.
        let firmware_deviation_mm = firmware.deviation_mm(arc.radius_mm, arc.sweep_radians);
        if (start[0] - end[0]).hypot(start[1] - end[1]) < MIN_ARC_CHORD_MM - 2.0 * XYZ_HALF_STEP
            || firmware_deviation_mm > MAX_FIRMWARE_ARC_DEVIATION_MM + 4.0 * XYZ_HALF_STEP
        {
            return Err(failed(
                "decoded arc is too short or segmented beyond tolerance by its firmware",
            ));
        }
        let envelope = intent.printer.build_envelope;
        let [lo, hi] = arc.xy_bounds();
        if (0..2).any(|axis| lo[axis] < envelope.min[axis] || hi[axis] > envelope.max[axis]) {
            return Err(failed("decoded arc leaves the printer build envelope"));
        }
        Ok(Self {
            arc,
            clockwise,
            end,
            start_e: state.extrusion,
            end_e: field(3)?,
            feed: field(4)?,
            edges: None,
            consumed: 0,
            angle: 0.0,
            firmware_deviation_mm,
            last_deviation_mm: 0.0,
            expected_start: None,
        })
    }

    fn done(&self) -> bool {
        self.edges == Some(self.consumed)
    }

    /// The next planned edge as a virtual G1 on this arc.
    fn step(
        &mut self,
        target: [f64; 3],
        source: Option<[f64; 3]>,
        run: Option<ArcRun>,
    ) -> Result<(Decoded, ArcSegment), ManufacturingError> {
        let mismatch = || failed("arc command does not match its planned arc run");
        if source.is_none() {
            return Err(mismatch());
        }
        match (self.consumed, run) {
            (0, Some(run)) => {
                let center = [
                    project_xyz6_coordinate_mm(run.center_mm[0])?,
                    project_xyz6_coordinate_mm(run.center_mm[1])?,
                ];
                if run.clockwise != self.clockwise
                    || (0..2).any(|axis| (center[axis] - self.arc.center_mm[axis]).abs() > 1e-9)
                {
                    return Err(mismatch());
                }
                self.edges = Some(run.last - run.first);
            }
            (0, None) | (_, Some(_)) => return Err(mismatch()),
            _ => {}
        }
        self.consumed += 1;
        let point = project_xyz6_point_mm(target)?;
        let last = self.done();
        let angle = if last {
            if point != self.end {
                return Err(failed("arc end differs from its planned run end"));
            }
            self.arc.sweep_radians
        } else {
            self.arc.angle_to(point)
        };
        let radius = self.arc.radius_mm;
        let deviation =
            ((point[0] - self.arc.center_mm[0]).hypot(point[1] - self.arc.center_mm[1]) - radius)
                .abs();
        if point[2] != self.end[2]
            || !(angle > self.angle && angle <= self.arc.sweep_radians)
            || deviation > MAX_ARC_POINT_DEVIATION_MM + 4.0 * XYZ_HALF_STEP
        {
            return Err(failed(
                "planned arc point is not on the decoded arc in order",
            ));
        }
        let step = angle - self.angle;
        let sagitta = radius * (1.0 - (step * 0.5).cos());
        let numeric_allowance = 4.0 * XYZ_HALF_STEP
            + 8.0 * arithmetic_slack(radius.max(point[0].abs()).max(point[1].abs()));
        let grid_deviation_mm = ((sagitta.next_up() + self.last_deviation_mm.max(deviation))
            .next_up()
            + (self.firmware_deviation_mm.next_up() + numeric_allowance).next_up())
        .next_up();
        self.angle = angle;
        self.last_deviation_mm = deviation;
        let e = if last {
            self.end_e
        } else {
            self.start_e + (self.end_e - self.start_e) * angle / self.arc.sweep_radians
        };
        let mut fields = [None; 11];
        fields[..5].copy_from_slice(&[
            Some(point[0]),
            Some(point[1]),
            Some(point[2]),
            Some(e),
            Some(self.feed),
        ]);
        Ok((
            Decoded {
                command: Command::Deposit,
                fields,
            },
            ArcSegment {
                length: radius * step,
                sagitta,
                deviation,
                grid_deviation_mm,
                swept: if last {
                    self.arc.length_mm
                } else {
                    radius * angle
                },
            },
        ))
    }
}

#[derive(Clone, Copy)]
struct Decoded {
    command: Command,
    fields: [Option<f64>; 11], // X, Y, Z, E, F, S, R, D, T, I, J
}

// Deliberately not a general firmware parser. Only the declared inert dialect
// has meaning here; omitted axes/feeds, checksums and firmware extensions do not.
fn decode(line: &str, routed: bool) -> Result<Option<Decoded>, &'static str> {
    decode_with_xyz6(line, routed, |_, _, _| Ok(()))
}

fn decode_with_xyz6(
    line: &str,
    routed: bool,
    mut xyz6: impl FnMut(usize, &str, Option<i64>) -> Result<(), &'static str>,
) -> Result<Option<Decoded>, &'static str> {
    let code = line.split_once(';').map_or(line, |(code, _)| code);
    if !code.is_ascii()
        || code
            .bytes()
            .any(|byte| byte.is_ascii_control() && byte != b'\t')
    {
        return Err("non-ASCII or control byte in command");
    }
    let code = code.trim();
    if code.is_empty() {
        return Ok(None);
    }
    let mut words = code.split_ascii_whitespace();
    let command = match words.next() {
        Some("G21") => Command::Millimetres,
        Some("G90") => Command::AbsolutePosition,
        Some("M82") => Command::AbsoluteExtrusion,
        Some("M83") if !routed => Command::RelativeExtrusion,
        Some("G92") => Command::ResetExtrusion,
        Some("G0") => Command::Travel,
        Some("G1") => Command::Deposit,
        Some("G2") if !routed => Command::Arc(true),
        Some("G3") if !routed => Command::Arc(false),
        Some("M200") => Command::VolumetricOff,
        Some("M220") => Command::FeedScale,
        Some("M221") => Command::FlowScale,
        Some("M107") => Command::FanOff,
        Some("G28") => Command::Home,
        Some("M106") => Command::Fan,
        Some("M204") if !routed => Command::Acceleration,
        Some("M420") => Command::LevelingOff,
        Some("M190") => Command::WaitBed,
        Some("M109") => Command::WaitNozzle,
        Some("M400") => Command::Barrier,
        Some("M104") => Command::NozzleOff,
        Some("M140") => Command::BedOff,
        Some("M84") => Command::MotorsOff,
        Some("M149") => Command::Celsius,
        Some("T0") if routed => Command::SelectTool(0),
        Some("T1") if routed => Command::SelectTool(1),
        Some("M218") if routed => Command::HotendOffset,
        Some("M117") if !routed => {
            let msg = code.strip_prefix("M117").map_or("", str::trim_start);
            if msg.is_empty() || msg.len() > MAX_LAYER_PAUSE_MESSAGE_BYTES {
                return Err("M117 display message must be 1..=64 ASCII characters");
            }
            return Ok(Some(Decoded {
                command: Command::DisplayMessage,
                fields: [None; 11],
            }));
        }
        Some("M0") if !routed => Command::PauseMarlin,
        Some("M601") if !routed => Command::PausePrusa,
        Some("PAUSE") if !routed => Command::PauseKlipper,
        Some("M600") if !routed => Command::FilamentChange,
        _ => return Err("unsupported or malformed command"),
    };
    if command == Command::Barrier && !routed {
        let mut look = words.clone();
        if look.next() == Some("U1") && look.next().is_none() {
            return Ok(Some(Decoded {
                command: Command::PauseBambu,
                fields: [None; 11],
            }));
        }
    }
    if command == Command::Celsius {
        if words.next() != Some("C") || words.next().is_some() {
            return Err("temperature units must be exactly M149 C");
        }
        return Ok(Some(Decoded {
            command,
            fields: [None; 11],
        }));
    }
    let mut fields = [None; 11];
    let mut coordinates: [Option<(&str, Option<i64>)>; 3] = [None; 3];
    for word in words {
        let (index, precision) = match word.as_bytes().first() {
            Some(b'X') => (0, program_coordinates::PROGRAM_XYZ_DECIMALS),
            Some(b'Y') => (1, program_coordinates::PROGRAM_XYZ_DECIMALS),
            Some(b'Z') => (2, program_coordinates::PROGRAM_XYZ_DECIMALS),
            Some(b'E') => (3, program_coordinates::PROGRAM_E_DECIMALS),
            Some(b'F') => (4, program_coordinates::PROGRAM_F_DECIMALS),
            Some(b'S') => (5, 6),
            Some(b'R') => (6, 6),
            Some(b'D') => (7, 6),
            Some(b'T') if routed => (8, 0),
            Some(b'I') if matches!(command, Command::Arc(_)) => {
                (9, program_coordinates::PROGRAM_XYZ_DECIMALS)
            }
            Some(b'J') if matches!(command, Command::Arc(_)) => {
                (10, program_coordinates::PROGRAM_XYZ_DECIMALS)
            }
            _ => return Err("unsupported command field"),
        };
        if fields[index].is_some() {
            return Err("duplicate command field");
        }
        let number = &word[1..];
        if index < coordinates.len() {
            let (value, ticks) = decimal_with_xyz6(number, precision)?;
            fields[index] = Some(value);
            coordinates[index] = Some((number, ticks));
        } else {
            fields[index] = Some(decimal(number, precision)?);
        }
    }
    let command = if command == Command::Deposit && fields[0..3].iter().all(Option::is_none) {
        Command::Recovery
    } else {
        command
    };
    let present = fields.map(|field| field.is_some());
    let base = match command {
        Command::Millimetres
        | Command::AbsolutePosition
        | Command::AbsoluteExtrusion
        | Command::RelativeExtrusion
        | Command::FanOff
        | Command::Home
        | Command::Barrier
        | Command::MotorsOff
        | Command::Celsius
        | Command::DisplayMessage
        | Command::PauseMarlin
        | Command::PausePrusa
        | Command::PauseKlipper
        | Command::FilamentChange
        | Command::PauseBambu => [false; 8],
        Command::ResetExtrusion => [false, false, false, true, false, false, false, false],
        Command::Travel => [true, true, true, false, true, false, false, false],
        Command::Deposit | Command::Arc(_) => [true, true, true, true, true, false, false, false],
        Command::Recovery => [false, false, false, true, true, false, false, false],
        Command::VolumetricOff => [false, false, false, false, false, false, false, true],
        Command::FeedScale
        | Command::FlowScale
        | Command::LevelingOff
        | Command::NozzleOff
        | Command::BedOff
        | Command::Fan
        | Command::Acceleration => [false, false, false, false, false, true, false, false],
        Command::WaitBed | Command::WaitNozzle => {
            [false, false, false, false, false, false, true, false]
        }
        Command::SelectTool(_) => [false, false, false, false, false, true, false, false],
        Command::HotendOffset => [true, true, true, false, false, false, false, false],
    };
    let mut permitted = [false; 11];
    permitted[..8].copy_from_slice(&base);
    if matches!(command, Command::Arc(_)) {
        permitted[9] = true;
        permitted[10] = true;
    }
    if routed
        && matches!(
            command,
            Command::FlowScale | Command::NozzleOff | Command::WaitNozzle | Command::HotendOffset
        )
    {
        permitted[8] = true;
    }
    if present != permitted {
        return Err("missing or unsupported fields for command");
    }
    if command == Command::ResetExtrusion && fields[3] != Some(0.0) {
        return Err("extrusion reset must be exactly E0");
    }
    if matches!(command, Command::SelectTool(_)) && fields[5] != Some(1.0) {
        return Err("tool selection requires the no-move S1 contract");
    }
    for (axis, entry) in coordinates.into_iter().enumerate() {
        if let Some((number, ticks)) = entry {
            xyz6(axis, number, ticks)?;
        }
    }
    Ok(Some(Decoded { command, fields }))
}

/// The absolute E8 position after a relative E word. Both operands are E8
/// lattice values, so their integer sum is exact; the absolute value is the
/// same f64 an absolute E word of that decimal would decode to.
fn relative_e8(position: f64, delta: f64) -> Result<f64, ManufacturingError> {
    const LIMIT: f64 = (1u64 << 52) as f64;
    let scale = program_coordinates::PROGRAM_E_SCALE;
    let (from, by) = (position * scale, delta * scale);
    if !from.is_finite() || !by.is_finite() || from.abs() >= LIMIT || by.abs() >= LIMIT {
        return Err(failed("relative extrusion exceeds the exact E8 lattice"));
    }
    let sum = from.round() as i64 + by.round() as i64;
    if sum.unsigned_abs() >= 1u64 << 52 {
        return Err(failed("relative extrusion exceeds the exact E8 lattice"));
    }
    Ok(sum as f64 / scale)
}

fn decimal(text: &str, precision: usize) -> Result<f64, &'static str> {
    Ok(decimal_with_xyz6(text, precision)?.0)
}

/// Parse an ASCII decimal into `f64`, and when `precision == 6` and the digit
/// count fits in the fast `u64` path, simultaneously compute its exact XYZ6
/// integer tick count without re-parsing the string.
fn decimal_with_xyz6(text: &str, precision: usize) -> Result<(f64, Option<i64>), &'static str> {
    let unsigned = text
        .strip_prefix('+')
        .or_else(|| text.strip_prefix('-'))
        .unwrap_or(text);
    let (integer, fractional) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if integer.is_empty()
        || !integer.bytes().all(|byte| byte.is_ascii_digit())
        || !fractional.bytes().all(|byte| byte.is_ascii_digit())
        || fractional.len() > precision
        || (unsigned.contains('.') && fractional.is_empty())
    {
        return Err("malformed number or unsupported numeric precision");
    }
    // At most 15 digits form an integer below 2^53, and 10^k is exact for
    // k <= 22, so one IEEE division is the correctly rounded decimal: the
    // same value `parse` returns.
    const POWERS: [f64; 23] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
        1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
    ];
    const INT_POWERS: [u64; 7] = [1, 10, 100, 1_000, 10_000, 100_000, 1_000_000];
    if integer.len() + fractional.len() <= 15
        && let Some(&power) = POWERS.get(fractional.len())
    {
        let units = integer
            .bytes()
            .chain(fractional.bytes())
            .fold(0u64, |units, digit| units * 10 + u64::from(digit - b'0'));
        let negative = text.starts_with('-');
        let magnitude = units as f64 / power;
        let value = if negative { -magnitude } else { magnitude };
        let ticks = if precision == 6 {
            units
                .checked_mul(INT_POWERS[6 - fractional.len()])
                .filter(|&mag| mag <= (1u64 << 52))
                .map(|mag| {
                    let mag = mag as i64;
                    if negative { -mag } else { mag }
                })
        } else {
            None
        };
        return Ok((value, ticks));
    }
    let value = text.parse::<f64>().map_err(|_| "malformed number")?;
    if !value.is_finite() {
        return Err("nonfinite number");
    }
    Ok((value, None))
}

enum Lifecycle {
    Motion([f64; 3], f64, Option<f64>),
}
struct MotionState {
    position: Option<[f64; 3]>,
    extrusion: f64,
}

fn inspect_lifecycle(
    decoded: &Decoded,
    operation: Lifecycle,
    intent: &ManufacturingIntent,
    state: &mut MotionState,
    line: u32,
    replay: Option<&mut ReplaySink>,
    prime_exclusion: Option<PrimeExclusionBoundsMm>,
) -> Result<(f64, f64), ManufacturingError> {
    let position_error;
    let mut extrusion_error = 0.0;
    match operation {
        Lifecycle::Motion(target, speed, extrusion) => {
            let command = if extrusion.is_some() {
                Command::Deposit
            } else {
                Command::Travel
            };
            if decoded.command != command {
                return Err(failed("missing or reordered lifecycle motion"));
            }
            let position = [
                decoded.fields[0].unwrap(),
                decoded.fields[1].unwrap(),
                decoded.fields[2].unwrap(),
            ];
            let feed = decoded.fields[4].unwrap();
            let envelope = intent.printer.build_envelope;
            let projected = project_xyz6_point_mm(target)?;
            if (0..3).any(|a| {
                position[a] != projected[a]
                    || position[a] < envelope.min[a]
                    || position[a] > envelope.max[a]
            }) || feed <= 0.0
                || (feed - speed * 60.0).abs() > F_HALF_STEP + arithmetic_slack(speed * 60.0)
                || feed / 60.0
                    > if extrusion.is_some() {
                        intent.printer.max_print_feed_mm_s
                    } else {
                        intent.printer.max_travel_feed_mm_s
                    } + F_HALF_STEP / 60.0
                        + arithmetic_slack(speed)
            {
                return Err(failed("unsafe or mutated lifecycle endpoint/feed"));
            }
            position_error = distance(position, target);
            if let Some(expected_e) = extrusion {
                let e = decoded.fields[3].unwrap();
                extrusion_error = (e - expected_e).abs();
                let from = state
                    .position
                    .ok_or_else(|| failed("priming before positioning"))?;
                let bounds =
                    prime_exclusion.ok_or_else(|| failed("missing priming ownership envelope"))?;
                let mut first = 0.0_f64;
                let mut last = 1.0_f64;
                let mut separated = false;
                for axis in 0..2 {
                    let direction = position[axis] - from[axis];
                    if direction == 0.0 {
                        if from[axis] < bounds[0][axis] || from[axis] > bounds[1][axis] {
                            separated = true;
                            break;
                        }
                    } else {
                        let lower = (bounds[0][axis] - from[axis]) / direction;
                        let upper = (bounds[1][axis] - from[axis]) / direction;
                        first = first.max(lower.min(upper));
                        last = last.min(lower.max(upper));
                        if first > last {
                            separated = true;
                            break;
                        }
                    }
                }
                if !separated {
                    return Err(failed(
                        "decoded prime crosses conservative object XY ownership envelope",
                    ));
                }
                bed_exclusion::check(
                    &intent.printer.bed_exclusions,
                    from,
                    position,
                    0.5 * intent.printer.deposition_limits.max_bead_width_mm,
                )?;
                let length = distance(from, position);
                let delta = e - state.extrusion;
                if length <= 0.0
                    || delta <= 0.0
                    || (e - expected_e).abs() > E_HALF_STEP + arithmetic_slack(expected_e)
                {
                    return Err(failed(
                        "priming extrusion differs from bounded specification",
                    ));
                }
                let area =
                    std::f64::consts::PI * (intent.recipe.filament_diameter_mm / 2.0).powi(2);
                let flow = delta * area * feed / 60.0 / length;
                let slack = (intent.effective_max_volumetric_flow_mm3_s()
                    * 2.0
                    * 3.0_f64.sqrt()
                    * XYZ_HALF_STEP
                    + E_HALF_STEP * area * feed / 60.0)
                    / length
                    + arithmetic_slack(flow);
                if !flow.is_finite() || flow > intent.effective_max_volumetric_flow_mm3_s() + slack
                {
                    return Err(failed("decoded priming exceeds volumetric flow limit"));
                }
                state.extrusion = e;
            }
            if let Some(sink) = replay {
                sink.push(
                    position,
                    state.extrusion,
                    feed,
                    line,
                    replay::LIFECYCLE_LAYER,
                    if extrusion.is_some() { 7 } else { 6 },
                )?;
            }
            state.position = Some(position);
        }
    }
    Ok((position_error, extrusion_error))
}

/// Replays a bounded actual program against borrowed normalized path semantics.
/// A successful result is software validation, never machine-ready certification.
pub fn verify(
    program: &ChunkSource,
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
) -> Result<VerificationReport, ManufacturingError> {
    verify_actual(program, plan, intent, cancel, None)
}

pub(crate) enum ReplayTarget<'a> {
    Capture(&'a mut Option<ReplaySink>),
    #[cfg(test)]
    Existing(&'a mut ReplaySink),
}

pub(crate) fn verify_actual(
    program: &ChunkSource,
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
    replay: Option<ReplayTarget<'_>>,
) -> Result<VerificationReport, ManufacturingError> {
    cancelled(cancel)?;
    if program.len() > u64::from(MAX_MANUFACTURING_PROGRAM_BYTES) {
        return Err(program_too_large());
    }
    let report = verify_reader(program.reader(), plan, intent, cancel, replay)?;
    validate_selection(plan, program.digest(), &report)?;
    Ok(report)
}

fn program_too_large() -> ManufacturingError {
    ManufacturingError::new(
        ManufacturingErrorCode::ResourceLimit,
        "emitted program exceeds manufacturing byte limit",
    )
}

/// [`verify_actual`] over program bytes read while they are emitted. The
/// replay decodes the same bytes in the same order; it enforces its own
/// byte limit as it reads. The caller checks [`validate_selection`] once
/// the program's digest exists.
pub(crate) fn verify_streamed(
    program: impl BufRead + Send,
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
    replay: Option<ReplayTarget<'_>>,
) -> Result<VerificationReport, ManufacturingError> {
    cancelled(cancel)?;
    let limit = u64::from(MAX_MANUFACTURING_PROGRAM_BYTES);
    // One byte past the limit is read, so an oversized program refuses.
    let mut capped = program.take(limit + 1);
    let report = verify_reader(&mut capped, plan, intent, cancel, replay);
    if capped.limit() == 0 {
        return Err(program_too_large());
    }
    report
}

/// Parsed line batches the reader may run ahead of the replay.
const PARSE_AHEAD_BATCHES: usize = 8;
/// Lines per parsed batch.
const PARSE_BATCH_LINES: usize = 2_048;

/// One read program line: its text range and its pure, context-free decode.
struct ParsedLine {
    index: usize,
    start: usize,
    end: usize,
    decoded: Result<Option<Decoded>, &'static str>,
    ticks: [Option<i64>; 3],
}

/// Consecutive parsed lines; `failure` is the read error after them, if any.
#[derive(Default)]
struct LineBatch {
    text: String,
    lines: Vec<ParsedLine>,
    failure: Option<ManufacturingError>,
}

/// Read and decode every program line in order, in batches, on the dedicated
/// reader thread so parsing overlaps replay without waking the Rayon pool.
fn parse_ahead(
    program: impl BufRead,
    routed: bool,
    with_ticks: bool,
    sender: std::sync::mpsc::SyncSender<LineBatch>,
) {
    let mut lines = ProgramLines::new(program);
    loop {
        let mut batch = LineBatch {
            text: String::with_capacity(PARSE_BATCH_LINES * 40),
            lines: Vec::with_capacity(PARSE_BATCH_LINES),
            failure: None,
        };
        let mut finished = false;
        while batch.lines.len() < PARSE_BATCH_LINES {
            match lines.next() {
                Ok(Some((index, line))) => {
                    let start = batch.text.len();
                    batch.text.push_str(line);
                    let mut ticks = [None; 3];
                    let decoded = if with_ticks {
                        decode_with_xyz6(line, routed, |axis, word, fast_ticks| {
                            let resolved = match fast_ticks {
                                Some(t) => t,
                                None => grid::xyz6_ticks(word)?,
                            };
                            ticks[axis] = Some(resolved);
                            Ok(())
                        })
                    } else {
                        decode(line, routed)
                    };
                    batch.lines.push(ParsedLine {
                        index,
                        start,
                        end: batch.text.len(),
                        decoded,
                        ticks,
                    });
                }
                Ok(None) => {
                    finished = true;
                    break;
                }
                Err(failure) => {
                    batch.failure = Some(failure);
                    finished = true;
                    break;
                }
            }
        }
        if sender.send(batch).is_err() || finished {
            return;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerifyMode {
    Auto,
    #[cfg(test)]
    ForceSerial,
    #[cfg(test)]
    ForceParallel,
}

fn verify_reader(
    program: impl BufRead + Send,
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
    replay: Option<ReplayTarget<'_>>,
) -> Result<VerificationReport, ManufacturingError> {
    verify_reader_with_mode(program, plan, intent, cancel, replay, VerifyMode::Auto)
}

fn verify_reader_with_mode(
    mut program: impl BufRead + Send,
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
    replay: Option<ReplayTarget<'_>>,
    mode: VerifyMode,
) -> Result<VerificationReport, ManufacturingError> {
    let ReplayPlanFacts {
        prime_exclusion,
        alternation,
        execution,
    } = plan.validate_for_replay(intent)?;
    let intent = execution.as_ref();
    let mut replay = match replay {
        Some(ReplayTarget::Capture(slot)) => Some(slot.insert(ReplaySink::new(plan.layers.len())?)),
        #[cfg(test)]
        Some(ReplayTarget::Existing(sink)) => Some(sink),
        None => None,
    };

    let recipe = &intent.recipe;
    let printer = &intent.printer;
    let mut support_grid = plan
        .layers
        .iter()
        .any(|layer| {
            layer.paths.iter().any(|path| {
                matches!(
                    path.kind,
                    DepositionKind::Support | DepositionKind::SupportInterface
                )
            })
        })
        .then(|| grid::Clearance::new(plan.support_grid_cell_xyz6, &recipe.supports))
        .transpose()?;
    let mut prior_grid_position = None;
    let filament_area = std::f64::consts::PI * (recipe.filament_diameter_mm / 2.0).powi(2);
    if !filament_area.is_finite() || filament_area <= 0.0 {
        return Err(failed("filament area is not finite and positive"));
    }
    let route_job = match &printer.workflow {
        JobWorkflow::FixedDualMarlin { job } => Some(job),
        _ => None,
    };
    let mut route = route_job
        .map(|job| routing::RouteState::new(job, plan, recipe))
        .transpose()?;
    let mut time = route_job
        .map(|job| cost::JobTimeBuilder::new(job, recipe))
        .transpose()?
        .flatten();

    let initial_position = match &printer.workflow {
        JobWorkflow::CompleteMarlin { job } => Some(project_xyz6_point_mm(job.prime_end_mm)?),
        JobWorkflow::DiagnosticBodyOnly => None,
        JobWorkflow::FixedDualMarlin { job } => Some(project_xyz6_point_mm(job.home_position_mm)?),
    };
    // One reservation index serves every per-path lookup of this replay.
    let route_router = route_job.map(FixedDualJob::router).transpose()?;
    expected::validate_wall_seams(
        plan,
        recipe,
        initial_position,
        route_router.as_ref(),
        cancel,
    )?;
    if route_router.is_none() {
        expected::validate_monotonic_top_skins(plan, recipe, cancel)?;
    }
    let mut expected =
        expected::Expected::new(plan, intent, initial_position, route_router.as_ref()).peekable();
    // The declared cooling decision of the layer being replayed, and the
    // speed report: layers slowed for cooling and flow-limited segments.
    let mut cooling: Option<(u32, speeds::LayerCooling)> = None;
    let outer_sheen_cap = speeds::uniform_outer_wall_cap_mm_s(intent, plan)?;
    let mut cooling_slowed_layers = 0u32;
    let mut minimum_cooling_scale = 1.0f64;
    let mut flow_limited_segments = 0u32;
    // A complete single-extruder job commands relative E (M83): each decoded
    // E word is a delta, accumulated here on the exact E8 lattice into the
    // absolute position every later check consumes.
    let relative = matches!(printer.workflow, JobWorkflow::CompleteMarlin { .. });
    let setup = [
        Command::Millimetres,
        Command::AbsolutePosition,
        if relative {
            Command::RelativeExtrusion
        } else {
            Command::AbsoluteExtrusion
        },
        Command::ResetExtrusion,
    ];
    let setup_len = if route.is_some() { 3 } else { setup.len() };
    let mut setup_index = 0;
    let mut state = MotionState {
        position: None,
        extrusion: 0.0,
    };
    let mut expected_e = 0.0;
    let mut deposition_segments = 0_u32;
    let mut travel_segments = 0_u32;
    let mut max_position_error_mm: f64 = 0.0;
    let mut max_extrusion_error_mm: f64 = 0.0;
    let job = match &printer.workflow {
        JobWorkflow::DiagnosticBodyOnly | JobWorkflow::FixedDualMarlin { .. } => None,
        JobWorkflow::CompleteMarlin { job } => Some(job),
    };
    let mut lifecycle = job.map(|job| lifecycle::Lifecycle::new(job, printer, plan));
    let mut ams_verifier = match job {
        Some(job) => match job.bambu_ams() {
            Some(ams) => Some(ams::AmsVerifier::new(plan, printer, job, ams, cancel)?),
            None => None,
        },
        None => None,
    };
    let mut estimate = job
        .and_then(|job| job.timing_model.as_ref())
        .map(cost::PrintTimeEstimate::new)
        .transpose()?;
    let max_line = printer.capabilities.output_dialect.max_line_bytes();
    // Bambu display markers are decoded on their own, outside motion replay.
    let mut bambu = (job.is_some()
        && printer.capabilities.output_dialect == OutputDialect::BambuLabGcode3mfV1)
        .then(bambu::Markers::default);
    let mut max_z = f64::NEG_INFINITY;
    let mut priming_filament_length_mm = 0.0;
    let mut volume_layer = 0u32;
    let mut layer_nominal_volume = 0.0;
    let mut layer_support_volume = 0.0;
    let mut support_deposition_segments = 0u32;
    let mut object_filament = 0.0;
    let mut support_filament = 0.0;
    let mut adhesion_deposition_segments = 0u32;
    let mut adhesion_filament = 0.0;
    let mut retraction_count = 0u32;
    let mut retracted_filament_mm = 0.0;
    let mut retracted_endpoint = None;
    let mut fan_state = None;
    let mut accel_state: Option<u32> = None;
    let mut recovery_moves = 0u8;
    let mut expected_recovery_moves = 0u8;
    let mut first_wall_edge = None;
    let mut previous_wall_edge = None;

    let mut vclock = crate::timing::Clock::new("verifier");
    let routed = route.is_some();
    let with_ticks = support_grid.is_some();
    let mut overflow_prefix: Option<Vec<u8>> = None;
    let mut ran_parallel = false;
    let try_parallel = match mode {
        VerifyMode::Auto => parallel::eligible(
            plan,
            intent,
            routed,
            ams_verifier.is_some(),
            bambu.is_some(),
            false,
        ),
        #[cfg(test)]
        VerifyMode::ForceSerial => false,
        #[cfg(test)]
        VerifyMode::ForceParallel => parallel::eligible(
            plan,
            intent,
            routed,
            ams_verifier.is_some(),
            bambu.is_some(),
            true,
        ),
    };
    if try_parallel {
        match parallel::read_bounded(&mut program, cancel)? {
            Ok(raw) => {
                let outcome = parallel::verify_raw_parallel(
                    &raw,
                    plan,
                    intent,
                    &alternation,
                    prime_exclusion,
                    outer_sheen_cap,
                    filament_area,
                    initial_position,
                    &mut lifecycle,
                    &mut bambu,
                    &mut support_grid,
                    &mut replay,
                    cancel,
                )?;
                cooling_slowed_layers = outcome.cooling_slowed_layers;
                minimum_cooling_scale = outcome.minimum_cooling_scale;
                flow_limited_segments = outcome.flow_limited_segments;
                deposition_segments = outcome.deposition_segments;
                travel_segments = outcome.travel_segments;
                max_position_error_mm = outcome.max_position_error_mm;
                max_extrusion_error_mm = outcome.max_extrusion_error_mm;
                priming_filament_length_mm = outcome.priming_filament_length_mm;
                support_deposition_segments = outcome.support_deposition_segments;
                object_filament = outcome.object_filament;
                support_filament = outcome.support_filament;
                adhesion_deposition_segments = outcome.adhesion_deposition_segments;
                adhesion_filament = outcome.adhesion_filament;
                retraction_count = outcome.retraction_count;
                retracted_filament_mm = outcome.retracted_filament_mm;
                estimate = outcome.estimate;
                ran_parallel = true;
                cancelled(cancel)?;
                vclock.mark("decode");
            }
            Err(prefix) => {
                overflow_prefix = Some(prefix);
            }
        }
    }
    if !ran_parallel {
        // Wide part: a parser thread reads and decodes every line ahead of the
        // replay (decoding is a pure function of the line); the replay below
        // consumes them in order and raises a decode error only on a line it
        // decodes, exactly as before.
        let (sender, receiver) = std::sync::mpsc::sync_channel::<LineBatch>(PARSE_AHEAD_BATCHES);
        std::thread::scope(|scope| -> Result<(), ManufacturingError> {
            // Owned by this closure, so an early return drops it and the
            // parser's next send fails instead of blocking the scope's join.
            let receiver = receiver;
            if let Some(prefix) = overflow_prefix.take() {
                let chained = std::io::Cursor::new(prefix).chain(program);
                scope.spawn(move || parse_ahead(chained, routed, with_ticks, sender));
            } else {
                scope.spawn(move || parse_ahead(program, routed, with_ticks, sender));
            }
            let mut current = LineBatch::default();
            let mut at = 0usize;
            'lines: loop {
                while at == current.lines.len() {
                    if let Some(failure) = current.failure.take() {
                        return Err(failure);
                    }
                    match receiver.recv() {
                        Ok(next) => {
                            current = next;
                            at = 0;
                        }
                        Err(_) => break 'lines,
                    }
                }
                let parsed = &current.lines[at];
                at += 1;
                let line_index = parsed.index;
                let line = &current.text[parsed.start..parsed.end];
                cancelled(cancel)?;
                if max_line.is_some_and(|max| line.len() > max) {
                    return Err(failed(format!(
                        "program line {} exceeds the firmware command buffer",
                        line_index + 1
                    )));
                }
                if let Some(markers) = bambu.as_mut()
                    && markers.accept(line, line_index + 1)?
                {
                    continue;
                }
                // Declared lifecycle text (dialect commands, opaque block lines) is
                // matched exactly rather than decoded.
                if let Some(lc) = lifecycle.as_mut()
                    && setup_index == setup_len
                {
                    let item = if lc.in_start() {
                        lc.next_start()
                    } else if expected.peek().is_none() {
                        lc.next_end()
                    } else {
                        None
                    };
                    if let Some(lifecycle::Item::Text(text)) = item {
                        if text == line {
                            lc.pop();
                            lc.accepted_text(&mut state);
                            continue;
                        }
                        if line
                            .split_once(';')
                            .map_or(line, |(code, _)| code)
                            .trim()
                            .is_empty()
                        {
                            continue;
                        }
                        return Err(failed(format!(
                            "program line {}: expected declared lifecycle command {text:?}",
                            line_index + 1
                        )));
                    }
                }
                // Single-nozzle Bambu AMS switch and prime-tower sequences are
                // independently decoded by `ams_verifier` before body motion parsing.
                if let Some(ams) = ams_verifier.as_mut()
                    && setup_index == setup_len
                    && lifecycle.as_mut().is_none_or(|lc| !lc.in_start())
                {
                    if !ams.pending() {
                        let pending_ams = match expected.peek() {
                            Some(Ok(expected::Action::AmsTowerFrame { layer, slot })) => {
                                let (layer, slot) = (*layer, *slot);
                                bambu
                                    .as_ref()
                                    .is_none_or(|m| m.before_layer_motion(layer).is_ok())
                                    .then_some((true, 0u8, slot, layer, 0usize))
                            }
                            Some(Ok(expected::Action::AmsSwitch {
                                from,
                                to,
                                layer,
                                path_index,
                            })) => {
                                let (from, to, layer, path_index) =
                                    (*from, *to, *layer, *path_index);
                                bambu
                                    .as_ref()
                                    .is_none_or(|m| m.before_layer_motion(layer).is_ok())
                                    .then_some((false, from, to, layer, path_index))
                            }
                            _ => None,
                        };
                        if let Some((is_frame, from, to, layer, path_index)) = pending_ams {
                            let _ = expected.next();
                            let plan_layer = &plan.layers[layer as usize];
                            let z_mm = plan_layer.z_mm;
                            if is_frame {
                                ams.begin_tower_frame(layer, to, z_mm)?;
                            } else {
                                ams.begin_switch(from, to, layer, z_mm, plan_layer, path_index)?;
                            }
                        }
                    }
                    if ams.pending() {
                        ams.consume_line(
                            line,
                            line_index + 1,
                            &mut state,
                            &mut fan_state,
                            &mut max_z,
                        )?;
                        if !ams.pending() {
                            expected_e = 0.0;
                            accel_state = None;
                            first_wall_edge = None;
                            previous_wall_edge = None;
                            if let Some(sink) = replay.as_deref_mut() {
                                sink.set_active_tool(ams.active_slot());
                            }
                        }
                        continue;
                    }
                }
                let coordinate_ticks = parsed.ticks;
                let decoded = parsed.decoded.map_err(|reason| {
                    let shown: String = line.chars().take(96).collect();
                    failed(format!(
                        "program line {}: {reason}: {shown:?}",
                        line_index + 1
                    ))
                })?;
                let command_ticks = match coordinate_ticks {
                    [Some(x), Some(y), Some(z)] => Some([x, y, z]),
                    _ => None,
                };
                let Some(mut decoded) = decoded else { continue };
                if relative
                    && matches!(
                        decoded.command,
                        Command::Deposit | Command::Recovery | Command::Arc(_)
                    )
                    && let Some(delta) = decoded.fields[3]
                {
                    decoded.fields[3] = Some(relative_e8(state.extrusion, delta)?);
                }
                let top_before = max_z;
                if matches!(
                    decoded.command,
                    Command::Travel | Command::Deposit | Command::Arc(_)
                ) && let Some(z) = decoded.fields[2]
                {
                    max_z = max_z.max(z);
                }
                if let Some(estimate) = &mut estimate {
                    estimate.observe(&decoded, &state)?;
                }
                if let Some(time) = &mut time {
                    time.observe(
                        &decoded,
                        line,
                        &state,
                        route.as_ref().is_some_and(|r| r.pending()),
                    )?;
                }
                if setup_index < setup_len {
                    if decoded.command != setup[setup_index] {
                        return Err(failed(
                            "program must establish G21, G90, the extrusion mode and G92 E0 in order",
                        ));
                    }
                    setup_index += 1;
                    continue;
                }
                if let Some(routed) = &mut route {
                    if !routed.pending() && !routed.done() {
                        if let Some(Ok(expected::Action::BeginTool { layer, tool })) =
                            expected.peek()
                        {
                            let (layer, tool) = (*layer, *tool);
                            expected.next();
                            routed.begin_group(layer, tool, &state, expected_e)?;
                        } else if expected.peek().is_none() {
                            routed.begin_finish(&state, expected_e)?;
                        }
                    }
                    if routed.pending() {
                        routed.consume(
                            &decoded,
                            &mut state,
                            intent,
                            (line_index + 1) as u32,
                            replay.as_deref_mut(),
                        )?;
                        expected_e = routed.expected_e;
                        continue;
                    }
                }
                let filament_area = route.as_ref().map_or_else(
                    || {
                        ams_verifier
                            .as_ref()
                            .map_or(filament_area, ams::AmsVerifier::active_filament_area)
                    },
                    routing::RouteState::filament_area,
                );
                if let (Some(job), Some(lc)) = (job, lifecycle.as_mut()) {
                    let item = if lc.in_start() {
                        lc.next_start()
                    } else if expected.peek().is_none() {
                        Some(
                            lc.next_end()
                                .ok_or_else(|| failed("extra command after shutdown"))?,
                        )
                    } else {
                        None
                    };
                    if let Some(item) = item {
                        let kind = match item {
                            lifecycle::Item::PrimeTravel => 0,
                            lifecycle::Item::PrimeLine => 1,
                            lifecycle::Item::Lift => 2,
                            lifecycle::Item::ParkXy => 3,
                            lifecycle::Item::Text(_) | lifecycle::Item::Applied(_) => {
                                return Err(failed(format!(
                                    "program line {}: command differs from the declared lifecycle step",
                                    line_index + 1
                                )));
                            }
                        };
                        lc.check_motion(kind, &state)?;
                        lc.pop();
                        let operation = match kind {
                            0 => Lifecycle::Motion(
                                job.prime_start_mm,
                                recipe.travel_speed_mm_s,
                                None,
                            ),
                            1 => Lifecycle::Motion(
                                job.prime_end_mm,
                                job.prime_speed_mm_s,
                                Some(job.prime_filament_length_mm),
                            ),
                            2 => {
                                let last = state
                                    .position
                                    .ok_or_else(|| failed("park from an unknown position"))?;
                                let height = (top_before.max(last[2]) + job.park_clearance_mm)
                                    .min(printer.build_envelope.max[2]);
                                let lift = project_xyz6_point_mm([last[0], last[1], height])?;
                                if lift[2] <= last[2]
                                    || lift[2] <= top_before
                                    || decoded.fields[0] != Some(last[0])
                                    || decoded.fields[1] != Some(last[1])
                                {
                                    return Err(failed(
                                        "final lift must be vertical and clear the highest emitted Z",
                                    ));
                                }
                                lc.lift_z = Some(lift[2]);
                                Lifecycle::Motion(lift, recipe.travel_speed_mm_s, None)
                            }
                            _ => {
                                let z =
                                    lc.lift_z.ok_or_else(|| failed("XY park without a lift"))?;
                                if decoded.fields[2] != Some(z) {
                                    return Err(failed("final XY park must preserve clearance Z"));
                                }
                                Lifecycle::Motion(
                                    [job.park_xy_mm[0], job.park_xy_mm[1], z],
                                    recipe.travel_speed_mm_s,
                                    None,
                                )
                            }
                        };
                        let (position_error, extrusion_error) = inspect_lifecycle(
                            &decoded,
                            operation,
                            intent,
                            &mut state,
                            (line_index + 1) as u32,
                            replay.as_deref_mut(),
                            prime_exclusion,
                        )?;
                        max_position_error_mm = max_position_error_mm.max(position_error);
                        max_extrusion_error_mm = max_extrusion_error_mm.max(extrusion_error);
                        if kind == 1 {
                            priming_filament_length_mm = state.extrusion;
                            expected_e = job.prime_filament_length_mm;
                            if let Some(ams) = ams_verifier.as_mut() {
                                ams.record_prime(priming_filament_length_mm);
                            }
                        }
                        if command_ticks.is_some() {
                            prior_grid_position = command_ticks;
                        }
                        continue;
                    }
                }
                // A G2/G3 replays as the planned run's edges: each a virtual G1 at
                // the planned point, checked on the decoded arc, with arc-length E.
                let mut arc_replay = match decoded.command {
                    Command::Arc(clockwise) => {
                        Some(ArcReplay::new(&decoded, clockwise, &state, intent)?)
                    }
                    _ => None,
                };
                loop {
                    let Some(action) = expected.next() else {
                        return Err(failed("extra command after final normalized motion"));
                    };
                    let (
                        target,
                        source,
                        source_tool,
                        layer_index,
                        deposition_kind,
                        association,
                        closes_wall,
                        run_start,
                    ) = match action? {
                        expected::Action::BeginTool { .. } => {
                            return Err(failed("unconsumed routed tool boundary"));
                        }
                        expected::Action::AmsTowerFrame { .. }
                        | expected::Action::AmsSwitch { .. } => {
                            return Err(failed(
                                "unconsumed Bambu AMS switch or prime-tower boundary",
                            ));
                        }
                        expected::Action::Fan(pwm) => {
                            if decoded.command != Command::Fan
                                || decoded.fields[5] != Some(f64::from(pwm))
                            {
                                return Err(failed("missing or mutated process cooling state"));
                            }
                            fan_state = Some(pwm);
                            continue 'lines;
                        }
                        expected::Action::Acceleration(accel) => {
                            let max_accel = job
                                .and_then(|j| j.timing_model.as_ref())
                                .map_or(500_000.0, |m| m.acceleration_mm_s2);
                            if decoded.command != Command::Acceleration
                                || decoded.fields[5] != Some(f64::from(accel))
                                || f64::from(accel) > max_accel
                            {
                                return Err(failed(
                                    "missing, mutated or out-of-bounds role acceleration command",
                                ));
                            }
                            accel_state = Some(accel);
                            continue 'lines;
                        }
                        expected::Action::NozzleTarget(target) => {
                            if decoded.command != Command::NozzleOff
                                || decoded.fields[5] != Some(target)
                            {
                                return Err(failed("missing or mutated later-layer nozzle target"));
                            }
                            continue 'lines;
                        }
                        expected::Action::BedTarget(target) => {
                            if decoded.command != Command::BedOff
                                || decoded.fields[5] != Some(target)
                            {
                                return Err(failed("missing or mutated later-layer bed target"));
                            }
                            continue 'lines;
                        }
                        expected::Action::DisplayMessage { pause_index } => {
                            let pause = &recipe.layer_pauses[pause_index];
                            if let Some(markers) = &bambu {
                                markers.before_layer_motion(pause.layer_index)?;
                            }
                            verify_display_message_line(&decoded, line, pause)?;
                            continue 'lines;
                        }
                        expected::Action::LayerPause { pause_index } => {
                            let pause = &recipe.layer_pauses[pause_index];
                            if let Some(markers) = &bambu {
                                markers.before_layer_motion(pause.layer_index)?;
                            }
                            verify_layer_pause_command(
                                &decoded,
                                printer.capabilities.output_dialect,
                                pause,
                            )?;
                            continue 'lines;
                        }
                        expected::Action::Recovery {
                            retract,
                            layer,
                            speed_role: role,
                            wipe_target,
                            expected_moves,
                        } => {
                            let RetractionPolicy::Enabled {
                                distance_mm,
                                speed_mm_s,
                                ..
                            } = recipe.process.retraction
                            else {
                                return Err(failed(
                                    "stationary extrusion without enabled retraction",
                                ));
                            };
                            let command_ok = if let Some(wp) = wipe_target {
                                if decoded.command != Command::Deposit {
                                    false
                                } else {
                                    let pos = [
                                        decoded.fields[0].unwrap(),
                                        decoded.fields[1].unwrap(),
                                        decoded.fields[2].unwrap(),
                                    ];
                                    (0..3).all(|axis| {
                                        project_xyz6_coordinate_mm(wp[axis])
                                            .is_ok_and(|p| pos[axis] == p)
                                            && pos[axis] >= printer.build_envelope.min[axis]
                                            && pos[axis] <= printer.build_envelope.max[axis]
                                    })
                                }
                            } else {
                                decoded.command == Command::Recovery
                            };
                            if !command_ok
                                || state.position.is_none()
                                || retract == retracted_endpoint.is_some()
                            {
                                return Err(failed(
                                    "missing, reordered or nonstationary retraction/recovery",
                                ));
                            }
                            let fan_blend = match cooling.filter(|(index, _)| *index == layer) {
                                Some((_, c)) => c.fan_blend,
                                None => {
                                    speeds::layer_cooling(
                                        intent,
                                        &plan.layers[layer as usize],
                                        layer,
                                    )?
                                    .fan_blend
                                }
                            };
                            let pwm = speeds::path_fan_pwm(&recipe.process, role, layer, fan_blend);
                            if fan_state != Some(pwm)
                                || (!retract && recovery_moves != expected_moves)
                            {
                                return Err(failed(
                                    "recovery without required queued fan or complete travel/hop sequence",
                                ));
                            }
                            let next_e = decoded.fields[3].unwrap();
                            let feed = decoded.fields[4].unwrap();
                            let delta = next_e - state.extrusion;
                            let desired = if retract { -distance_mm } else { distance_mm };
                            let wanted_e = if retract {
                                expected_e - distance_mm
                            } else {
                                expected_e
                            };
                            if (next_e - wanted_e).abs() > E_HALF_STEP + arithmetic_slack(wanted_e)
                                || (delta - desired).abs()
                                    > 2.0 * E_HALF_STEP + arithmetic_slack(expected_e)
                                || (!retract && retracted_endpoint != Some(next_e))
                                || (retract && delta >= 0.0)
                                || (!retract && delta <= 0.0)
                                || (feed - speed_mm_s * 60.0).abs()
                                    > F_HALF_STEP + arithmetic_slack(feed)
                                || feed <= 0.0
                                || feed / 60.0 > printer.max_travel_feed_mm_s + F_HALF_STEP / 60.0
                            {
                                return Err(failed(
                                    "actual retraction distance, recovery or feed differs from policy",
                                ));
                            }
                            max_extrusion_error_mm = max_extrusion_error_mm
                                .max((next_e - wanted_e).abs())
                                .max((delta - desired).abs());
                            if retract {
                                recovery_moves = 0;
                                expected_recovery_moves = expected_moves;
                                retraction_count = count_event(retraction_count)?;
                                retracted_filament_mm -= delta;
                            }
                            retracted_endpoint = if retract { Some(state.extrusion) } else { None };
                            if wipe_target.is_some() {
                                state.position = Some([
                                    decoded.fields[0].unwrap(),
                                    decoded.fields[1].unwrap(),
                                    decoded.fields[2].unwrap(),
                                ]);
                            }
                            state.extrusion = next_e;
                            if let Some(sink) = replay.as_deref_mut() {
                                sink.push(
                                    state.position.unwrap(),
                                    next_e,
                                    feed,
                                    (line_index + 1) as u32,
                                    layer,
                                    if retract { 11 } else { 12 },
                                )?;
                            }
                            continue 'lines;
                        }
                        expected::Action::Move {
                            target,
                            tool,
                            source,
                            layer,
                            role,
                            speed_role,
                            association,
                            closes_wall,
                            arc,
                            connector,
                        } => (
                            target,
                            source,
                            tool,
                            layer,
                            (role, speed_role, connector),
                            association,
                            closes_wall,
                            arc,
                        ),
                    };
                    let (deposition_kind, move_speed_role, connector) = deposition_kind;
                    let (decoded, arc_segment) = match arc_replay.as_mut() {
                        Some(replay) => {
                            let (virtual_move, segment) = replay.step(target, source, run_start)?;
                            (virtual_move, Some(segment))
                        }
                        None => (decoded, None),
                    };
                    let grid_position = if arc_replay.as_ref().is_some_and(|arc| !arc.done()) {
                        command_ticks.map(|[_, _, z]| grid::virtual_arc_xyz6(target, z))
                    } else {
                        command_ticks
                    };
                    if let Some(markers) = &bambu {
                        markers.before_layer_motion(layer_index)?;
                    }
                    if layer_index != volume_layer {
                        verify_region_volume(
                            &plan.layers[volume_layer as usize],
                            layer_nominal_volume,
                            layer_support_volume,
                        )?;
                        for skipped in volume_layer + 1..layer_index {
                            verify_region_volume(&plan.layers[skipped as usize], 0.0, 0.0)?;
                        }
                        volume_layer = layer_index;
                        layer_nominal_volume = 0.0;
                        layer_support_volume = 0.0;
                    }
                    let process = intent.process_for_tool(source_tool)?;
                    if cooling.is_none_or(|(index, _)| index != layer_index) {
                        let layer = speeds::layer_cooling(
                            intent,
                            &plan.layers[layer_index as usize],
                            layer_index,
                        )?;
                        if layer.slowed() {
                            cooling_slowed_layers = count_event(cooling_slowed_layers)?;
                            minimum_cooling_scale = minimum_cooling_scale.min(layer.scale);
                        }
                        cooling = Some((layer_index, layer));
                    }
                    let layer_cooling = cooling.map_or(speeds::LayerCooling::NONE, |(_, c)| c);
                    let wanted_fan = speeds::edge_fan_pwm(
                        process.policy,
                        move_speed_role,
                        layer_index,
                        layer_cooling.fan_blend,
                        association.map_or(0, |a| a.overhang_band),
                    );
                    if fan_state != Some(wanted_fan) {
                        return Err(failed(
                            "motion without independently decoded queued process fan state",
                        ));
                    }
                    if route.is_none()
                        && let Some(accels) = &recipe.role_accelerations
                    {
                        let wanted_accel = if source.is_some() {
                            let exposed = association.is_some_and(|a| a.exposed);
                            accels
                                .for_role(move_speed_role, exposed, layer_index)
                                .round() as u32
                        } else {
                            accels.travel_mm_s2.round() as u32
                        };
                        if accel_state != Some(wanted_accel) {
                            return Err(failed(
                                "motion without independently decoded queued role acceleration",
                            ));
                        }
                    }
                    let required_command = if source.is_some() {
                        Command::Deposit
                    } else {
                        Command::Travel
                    };
                    if decoded.command != required_command {
                        return Err(failed(
                            "command kind or mode does not match normalized motion",
                        ));
                    }
                    // decode's exact field masks establish these values, not firmware defaults.
                    let position = [
                        decoded.fields[0].ok_or_else(|| failed("missing X"))?,
                        decoded.fields[1].ok_or_else(|| failed("missing Y"))?,
                        decoded.fields[2].ok_or_else(|| failed("missing Z"))?,
                    ];
                    if let Some(routed) = &route {
                        routed.check_motion(
                            state
                                .position
                                .ok_or_else(|| failed("routed motion before native home"))?,
                            position,
                            intent,
                        )?;
                    }
                    for axis in 0..3 {
                        // Independent parsing admits at most six decimal places. Compare
                        // that decoded number with this output contract's projection,
                        // not raw-plan ±half-step (which admits the wrong tie neighbor).
                        // Both conversions are correctly rounded f64 values; physical
                        // decimal enclosure remains the shared proof operand, not extra
                        // permission to choose another encoded coordinate.
                        if position[axis] != project_xyz6_coordinate_mm(target[axis])? {
                            return Err(failed(
                                "command position differs from projected XYZ6 path",
                            ));
                        }
                        if position[axis] < printer.build_envelope.min[axis]
                            || position[axis] > printer.build_envelope.max[axis]
                        {
                            return Err(failed(
                                "command position lies outside printer build envelope",
                            ));
                        }
                    }
                    if retracted_endpoint.is_some() && source.is_none() {
                        let previous = state
                            .position
                            .ok_or_else(|| failed("hop without known actual position"))?;
                        let RetractionPolicy::Enabled {
                            z_hop_mm,
                            z_hop_style,
                            ..
                        } = recipe.process.retraction
                        else {
                            unreachable!()
                        };
                        if z_hop_mm > 0.0 {
                            let last_move = expected_recovery_moves.saturating_sub(1);
                            let unsafe_hop = if recovery_moves == 0 {
                                let xy_ok = z_hop_style == ZHopStyle::Sloped
                                    || position[0..2] == previous[0..2];
                                !xy_ok
                                    || position[2] <= previous[2]
                                    || position[2] <= plan.layers[layer_index as usize].z_mm
                            } else if recovery_moves < last_move {
                                position[2] != previous[2]
                            } else if recovery_moves == last_move {
                                position[0..2] != previous[0..2] || position[2] >= previous[2]
                            } else {
                                true
                            };
                            if unsafe_hop {
                                return Err(failed(
                                    "actual travel hop lacks vertical clearance, constant elevated Z or stationary-XY landing",
                                ));
                            }
                        }
                        recovery_moves += 1;
                    }
                    max_position_error_mm = max_position_error_mm.max(distance(position, target));
                    let feed = decoded.fields[4].ok_or_else(|| failed("missing feed"))?;
                    let process_flow =
                        speeds::flow_factor(recipe, &process, deposition_kind, layer_index);
                    let effective_flow =
                        process_flow * association.and_then(|a| a.scarf_fraction).unwrap_or(1.0);
                    // The declared speed rule: role speed, the volumetric flow
                    // ceiling at this edge's width and the layer's cooling scale.
                    let mut process_speed = 0.0;
                    if let Some(association) = association {
                        let base = speeds::base_speed_mm_s(
                            recipe,
                            &process,
                            move_speed_role,
                            association.exposed,
                            layer_index,
                        )
                        .min(printer.max_print_feed_mm_s);
                        let edge_base = if route.is_some() {
                            base
                        } else {
                            speeds::overhang_edge_speed_mm_s(
                                base,
                                recipe.priority,
                                association.overhang_band,
                                recipe.process.minimum_print_speed_mm_s,
                            )
                        };
                        let (unslowed, limited) = speeds::flow_limited_speed_mm_s(
                            edge_base,
                            association.width,
                            association.physical_z[1] - association.physical_z[0],
                            process_flow,
                            process.max_volumetric_flow_mm3_s,
                            route.is_some(),
                        );
                        if limited {
                            flow_limited_segments = count_event(flow_limited_segments)?;
                        }
                        let cooled = layer_cooling
                            .speed_mm_s(unslowed, recipe.process.minimum_print_speed_mm_s);
                        process_speed = speeds::apply_outer_sheen_cap(
                            cooled,
                            deposition_kind,
                            association.exposed,
                            layer_index,
                            outer_sheen_cap,
                        );
                    }
                    let volume_per_mm = association.map_or(0.0, |association| {
                        let height = association.physical_z[1] - association.physical_z[0];
                        ((association.width - height) * height
                            + std::f64::consts::PI * (height * 0.5).powi(2))
                            * effective_flow
                    });
                    let expected_feed = 60.0
                        * if source.is_some() {
                            process_speed
                        } else {
                            recipe.travel_speed_mm_s
                        };
                    let feed_limit = if source.is_some() {
                        printer.max_print_feed_mm_s
                    } else {
                        printer.max_travel_feed_mm_s
                    };
                    if feed <= 0.0
                        || !expected_feed.is_finite()
                        || (feed - expected_feed).abs()
                            > F_HALF_STEP + arithmetic_slack(expected_feed)
                        || feed / 60.0
                            > feed_limit + F_HALF_STEP / 60.0 + arithmetic_slack(feed_limit)
                    {
                        return Err(failed(
                            "command feed violates expected speed or printer limit",
                        ));
                    }

                    if source.is_some() {
                        let from = state
                            .position
                            .ok_or_else(|| failed("deposition before positioning"))?;
                        let half = 0.5 * association.map_or(recipe.bead_width_mm, |a| a.width)
                            + arc_segment.map_or(0.0, |segment| segment.sagitta);
                        bed_exclusion::check(&printer.bed_exclusions, from, position, half)?;
                    }
                    if let Some(source) = source {
                        let from = state
                            .position
                            .ok_or_else(|| failed("deposition before positioning"))?;
                        if matches!(
                            deposition_kind,
                            DepositionKind::BottomSkin
                                | DepositionKind::TopSkin
                                | DepositionKind::SolidFill
                                | DepositionKind::SparseFill
                        ) && !(deposition_kind == DepositionKind::SparseFill
                            && matches!(
                                recipe.sparse_infill,
                                SparseInfillPolicy::Gyroid
                                    | SparseInfillPolicy::CrossHatch
                                    | SparseInfillPolicy::Lightning
                                    | SparseInfillPolicy::WebRoof { .. }
                            ))
                        {
                            let policy = if deposition_kind == DepositionKind::TopSkin {
                                recipe.top_skin_axis
                            } else {
                                recipe.rectilinear_axis
                            };
                            let course = *alternation
                                .get(layer_index as usize)
                                .ok_or_else(|| failed("deposition outside a planned layer"))?;
                            let mut fixed_axis = match policy {
                                RectilinearAxisPolicy::X => 1,
                                RectilinearAxisPolicy::Y => 0,
                                RectilinearAxisPolicy::AlternatingXY => {
                                    if course.is_multiple_of(2) { 1 } else { 0 }
                                }
                                RectilinearAxisPolicy::AlternatingYX => {
                                    if course.is_multiple_of(2) { 0 } else { 1 }
                                }
                            };
                            if deposition_kind == DepositionKind::SparseFill
                                && matches!(recipe.sparse_infill, SparseInfillPolicy::Grid)
                            {
                                fixed_axis = if from[0] == position[0] {
                                    0
                                } else if from[1] == position[1] || connector {
                                    1
                                } else {
                                    return Err(failed(
                                        "actual grid deposition must follow build X or Y",
                                    ));
                                };
                            }
                            if from[fixed_axis] != position[fixed_axis] && !connector {
                                return Err(failed(
                                    "actual ordinary deposition violates its authored axis policy",
                                ));
                            }
                        }
                        let length =
                            arc_segment.map_or_else(|| distance(from, position), |arc| arc.length);
                        if let Some(hardware) = &intent.hardware {
                            let radius = association.map_or(recipe.bead_width_mm, |a| a.width)
                                * 0.5
                                + arc_segment.map_or(0.0, |arc| arc.sagitta);
                            let actual = spiling_contracts::geometry::AabbMm {
                                min: [
                                    from[0].min(position[0]) - radius,
                                    from[1].min(position[1]) - radius,
                                    association.map_or_else(
                                        || from[2].min(position[2]) - recipe.layer_height_mm,
                                        |a| a.physical_z[0],
                                    ),
                                ],
                                max: [
                                    from[0].max(position[0]) + radius,
                                    from[1].max(position[1]) + radius,
                                    from[2].max(position[2]),
                                ],
                            };
                            hardware.admits_bounds(&actual).map_err(|e| failed(&e))?;
                        }
                        let nominal_length = distance(source, target);
                        let support = deposition_kind.is_support();
                        let adhesion = deposition_kind.is_adhesion();
                        if support {
                            layer_support_volume += nominal_length * volume_per_mm;
                        } else if deposition_kind.is_model() {
                            let planar_nominal =
                                if association.is_some_and(|a| a.scarf_fraction.is_some()) {
                                    (target[0] - source[0]).hypot(target[1] - source[1])
                                } else {
                                    nominal_length
                                };
                            layer_nominal_volume += planar_nominal * volume_per_mm;
                        }
                        if retracted_endpoint.is_some() {
                            return Err(failed("deposition before exact stationary recovery"));
                        }
                        let next_e =
                            decoded.fields[3].ok_or_else(|| failed("missing extrusion"))?;
                        let delta_e = next_e - state.extrusion;
                        // Independently decoded XYZ6 chord length owns constant-section
                        // extrusion. Source endpoints separately own positional fidelity.
                        let nominal_e = match (arc_segment, arc_replay.as_mut()) {
                            (Some(arc), Some(replay)) => {
                                let start = *replay.expected_start.get_or_insert(expected_e);
                                let total = start + arc.swept * volume_per_mm / filament_area;
                                let nominal = total - expected_e;
                                expected_e = total;
                                nominal
                            }
                            _ => {
                                let nominal = length * volume_per_mm / filament_area;
                                expected_e += nominal;
                                nominal
                            }
                        };
                        if !expected_e.is_finite()
                            || length <= 0.0
                            || nominal_length <= 0.0
                            || !nominal_e.is_finite()
                            || nominal_e <= 0.0
                            || delta_e <= 0.0
                        {
                            return Err(failed("zero-length, nonpositive or nonfinite deposition"));
                        }
                        let cumulative_error = (next_e - expected_e).abs();
                        let segment_error = (delta_e - nominal_e).abs();
                        max_extrusion_error_mm = max_extrusion_error_mm
                            .max(cumulative_error)
                            .max(segment_error);
                        if cumulative_error > E_HALF_STEP + arithmetic_slack(expected_e)
                            || segment_error > 2.0 * E_HALF_STEP + arithmetic_slack(expected_e)
                        {
                            return Err(failed(
                                "absolute or incremental extrusion differs from nominal volume",
                            ));
                        }
                        let association = association.ok_or_else(|| {
                            failed("deposition lost its local width/interval association")
                        })?;
                        // The minimum governs commanded moves: a whole arc, not the
                        // planned edges replayed along it.
                        if arc_segment.is_none()
                            && !program_coordinates::meets_minimum_command(length)
                        {
                            return Err(failed(
                                "deposition command is below the declared software minimum length",
                            ));
                        }
                        let length_error = (xyz_endpoint_error(from)?
                            + xyz_endpoint_error(position)?
                            + arithmetic_slack(length))
                        .next_up();
                        let extrusion_error = (e8_endpoint_error(next_e)
                            + e8_endpoint_error(state.extrusion)
                            + 2.0 * f64::EPSILON * delta_e.abs())
                        .next_up();
                        let bounds = program_coordinates::commanded_stadium_width_enclosure_mm(
                            length,
                            length_error,
                            delta_e,
                            extrusion_error,
                            filament_area,
                            association.physical_z[1] - association.physical_z[0],
                            effective_flow,
                        )?;
                        // Quantized E can give a width-equivalent value below height even
                        // for an admitted circular nominal target. Nominal geometry and the
                        // independent forward E volume check above own that model domain;
                        // keep the FULL actual algebraic interval for all checks below.
                        // The planned width must lie in the decoded interval widened by
                        // the E word's own rounding (half a step at each endpoint); only
                        // the remainder counts against the lateral command budget.
                        let represented =
                            program_coordinates::commanded_stadium_width_enclosure_mm(
                                length,
                                length_error,
                                delta_e,
                                // An E delta below one step can represent any width
                                // down to nearly zero; keep the interval positive.
                                (extrusion_error + 2.0 * E_HALF_STEP)
                                    .next_up()
                                    .min(delta_e.abs() * (1.0 - 1e-9)),
                                filament_area,
                                association.physical_z[1] - association.physical_z[0],
                                effective_flow,
                            )?;
                        let width_error = (represented[0] - association.width)
                            .max(association.width - represented[1])
                            .max(0.0);
                        // A bead's lateral error is in XY; its Z is enclosed by the
                        // bead height checks.
                        let lateral = |a: [f64; 3], b: [f64; 3]| {
                            let dx = a[0] - b[0];
                            let dy = a[1] - b[1];
                            (dx * dx + dy * dy).sqrt()
                        };
                        // An arc replays through its rounded I/J centre, which moves
                        // the decoded curve up to half a step on each axis on its own.
                        let centre_rounding = std::f64::consts::SQRT_2 * XYZ_HALF_STEP;
                        let center_error =
                            lateral(source, from).max(lateral(target, position)).max(
                                arc_segment
                                    .map_or(0.0, |arc| (arc.deviation - centre_rounding).max(0.0)),
                            );
                        // The E words must be able to represent a width inside the
                        // printer's limits.
                        if represented[1] < printer.deposition_limits.min_bead_width_mm
                            || represented[0] > printer.deposition_limits.max_bead_width_mm
                            || width_error + center_error
                                > program_coordinates::MAX_BEAD_COMMAND_LATERAL_ERROR_MM
                        {
                            return Err(failed(format!(
                                "decoded XYZ6/E8 nominal bead width exceeds its process or lateral command enclosure: width {} in [{}, {}], width error {}, centre error {}, length {}",
                                association.width,
                                bounds[0],
                                bounds[1],
                                width_error,
                                center_error,
                                length,
                            )));
                        }
                        if let Some(grid) = &mut support_grid
                            && !deposition_kind.is_ironing()
                            && !association.scarf_tail
                        {
                            grid.record(grid::RoadInput {
                                layer: layer_index,
                                line: line_index + 1,
                                path: association.path,
                                role: deposition_kind,
                                from: prior_grid_position.ok_or_else(|| {
                                    failed("no decoded starting XYZ6 coordinates for deposition")
                                })?,
                                to: grid_position.ok_or_else(|| {
                                    failed("no decoded ending XYZ6 coordinates for deposition")
                                })?,
                                physical_z: association.physical_z,
                                maximum_width_mm: bounds[1].max(association.width),
                                minimum_width_mm: bounds[0].min(association.width),
                                length_upper_mm: (length + length_error).next_up(),
                                arc_deviation_mm: arc_segment
                                    .map_or(0.0, |segment| segment.grid_deviation_mm),
                            })?;
                        }
                        if association.owner == Some(DepositionOwner::Wall)
                            && !association.scarf_tail
                        {
                            let edge = CommandedWallEdge {
                                width: represented,
                                length_lower: (length - length_error).next_down(),
                            };
                            if let Some(previous) = previous_wall_edge {
                                verify_wall_gradient(previous, edge)?;
                            }
                            let first = *first_wall_edge.get_or_insert(edge);
                            if closes_wall {
                                verify_wall_gradient(edge, first)?;
                            }
                            previous_wall_edge = Some(edge);
                        }
                        let speed = feed / 60.0;
                        let flow = delta_e * filament_area * speed / length;
                        // E deltas have two rounded endpoints; a segment's decoded length
                        // differs from its ideal by at most two XYZ rounding-vector norms.
                        let position_delta_bound =
                            2.0 * 3.0_f64.sqrt() * XYZ_HALF_STEP + arithmetic_slack(nominal_length);
                        let rounding_flow_slack = (process.max_volumetric_flow_mm3_s
                            * position_delta_bound
                            + 2.0 * E_HALF_STEP * filament_area * speed)
                            / length
                            + volume_per_mm * F_HALF_STEP / 60.0;
                        if !flow.is_finite()
                            || !rounding_flow_slack.is_finite()
                            || flow
                                > process.max_volumetric_flow_mm3_s
                                    + rounding_flow_slack
                                    + arithmetic_slack(flow)
                        {
                            return Err(failed("decoded volumetric flow exceeds printer limit"));
                        }
                        if let Some(routed) = &mut route {
                            routed.record_model(
                                source_tool.ok_or_else(|| {
                                    failed("model deposition lost its source tool")
                                })?,
                                state.extrusion,
                                next_e,
                            )?;
                        }
                        state.extrusion = next_e;
                        if let Some(ams) = ams_verifier.as_mut() {
                            ams.record_deposition(deposition_kind, delta_e);
                        }
                        if support {
                            support_deposition_segments = count_event(support_deposition_segments)?;
                            support_filament += delta_e;
                        } else if adhesion {
                            adhesion_deposition_segments =
                                count_event(adhesion_deposition_segments)?;
                            adhesion_filament += delta_e;
                        } else {
                            deposition_segments = count_event(deposition_segments)?;
                            object_filament += delta_e;
                        }
                        if deposition_segments
                            .checked_add(support_deposition_segments)
                            .and_then(|n| n.checked_add(adhesion_deposition_segments))
                            .is_none()
                        {
                            return Err(failed(
                                "deposition segment count exceeds its u32 representation",
                            ));
                        }
                    } else {
                        // Every stored path has an explicit entry travel; wall continuity
                        // never crosses a travel, even if endpoints happen to coincide.
                        first_wall_edge = None;
                        previous_wall_edge = None;
                        travel_segments = count_event(travel_segments)?;
                    }
                    if let Some(sink) = replay.as_deref_mut() {
                        let kind = if source.is_none() {
                            0
                        } else {
                            match deposition_kind {
                                spiling_contracts::manufacturing::DepositionKind::Perimeter => 1,
                                spiling_contracts::manufacturing::DepositionKind::SolidFill => 2,
                                DepositionKind::BottomSkin => 3,
                                DepositionKind::TopSkin => 4,
                                DepositionKind::SparseFill => 5,
                                DepositionKind::Bridge => 8,
                                DepositionKind::Support => 9,
                                DepositionKind::SupportInterface => 10,
                                DepositionKind::SeparatorWall => 13,
                                // Non-model deposition without a model owner.
                                DepositionKind::Skirt
                                | DepositionKind::Brim
                                | DepositionKind::Ironing => 15,
                            }
                        };
                        sink.push_associated(
                            position,
                            state.extrusion,
                            feed,
                            (line_index + 1) as u32,
                            layer_index,
                            kind,
                            association,
                        )?;
                    }
                    state.position = Some(position);
                    prior_grid_position = grid_position;
                    if arc_replay.as_ref().is_none_or(ArcReplay::done) {
                        break;
                    }
                }
            }
            Ok(())
        })?;
        cancelled(cancel)?;
        vclock.mark("decode");
        let remaining = expected.next().transpose()?;
        if setup_index != setup_len
            || remaining.is_some()
            || deposition_segments + support_deposition_segments == 0
            || retracted_endpoint.is_some()
            || lifecycle.as_mut().is_some_and(|lc| !lc.done())
            || route.as_ref().is_some_and(|routed| !routed.done())
        {
            return Err(failed("program is missing setup or normalized motions"));
        }
        if let Some(lc) = &lifecycle {
            lc.check_shutdown()?;
        }
        if let Some(markers) = &bambu {
            markers.finish(plan.layers.len())?;
        }
        verify_region_volume(
            &plan.layers[volume_layer as usize],
            layer_nominal_volume,
            layer_support_volume,
        )?;
        for layer in plan.layers.iter().skip(volume_layer as usize + 1) {
            verify_region_volume(layer, 0.0, 0.0)?;
        }
    }
    adhesion::verify(plan, recipe, cancel)?;
    // The support grid's ancestry and clearance replay and the remaining
    // geometry checks read the same decoded plan and nothing of each other,
    // so they run concurrently; errors still report in this fixed order.
    let working_set = crate::working_set::current();
    let (grid_checked, geometry_checked) = rayon::join(
        || {
            crate::working_set::scope(working_set, || {
                let mut work = 0usize;
                let mut clock = crate::timing::Clock::new("verifier.grid");
                let receipt = match support_grid {
                    Some(grid) => {
                        grid.verify_ancestry(plan, recipe, &mut work, cancel)?;
                        clock.mark("ancestry");
                        let receipt = grid.verify(&mut work, cancel)?;
                        clock.mark("clearance");
                        Some(receipt)
                    }
                    None => None,
                };
                Ok::<_, ManufacturingError>((receipt, work))
            })
        },
        || {
            // Each remaining check reads only the decoded plan, so they run
            // concurrently with their own workspaces; errors still report in
            // this fixed order.
            type Check<'c> = (
                &'static str,
                Box<
                    dyn Fn(
                            &mut usize,
                            &mut crate::planner::support::AnchorWorkspace,
                        ) -> Result<(), ManufacturingError>
                        + Sync
                        + 'c,
                >,
            );
            let checks: Vec<Check<'_>> = vec![
                (
                    "two_axis_sparse",
                    Box::new(|work, anchors| {
                        interfaces::verify_two_axis_sparse(plan, recipe, work, anchors, cancel)
                    }),
                ),
                (
                    "gyroid",
                    Box::new(|work, anchors| gyroid::verify(plan, recipe, work, anchors, cancel)),
                ),
                (
                    "non_crossing_infill",
                    Box::new(|work, _| infill::verify(plan, recipe, work, cancel)),
                ),
                (
                    "cathedral",
                    Box::new(|work, anchors| {
                        cathedral::verify(plan, recipe, work, anchors, cancel)
                    }),
                ),
                (
                    "connectors",
                    Box::new(|work, _| connectors::verify(plan, work, cancel)),
                ),
                (
                    "projected_byte_geometry",
                    Box::new(|work, anchors| {
                        interfaces::verify_projected_byte_geometry(
                            plan, recipe, work, anchors, cancel,
                        )
                    }),
                ),
                (
                    "diaphragms",
                    Box::new(|work, anchors| {
                        let mut plate_contacts = Vec::new();
                        diaphragms::verify(plan, recipe, work, anchors, &mut plate_contacts, cancel)
                    }),
                ),
                (
                    "skin_bridges",
                    Box::new(|work, anchors| {
                        skin_bridges::verify(plan, recipe, &alternation, work, anchors, cancel)
                    }),
                ),
                (
                    "skin_commands",
                    Box::new(|work, anchors| {
                        skin_commands::verify(plan, recipe, &alternation, work, anchors, cancel)
                    }),
                ),
                (
                    "construction",
                    Box::new(|work, _| construction::verify(plan, work, cancel)),
                ),
                (
                    "joins",
                    Box::new(|work, _| joins::verify(plan, intent, &alternation, work, cancel)),
                ),
                // After row construction, so a missing or shifted row reports as such.
                (
                    "bridge_split",
                    Box::new(|work, anchors| {
                        bridge_split::verify(plan, recipe, work, anchors, cancel)
                    }),
                ),
            ];
            let traced = std::env::var_os("SPILING_TRACE_SLICE_PHASES").is_some();
            let results: Vec<Result<usize, ManufacturingError>> = {
                use rayon::prelude::*;
                checks
                    .par_iter()
                    .map(|(name, check)| {
                        crate::working_set::scope(working_set, || {
                            let started = std::time::Instant::now();
                            let mut work = 0usize;
                            let mut anchors = crate::planner::support::AnchorWorkspace::default();
                            let result = check(&mut work, &mut anchors).map(|()| work);
                            if traced {
                                eprintln!(
                                    "{}",
                                    serde_json::json!({
                                        "event": "slice_phase", "scope": "verifier.check",
                                        "phase": name, "seconds": started.elapsed().as_secs_f64(),
                                    })
                                );
                            }
                            result
                        })
                    })
                    .collect()
            };
            let mut geometry_work = 0usize;
            for result in results {
                geometry_work = geometry_work.saturating_add(result?);
            }
            Ok::<_, ManufacturingError>(geometry_work)
        },
    );
    let (clearance_receipt, _) = grid_checked?;
    geometry_checked?;
    vclock.mark("geometry_checks");
    let routing = if let Some(routed) = &mut route {
        travel_segments += routed.travel_segments;
        retraction_count += routed.retraction_count;
        retracted_filament_mm += routed.retracted_filament_mm;
        max_position_error_mm = max_position_error_mm.max(routed.max_position_error_mm);
        max_extrusion_error_mm = max_extrusion_error_mm.max(routed.max_extrusion_error_mm);
        let report = routed.report()?;
        object_filament = report
            .tools
            .iter()
            .map(|tool| tool.model_filament_length_mm)
            .sum();
        priming_filament_length_mm = report
            .tools
            .iter()
            .map(|tool| tool.waste_filament_length_mm)
            .sum();
        Some(report)
    } else {
        None
    };
    let ams = ams_verifier.map(ams::AmsVerifier::finish).transpose()?;
    let deposited_volume_mm3 = if let Some(routed) = routing.as_ref() {
        routed.tools.iter().map(|tool| tool.model_volume_mm3).sum()
    } else if let (Some(ams_rep), Some(job_ams)) =
        (ams.as_ref(), job.and_then(SingleExtruderJob::bambu_ams))
    {
        ams_rep
            .slots
            .iter()
            .zip(&job_ams.slots)
            .map(|(a, s)| a.model_filament_length_mm * s.filament_area_mm2())
            .sum()
    } else {
        object_filament * filament_area
    };
    let support_deposited_volume_mm3 = if let (Some(ams_rep), Some(job_ams)) =
        (ams.as_ref(), job.and_then(SingleExtruderJob::bambu_ams))
    {
        ams_rep
            .slots
            .iter()
            .zip(&job_ams.slots)
            .map(|(a, s)| a.support_filament_length_mm * s.filament_area_mm2())
            .sum()
    } else {
        support_filament * filament_area
    };
    if !deposited_volume_mm3.is_finite() || !support_deposited_volume_mm3.is_finite() {
        return Err(failed("decoded deposited volume is nonfinite"));
    }
    let mut report = VerificationReport {
        job_time: time.map(cost::JobTimeBuilder::finish).transpose()?,
        layer_height: LayerHeightAssessment::from_plan(intent, &plan.layers)?,
        verified: true,
        coverage: vec![
            format!(
                "Native BREP plan authority: pinned kernel, source identity and imported entity tolerances; query zone={} mm, intersection={} mm, approximation={} mm. Program/process bytes independently decoded.",
                spiling_geometry::KERNEL_ZONE_TOLERANCE_MM,
                spiling_geometry::KERNEL_INTERSECTION_TOLERANCE_MM,
                spiling_geometry::KERNEL_APPROXIMATION_TOLERANCE_MM,
            ),
            "Independent decoding of actual bytes; required ordered workflow, strict millimetre/absolute XYZ/E modes and lifecycle/object command field masks".into(),
            "Ordered travel/deposition completeness; XYZ3 <=0.0005 mm/axis, E6 <=0.0000005 mm absolute / 0.000001 mm delta, F1 <=0.05 mm/min; scale-aware floating roundoff only".into(),
            "Command-space build envelope, explicit feeds, printer speed and nominal volumetric flow limits".into(),
            "Authored ordinary hatch axis at actual scheduled layer index in the XYZ6 build/command frame (Bridge/support excluded); explicit Grid two-axis and Cathedral room construction; immutable closed-wall seam policy and deterministic projected tie ordering".into(),
            "Rounded nominal bead area (width-height)*height + pi*(height/2)^2, explicit flow multiplier and actual decoded extrusion totals".into(),
            "Actual XYZ3 minimum deposition length and independently inverted XYZ3/E6 nominal-width/process/lateral enclosures; continuing immutable-wall width gradient, including closed seams".into(),
            "True scheduled layer thickness, first-layer and bridge speed/flow overrides, actual queued cooling PWM and separate object/support deposited material".into(),
            "Support roots (when present): matched actual XYZ6 bed, preceding support or established earlier-part capsules; separated lower contacts without source requery".into(),
            "Permanent plate coverage (when present): source permission/winner, exact slab/layer/region bijection, separate area, actual XYZ6 whole-line raw-extent/protected-hole coverage and no ordinary duplicate material".into(),
            "Permanent plate support (when present): actual base/later intervals and first upper landing use direct lower strokes/genuine Bridge; separate exterior/hole-wall attachment and order are checked without temporary-support substitution".into(),
            "Mixed skin bridges: demanded regional terminal, actual XYZ6 transition/domains/holes, minimal nominal join, whole-stroke lower anchors, charged joint overlap and per-event ownership; no duplicate extrusion".into(),
            if plan.functional_material_frame.is_some() {
                "Functional Region/Base: complete stock/bead ownership, pure depth and solid root/landing/cover scopes; local same-material parents and collar overlap. Sparse parents: source-qualified walls and complete solid/sparse row inventories".into()
            } else if plan.material_domains.is_empty() {
                "No source-bound surface material construction".into()
            } else {
                "Source-bound physical shell/solid backing/core: complete nominal bead ownership, protected voids, disjoint intended volumes and independent interval clearance from neighboring material domains".into()
            },
            "Minimum skin commands: complete original required interval, same-row minimum-only construction, captured ordinary winner/source/holes and actual final-stroke bijection; added volume is stroke-derived, not enlarged mandatory area".into(),
            "Conditional stationary E-only retraction, declared distance/feed, bounded travel Z-hop and exact recovery; recovered extrusion is not deposited material".into(),
            if routing.is_some() { "Fixed-dual Marlin 2.1.2.5: explicit offsets and S1 logical/carriage frame, selection E0 epochs, per-feeder exact E8 debt, addressed heating/cooling waits, supported waste and both-hotend shutdown independently decoded".into() } else if let Some(job) = job { format!("{:?} lifecycle, {}+{} declared steps in order: homing before motion; modes, zero E, waited bed/nozzle before priming; lift {} mm above highest Z; XY park; shutdown", printer.capabilities.output_dialect, job.lifecycle.start.len(), job.lifecycle.end.len(), job.park_clearance_mm) } else { "Explicit diagnostic body-only workflow; no executable lifecycle".into() },
            if routing.is_some() { "Decoded per-tool model/waste filament and volume; full expected source reservation associations and conservative inactive-nozzle/carriage-prefix sweeps. No measured physical support or clearance claim".into() } else if job.is_some() { "Integral firmware Celsius targets; actual priming excluded from conservatively expanded whole-object XY ownership bounds, including coordinate serialization padding".into() } else { "Diagnostic workflow has no thermal or priming obligations".into() },
        ],
        limitations: vec![
            "SOFTWARE VALIDATION ONLY, NOT MACHINE READY; no physical printer support or printability certification".into(),
            "DEVELOPMENT native-first geometry: no independent original-STEP topology or material-embedding certification; native-kernel material reliance is not physical printability evidence".into(),
            "No physics, structural/mechanical or material deposition validation".into(),
            if routing.is_some() { "Only declared conservative coplanar-nozzle/carriage reservations checked; no physical tool geometry, homing trajectory or general fixture collision certification".into() } else { "No collisions or component/fixture clearance validation; component shapes are metadata only".into() },
            "No firmware behavior, execution, calibration or hardware accuracy validation".into(),
            "Homing path, thermal sensor truth, firmware configuration and calibration records are declared, not physically measured or certified".into(),
            if routing.is_some() { "Complete Marlin lifecycle/modal/wait/barrier semantics checked in software only".into() } else if job.is_some() { "Complete-job lifecycle/modal/wait/barrier semantics checked in software only; firmware acceptance follows the dialect's documented command set, not execution".into() } else { "Diagnostic body-only workflow: no homing or thermal waits; first commanded endpoint has unknown start".into() },
            "Generated supports/bridges are bounded software geometry/process only; no physical support certification or swept-bead guarantee".into(),
        ],
        deposition_segments,
        travel_segments,
        deposited_volume_mm3,
        filament_length_mm: object_filament,
        max_position_error_mm,
        max_extrusion_error_mm,
        lifecycle_motion_count: if routing.is_some() { 2 } else if job.is_some() { 4 } else { 0 },
        priming_filament_length_mm,
        support_deposition_segments,
        support_deposited_volume_mm3,
        support_filament_length_mm: support_filament,
        adhesion_deposition_segments,
        adhesion_filament_length_mm: adhesion_filament,
        retraction_count,
        retracted_filament_mm,
        routing,
        flow_limited_segments,
        cooling_slowed_layers,
        minimum_cooling_scale,
        estimated_seconds: estimate.map(cost::PrintTimeEstimate::finish).transpose()?,
        ams,
    };
    if let Some(clearance) = clearance_receipt {
        report.coverage.push(format!("Independent decoded support clearance: conservative 0.05 mm XYZ6 cells and symmetric Z gaps; {} shared support-edge cells, {} distinct local capsule pairs", clearance.shared_edge_cells, clearance.checked_pairs));
    }
    if let Some(ams_rep) = &report.ams {
        report.coverage.push(format!(
            "Single-nozzle Bambu AMS independently decoded: {} declared slots, {} mid-print M620/M621 switches, {:.2} mm chute flush, {} prime-tower layers ({:.2} mm)",
            ams_rep.slots.len(),
            ams_rep.change_count,
            ams_rep.total_flush_filament_length_mm,
            ams_rep.tower_layers,
            ams_rep.total_tower_filament_length_mm,
        ));
    }
    let mut unsupported_layers = 0usize;
    let mut largest_recorded_span = 0.0_f64;
    let mut omitted_wall_layers = 0usize;
    let mut omitted_wall_mm = 0.0_f64;
    let (mut widened_layers, mut widened_mm) = (0usize, 0.0_f64);
    let (mut thin_layers, mut thin_area_mm2) = (0usize, 0.0_f64);
    for layer in &plan.layers {
        cancelled(cancel)?;
        let span = layer.region_coverage.unsupported_overhang_mm;
        if span > 0.0 {
            unsupported_layers += 1;
            largest_recorded_span = largest_recorded_span.max(span);
        }
        let omitted = layer.region_coverage.support_omitted_wall_mm;
        if omitted > 0.0 {
            omitted_wall_layers += 1;
            omitted_wall_mm += omitted;
        }
        let widened = layer.region_coverage.thin_widened_mm;
        if widened > 0.0 {
            widened_layers += 1;
            widened_mm += widened;
        }
        let thin = layer.region_coverage.thin_omitted_area_mm2;
        if thin > 0.0 {
            thin_layers += 1;
            thin_area_mm2 += thin;
        }
    }
    if thin_layers > 0 {
        report.limitations.insert(0, format!("Features thinner than a quarter nozzle omitted on {thin_layers} layers; {thin_area_mm2:.4} mm2 of section area in total."));
    }
    if widened_layers > 0 {
        report.limitations.insert(0, format!("Wall beads widened to the narrowest admitted bead over thinner features on {widened_layers} layers; {widened_mm:.3} mm in total, depositing beyond the source boundary there."));
    }
    if omitted_wall_layers > 0 {
        report.limitations.insert(0, format!("Optional support wall omitted on {omitted_wall_layers} layers for command fitting or missing deposited roots; {omitted_wall_mm:.4} mm in total."));
    }
    if report.flow_limited_segments > 0 || report.cooling_slowed_layers > 0 {
        report.limitations.insert(0, format!("Speeds lowered to meet declared limits: {} deposition segments slowed to the volumetric flow ceiling; {} layers slowed to the minimum layer time {:.1} s (slowest at {:.0}% of its speed).", report.flow_limited_segments, report.cooling_slowed_layers, recipe.process.minimum_layer_time_s, report.minimum_cooling_scale * 100.0));
    }
    let adhesion = &plan.adhesion;
    if adhesion.skirt_loops_outside_envelope > 0 || adhesion.brim_loops_outside_envelope > 0 {
        report.limitations.insert(0, format!("Skirt/brim loops left out because they would leave the build envelope: {} skirt, {} brim.", adhesion.skirt_loops_outside_envelope, adhesion.brim_loops_outside_envelope));
    }
    if report.adhesion_deposition_segments > 0 {
        report.coverage.push(format!("Skirt {} / brim {} loops ({} islands) checked as non-model: clear of part/support beads, skirt at its distance, brim attached; no adhesion claim", adhesion.skirt_paths, adhesion.brim_paths, adhesion.brim_islands));
    }
    if unsupported_layers > 0 {
        report.limitations.insert(0, format!("Unsupported deposition reported on {unsupported_layers} layers where no verified support or bounded bridge covered the deposition; largest recorded span {largest_recorded_span:.3} mm. This is not an exact-location inventory or physical printability certification."));
    }
    if let (Some(job), Some(lc)) = (job, &lifecycle) {
        report.limitations.insert(0, lc.levelling_report().into());
        for (index, block) in lifecycle::block_limitations(job).into_iter().enumerate() {
            report.limitations.insert(index, block);
        }
    }
    report.validate()?;
    Ok(report)
}

/// The plan's interior selection must name this exact program and report.
pub(crate) fn validate_selection(
    plan: &NormalizedPrintPlan,
    program_digest: &[u8; 32],
    report: &VerificationReport,
) -> Result<(), ManufacturingError> {
    if let Some(selection) = &plan.interior_selection {
        selection.validate_current(&SourceHash::from_digest(program_digest), report)?;
    }
    Ok(())
}

mod diaphragms;
mod interfaces;
mod routing;
mod skin_bridges;
mod skin_commands;
/// Verified counts are u32 summary fields; their width is the only count
/// limit. The program itself is bounded by its byte format.
fn count_event(count: u32) -> Result<u32, ManufacturingError> {
    count
        .checked_add(1)
        .ok_or_else(|| failed("verified event count exceeds its u32 representation"))
}

mod cathedral;
#[cfg(test)]
mod tests;
