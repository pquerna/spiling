// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Non-speculative per-layer parallel independent replay verification.
//!
//! For standard single-tool non-arc programs that fit comfortably inside the
//! live working-set budget, raw program bytes are read once, sliced at exact
//! deterministic layer boundaries (1.00x total work, zero speculation), and
//! independently decoded and verified per layer-group in parallel on Rayon.
//! All counts, errors, `Road`s, and `SPLR v8` replay bytes are reduced in exact
//! ascending layer order so output matches the streaming verifier bit-for-bit.

use super::*;
use rayon::prelude::*;

/// Minimum layer count before parallel verification engages.
const MIN_PARALLEL_LAYERS: usize = 8;
/// Minimum total planned segments before parallel verification engages.
const MIN_PARALLEL_SEGMENTS: usize = 4_096;
/// Hard ceiling on buffered raw program bytes for parallel replay.
const MAX_PARALLEL_PROGRAM_BYTES: usize = 256 * 1024 * 1024;

/// A single non-blank, non-comment-only program line inside `raw`.
#[derive(Clone, Copy)]
struct LineSpan {
    start: u32,
    end: u32,
    /// Byte offset immediately after this line's `\n` (or `raw.len()`).
    next_byte: u32,
    /// 0-based line index in the program.
    line_index: u32,
}

/// Cursor over raw bytes matching [`ProgramLines`] line-splitting, `\r\n`
/// stripping, `MAX_LINE_BYTES`, `max_line`, and UTF-8 validation exactly.
struct ByteLines<'a> {
    raw: &'a [u8],
    pos: usize,
    index: usize,
}

impl<'a> ByteLines<'a> {
    fn new(raw: &'a [u8], pos: usize, index: usize) -> Self {
        Self { raw, pos, index }
    }

    fn next_line(
        &mut self,
        max_line: Option<usize>,
    ) -> Result<Option<(usize, usize, usize, &'a str)>, ManufacturingError> {
        if self.pos >= self.raw.len() {
            return Ok(None);
        }
        let start = self.pos;
        let line_index = self.index;
        self.index += 1;
        let search_end = (start + MAX_LINE_BYTES + 2).min(self.raw.len());
        let slice = &self.raw[start..search_end];
        let (content_end, next_pos) = match slice.iter().position(|&b| b == b'\n') {
            Some(rel) => {
                let mut end = start + rel;
                if end > start && self.raw[end - 1] == b'\r' {
                    end -= 1;
                }
                (end, start + rel + 1)
            }
            None => {
                if search_end < self.raw.len() {
                    return Err(ManufacturingError::new(
                        ManufacturingErrorCode::ResourceLimit,
                        format!("program line {} exceeds byte limit", line_index + 1),
                    ));
                }
                let end = search_end;
                (end, search_end)
            }
        };
        if content_end - start > MAX_LINE_BYTES {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::ResourceLimit,
                format!("program line {} exceeds byte limit", line_index + 1),
            ));
        }
        let line = std::str::from_utf8(&self.raw[start..content_end])
            .map_err(|_| failed(format!("program line {}: invalid UTF-8", line_index + 1)))?;
        if max_line.is_some_and(|max| line.len() > max) {
            return Err(failed(format!(
                "program line {} exceeds the firmware command buffer",
                line_index + 1
            )));
        }
        self.pos = next_pos;
        Ok(Some((line_index, start, content_end, line)))
    }
}

/// Summary of one planned layer's expected command stream.
struct LayerMeta {
    cmd_count: usize,
    starts_with_stop: bool,
    /// Per-deposition nominal E increments in exact order so the prefix sum
    /// reproduces the streaming verifier's sequential `f64` accumulation bit-for-bit.
    nominal_es: Vec<f64>,
    has_motion_event: bool,
}

/// Decoded state handed from parallel body verification back to `verify_reader`
/// for the shared post-decode checks and report assembly.
pub(super) struct ParallelDecodeOutcome {
    pub cooling_slowed_layers: u32,
    pub minimum_cooling_scale: f64,
    pub flow_limited_segments: u32,
    pub deposition_segments: u32,
    pub travel_segments: u32,
    pub max_position_error_mm: f64,
    pub max_extrusion_error_mm: f64,
    pub priming_filament_length_mm: f64,
    pub support_deposition_segments: u32,
    pub object_filament: f64,
    pub support_filament: f64,
    pub adhesion_deposition_segments: u32,
    pub adhesion_filament: f64,
    pub retraction_count: u32,
    pub retracted_filament_mm: f64,
    pub estimate: Option<cost::PrintTimeEstimate>,
}

/// Whether `verify_reader` can attempt the non-speculative parallel fast path.
pub(super) fn eligible(
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    routed: bool,
    has_ams: bool,
    has_bambu: bool,
    force_parallel: bool,
) -> bool {
    if routed || has_ams {
        return false;
    }
    let _ = has_bambu;
    if !force_parallel && plan.layers.len() < MIN_PARALLEL_LAYERS {
        return false;
    }
    let mut segments = 0usize;
    for layer in &plan.layers {
        for path in &layer.paths {
            segments = segments.saturating_add(path.points_mm.len().saturating_sub(1));
        }
    }
    if !force_parallel && segments < MIN_PARALLEL_SEGMENTS {
        return false;
    }
    let _ = intent;
    true
}

/// Try to read `program` into memory up to the working-set parallel byte cap.
/// Returns `Ok(raw)` if the entire stream fits, or `Err(prefix)` if the stream
/// exceeds the cap so the caller can chain `prefix` back into streaming replay.
pub(super) fn read_bounded(
    program: &mut impl BufRead,
    cancel: &AtomicBool,
) -> Result<Result<Vec<u8>, Vec<u8>>, ManufacturingError> {
    let cap = (crate::working_set::bytes() / 8)
        .min(MAX_PARALLEL_PROGRAM_BYTES)
        .min(MAX_MANUFACTURING_PROGRAM_BYTES as usize);
    let mut raw = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        cancelled(cancel)?;
        let n = program
            .read(&mut buf)
            .map_err(|e| failed(format!("program bytes could not be read: {e}")))?;
        if n == 0 {
            return Ok(Ok(raw));
        }
        if raw.len().saturating_add(n) > cap {
            raw.extend_from_slice(&buf[..n]);
            return Ok(Err(raw));
        }
        raw.extend_from_slice(&buf[..n]);
    }
}

type ScannedBodyLines = (Vec<LineSpan>, Vec<(usize, LineSpan)>);

/// Scan `&raw[body_start..]` across newline-aligned chunks in parallel to build
/// the exact sequence of non-blank, non-comment-only [`LineSpan`]s, separating
/// Bambu display markers (`M73`/`M991`) with their exact command-stream index
/// when `has_bambu` is true.
fn scan_body_lines(
    raw: &[u8],
    body_start: usize,
    body_line_start: usize,
    max_line: Option<usize>,
    has_bambu: bool,
    cancel: &AtomicBool,
) -> Result<ScannedBodyLines, ManufacturingError> {
    let tail = &raw[body_start..];
    if tail.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let chunks = rayon::current_num_threads().clamp(1, 16);
    let chunk_size = (tail.len() / chunks).max(64 * 1024);
    let mut bounds: Vec<(usize, usize)> = Vec::with_capacity(chunks + 1);
    let mut pos = body_start;
    while pos < raw.len() {
        let mut end = (pos + chunk_size).min(raw.len());
        if end < raw.len() {
            match raw[end..].iter().position(|&b| b == b'\n') {
                Some(rel) => end += rel + 1,
                None => end = raw.len(),
            }
        }
        bounds.push((pos, end));
        pos = end;
    }

    let working_set = crate::working_set::current();
    type ChunkScan = (Vec<LineSpan>, Vec<(usize, LineSpan)>, usize);
    let per_chunk: Vec<Result<ChunkScan, ManufacturingError>> = bounds
        .into_par_iter()
        .map(|(chunk_start, chunk_end)| {
            crate::working_set::scope(working_set, || {
                let mut spans = Vec::with_capacity((chunk_end - chunk_start) / 36 + 16);
                let mut markers = Vec::new();
                let mut cursor = ByteLines::new(&raw[..chunk_end], chunk_start, 0);
                let mut lines_seen = 0usize;
                while let Some((rel_idx, start, end, line)) = cursor.next_line(max_line)? {
                    if rel_idx & 4095 == 0 {
                        cancelled(cancel)?;
                    }
                    lines_seen = rel_idx + 1;
                    let code = line.split_once(';').map_or(line, |(c, _)| c).trim();
                    if !code.is_empty() {
                        let span = LineSpan {
                            start: start as u32,
                            end: end as u32,
                            next_byte: cursor.pos as u32,
                            line_index: rel_idx as u32,
                        };
                        if has_bambu
                            && code
                                .split_ascii_whitespace()
                                .next()
                                .is_some_and(|w| w.starts_with("M73") || w.starts_with("M991"))
                        {
                            markers.push((spans.len(), span));
                        } else {
                            spans.push(span);
                        }
                    }
                }
                Ok((spans, markers, lines_seen))
            })
        })
        .collect();

    let mut total_cmds = 0usize;
    let mut total_markers = 0usize;
    let mut results = Vec::with_capacity(per_chunk.len());
    for item in per_chunk {
        let (spans, markers, count) = item?;
        total_cmds += spans.len();
        total_markers += markers.len();
        results.push((spans, markers, count));
    }

    let mut all = Vec::with_capacity(total_cmds);
    let mut all_markers = Vec::with_capacity(total_markers);
    let mut line_base = body_line_start;
    for (mut spans, mut markers, count) in results {
        let base = line_base as u32;
        let cmd_base = all.len();
        for span in &mut spans {
            span.line_index += base;
        }
        for (cmd_idx, span) in &mut markers {
            *cmd_idx += cmd_base;
            span.line_index += base;
        }
        all.extend(spans);
        all_markers.extend(markers);
        line_base += count;
    }
    Ok((all, all_markers))
}

/// Extract the `E` decimal value from a `G1`, `G2`, or `G3` line without full
/// command verification (used only to compute exact cross-layer E8 prefix sums;
/// full syntax/field validation still runs on every line in `verify_group`).
#[inline]
fn extract_e_field(line: &str) -> Option<f64> {
    let code = line.split_once(';').map_or(line, |(c, _)| c).trim();
    if !(code.starts_with("G1") || code.starts_with("G2") || code.starts_with("G3")) {
        return None;
    }
    let rest = code.get(2..)?;
    if !rest.starts_with(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    for word in rest.split_ascii_whitespace() {
        if let Some(num) = word.strip_prefix('E') {
            return decimal(num, program_coordinates::PROGRAM_E_DECIMALS).ok();
        }
    }
    None
}

/// Compute exact per-layer starting `state.extrusion` values.
fn compute_layer_start_extrusion(
    raw: &[u8],
    cmd_lines: &[LineSpan],
    layer_ranges: &[(usize, usize)],
    relative: bool,
    initial_extrusion: f64,
    cancel: &AtomicBool,
) -> Result<Vec<f64>, ManufacturingError> {
    let n = layer_ranges.len();
    let mut starts = Vec::with_capacity(n);
    if relative {
        let scale = program_coordinates::PROGRAM_E_SCALE;
        let init_ticks = (initial_extrusion * scale).round() as i64;
        let working_set = crate::working_set::current();
        let deltas: Vec<Result<i64, ManufacturingError>> = layer_ranges
            .par_iter()
            .map(|&(s, e)| {
                crate::working_set::scope(working_set, || {
                    cancelled(cancel)?;
                    let mut sum = 0i64;
                    for span in &cmd_lines[s..e] {
                        let line =
                            std::str::from_utf8(&raw[span.start as usize..span.end as usize])
                                .expect("validated UTF-8");
                        if let Some(delta) = extract_e_field(line) {
                            let by = delta * scale;
                            if by.is_finite() && by.abs() < (1u64 << 52) as f64 {
                                sum = sum.saturating_add(by.round() as i64);
                            }
                        }
                    }
                    Ok(sum)
                })
            })
            .collect();
        let mut running = init_ticks;
        for delta in deltas {
            starts.push(running as f64 / scale);
            running = running.saturating_add(delta?);
        }
    } else {
        let mut current = initial_extrusion;
        for &(s, e) in layer_ranges {
            starts.push(current);
            for span in cmd_lines[s..e].iter().rev() {
                let line = std::str::from_utf8(&raw[span.start as usize..span.end as usize])
                    .expect("validated UTF-8");
                if let Some(val) = extract_e_field(line) {
                    current = val;
                    break;
                }
            }
        }
    }
    Ok(starts)
}

/// Output of verifying one stop-bounded layer group `start_layer..end_layer`.
struct GroupOutcome {
    cooling_slowed_layers: u32,
    minimum_cooling_scale: f64,
    flow_limited_segments: u32,
    deposition_segments: u32,
    travel_segments: u32,
    max_position_error_mm: f64,
    max_extrusion_error_mm: f64,
    max_z: f64,
    support_deposition_segments: u32,
    object_filament: f64,
    support_filament: f64,
    adhesion_deposition_segments: u32,
    adhesion_filament: f64,
    retraction_count: u32,
    retracted_filament_mm: f64,
    final_position: Option<[f64; 3]>,
    final_extrusion: f64,
    final_expected_e: f64,
    final_grid_position: Option<[i64; 3]>,
    estimate_seconds: f64,
    trailing_estimate: Option<cost::PrintTimeEstimate>,
    roads: Vec<grid::Road>,
    replay: Option<replay::ReplayChunk>,
}

struct GroupContext<'a> {
    raw: &'a [u8],
    cmd_lines: &'a [LineSpan],
    plan: &'a NormalizedPrintPlan,
    intent: &'a ManufacturingIntent,
    alternation: &'a [u32],
    coolings: &'a [speeds::LayerCooling],
    outer_sheen_cap: Option<f64>,
    filament_area: f64,
    relative: bool,
    with_ticks: bool,
    record_replay: bool,
    job: Option<&'a SingleExtruderJob>,
    cancel: &'a AtomicBool,
}

struct GroupStart {
    layer_range: std::ops::Range<usize>,
    cmd_range: std::ops::Range<usize>,
    entry: expected::LayerEntryState,
    start_position: Option<[f64; 3]>,
    start_grid_position: Option<[i64; 3]>,
    start_extrusion: f64,
    start_expected_e: f64,
    start_accel_mm_s2: f64,
    has_prior_replay_event: bool,
    is_last_group: bool,
}

/// Independently decode and verify one stop-bounded group of layers.
fn verify_group(
    ctx: &GroupContext<'_>,
    start: GroupStart,
    inherited_estimate: Option<cost::PrintTimeEstimate>,
) -> Result<GroupOutcome, ManufacturingError> {
    let recipe = &ctx.intent.recipe;
    let printer = &ctx.intent.printer;
    let first_layer = start.layer_range.start;
    let last_layer = start.layer_range.end;
    let mut expected = expected::Expected::for_layers(
        ctx.plan,
        ctx.intent,
        first_layer..last_layer,
        start.entry,
        Some((first_layer, ctx.coolings[first_layer])),
    );

    let mut state = MotionState {
        position: start.start_position,
        extrusion: start.start_extrusion,
    };
    let mut prior_grid_position = start.start_grid_position;
    let mut expected_e = start.start_expected_e;
    let mut fan_state = start.entry.fan;
    let mut accel_state = start.entry.active_accel;
    let mut retracted_endpoint: Option<f64> = None;
    let mut recovery_moves = 0u8;
    let mut expected_recovery_moves = 0u8;
    let mut first_wall_edge: Option<CommandedWallEdge> = None;
    let mut previous_wall_edge: Option<CommandedWallEdge> = None;

    let mut cooling_applied_layer: Option<u32> = None;
    let mut cooling_slowed_layers = 0u32;
    let mut minimum_cooling_scale = 1.0f64;
    let mut flow_limited_segments = 0u32;
    let mut deposition_segments = 0u32;
    let mut travel_segments = 0u32;
    let mut max_position_error_mm = 0.0f64;
    let mut max_extrusion_error_mm = 0.0f64;
    let mut max_z = f64::NEG_INFINITY;
    let mut support_deposition_segments = 0u32;
    let mut object_filament = 0.0f64;
    let mut support_filament = 0.0f64;
    let mut adhesion_deposition_segments = 0u32;
    let mut adhesion_filament = 0.0f64;
    let mut retraction_count = 0u32;
    let mut retracted_filament_mm = 0.0f64;

    let mut volume_layer = first_layer as u32;
    let mut layer_nominal_volume = 0.0f64;
    let mut layer_support_volume = 0.0f64;

    let mut estimate = match inherited_estimate {
        Some(est) => Some(est),
        None => ctx
            .job
            .and_then(|j| j.timing_model.as_ref())
            .map(|model| cost::PrintTimeEstimate::with_acceleration(model, start.start_accel_mm_s2))
            .transpose()?,
    };

    let cmd_slice = &ctx.cmd_lines[start.cmd_range.clone()];
    let mut roads = if ctx.with_ticks {
        Vec::with_capacity(cmd_slice.len())
    } else {
        Vec::new()
    };
    let mut replay = ctx
        .record_replay
        .then(|| replay::ReplayChunk::new(start.has_prior_replay_event, cmd_slice.len()));

    'lines: for (idx_in_group, span) in cmd_slice.iter().enumerate() {
        if idx_in_group & 1023 == 0 {
            cancelled(ctx.cancel)?;
        }
        let line_index = span.line_index as usize;
        let line = std::str::from_utf8(&ctx.raw[span.start as usize..span.end as usize])
            .expect("validated UTF-8");
        let mut coordinate_ticks = [None; 3];
        let decoded = if ctx.with_ticks {
            decode_with_xyz6(line, false, |axis, word, fast_ticks| {
                let resolved = match fast_ticks {
                    Some(t) => t,
                    None => grid::xyz6_ticks(word)?,
                };
                coordinate_ticks[axis] = Some(resolved);
                Ok(())
            })
        } else {
            decode(line, false)
        }
        .map_err(|reason| {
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
        let Some(mut decoded) = decoded else {
            continue;
        };
        if ctx.relative
            && matches!(
                decoded.command,
                Command::Deposit | Command::Recovery | Command::Arc(_)
            )
            && let Some(delta) = decoded.fields[3]
        {
            decoded.fields[3] = Some(relative_e8(state.extrusion, delta)?);
        }
        if matches!(
            decoded.command,
            Command::Travel | Command::Deposit | Command::Arc(_)
        ) && let Some(z) = decoded.fields[2]
        {
            max_z = max_z.max(z);
        }
        if let Some(est) = &mut estimate {
            est.observe(&decoded, &state)?;
        }
        let mut arc_replay = match decoded.command {
            Command::Arc(clockwise) => {
                Some(ArcReplay::new(&decoded, clockwise, &state, ctx.intent)?)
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
                layer_index,
                deposition_kind,
                move_speed_role,
                connector,
                association,
                closes_wall,
                run_start,
            ) = match action? {
                expected::Action::BeginTool { .. } => {
                    return Err(failed("unconsumed routed tool boundary"));
                }
                expected::Action::AmsTowerFrame { .. } | expected::Action::AmsSwitch { .. } => {
                    return Err(failed(
                        "unconsumed Bambu AMS switch or prime-tower boundary",
                    ));
                }
                expected::Action::Fan(pwm) => {
                    if decoded.command != Command::Fan || decoded.fields[5] != Some(f64::from(pwm))
                    {
                        return Err(failed("missing or mutated process cooling state"));
                    }
                    fan_state = Some(pwm);
                    continue 'lines;
                }
                expected::Action::Acceleration(accel) => {
                    let max_accel = ctx
                        .job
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
                    if decoded.command != Command::NozzleOff || decoded.fields[5] != Some(target) {
                        return Err(failed("missing or mutated later-layer nozzle target"));
                    }
                    continue 'lines;
                }
                expected::Action::BedTarget(target) => {
                    if decoded.command != Command::BedOff || decoded.fields[5] != Some(target) {
                        return Err(failed("missing or mutated later-layer bed target"));
                    }
                    continue 'lines;
                }
                expected::Action::DisplayMessage { pause_index } => {
                    let pause = &recipe.layer_pauses[pause_index];
                    verify_display_message_line(&decoded, line, pause)?;
                    continue 'lines;
                }
                expected::Action::LayerPause { pause_index } => {
                    let pause = &recipe.layer_pauses[pause_index];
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
                        return Err(failed("stationary extrusion without enabled retraction"));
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
                                project_xyz6_coordinate_mm(wp[axis]).is_ok_and(|p| pos[axis] == p)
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
                    let fan_blend = ctx.coolings[layer as usize].fan_blend;
                    let pwm = speeds::path_fan_pwm(&recipe.process, role, layer, fan_blend);
                    if fan_state != Some(pwm) || (!retract && recovery_moves != expected_moves) {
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
                        || (feed - speed_mm_s * 60.0).abs() > F_HALF_STEP + arithmetic_slack(feed)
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
                    if let Some(chunk) = replay.as_mut() {
                        chunk.push_associated(
                            state.position.unwrap(),
                            next_e,
                            feed,
                            (line_index + 1) as u32,
                            layer,
                            if retract { 11 } else { 12 },
                            None,
                        )?;
                    }
                    continue 'lines;
                }
                expected::Action::Move {
                    target,
                    source,
                    layer,
                    role,
                    speed_role,
                    association,
                    closes_wall,
                    arc,
                    connector,
                    ..
                } => (
                    target,
                    source,
                    layer,
                    role,
                    speed_role,
                    connector,
                    association,
                    closes_wall,
                    arc,
                ),
            };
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

            if layer_index != volume_layer {
                verify_region_volume(
                    &ctx.plan.layers[volume_layer as usize],
                    layer_nominal_volume,
                    layer_support_volume,
                )?;
                for skipped in volume_layer + 1..layer_index {
                    verify_region_volume(&ctx.plan.layers[skipped as usize], 0.0, 0.0)?;
                }
                volume_layer = layer_index;
                layer_nominal_volume = 0.0;
                layer_support_volume = 0.0;
            }
            let process = ctx.intent.process_for_tool(None)?;
            let layer_cooling = ctx.coolings[layer_index as usize];
            if cooling_applied_layer != Some(layer_index) {
                if layer_cooling.slowed() {
                    cooling_slowed_layers = count_event(cooling_slowed_layers)?;
                    minimum_cooling_scale = minimum_cooling_scale.min(layer_cooling.scale);
                }
                cooling_applied_layer = Some(layer_index);
            }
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
            if let Some(accels) = &recipe.role_accelerations {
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
            let position = [
                decoded.fields[0].ok_or_else(|| failed("missing X"))?,
                decoded.fields[1].ok_or_else(|| failed("missing Y"))?,
                decoded.fields[2].ok_or_else(|| failed("missing Z"))?,
            ];
            for axis in 0..3 {
                if position[axis] != project_xyz6_coordinate_mm(target[axis])? {
                    return Err(failed("command position differs from projected XYZ6 path"));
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
                        let xy_ok =
                            z_hop_style == ZHopStyle::Sloped || position[0..2] == previous[0..2];
                        !xy_ok
                            || position[2] <= previous[2]
                            || position[2] <= ctx.plan.layers[layer_index as usize].z_mm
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
            let process_flow = speeds::flow_factor(recipe, &process, deposition_kind, layer_index);
            let effective_flow =
                process_flow * association.and_then(|a| a.scarf_fraction).unwrap_or(1.0);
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
                let edge_base = speeds::overhang_edge_speed_mm_s(
                    base,
                    recipe.priority,
                    association.overhang_band,
                    recipe.process.minimum_print_speed_mm_s,
                );
                let (unslowed, limited) = speeds::flow_limited_speed_mm_s(
                    edge_base,
                    association.width,
                    association.physical_z[1] - association.physical_z[0],
                    process_flow,
                    process.max_volumetric_flow_mm3_s,
                    false,
                );
                if limited {
                    flow_limited_segments = count_event(flow_limited_segments)?;
                }
                let cooled =
                    layer_cooling.speed_mm_s(unslowed, recipe.process.minimum_print_speed_mm_s);
                process_speed = speeds::apply_outer_sheen_cap(
                    cooled,
                    deposition_kind,
                    association.exposed,
                    layer_index,
                    ctx.outer_sheen_cap,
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
                || (feed - expected_feed).abs() > F_HALF_STEP + arithmetic_slack(expected_feed)
                || feed / 60.0 > feed_limit + F_HALF_STEP / 60.0 + arithmetic_slack(feed_limit)
            {
                return Err(failed(
                    "command feed violates expected speed or printer limit",
                ));
            }

            if let Some(source) = source {
                let from = state
                    .position
                    .ok_or_else(|| failed("deposition before positioning"))?;
                let half = 0.5 * association.map_or(recipe.bead_width_mm, |a| a.width)
                    + arc_segment.map_or(0.0, |segment| segment.sagitta);
                bed_exclusion::check(&printer.bed_exclusions, from, position, half)?;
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
                    let course = *ctx
                        .alternation
                        .get(layer_index as usize)
                        .ok_or_else(|| failed("deposition outside a planned layer"))?;
                    let mut fixed_axis = match policy {
                        RectilinearAxisPolicy::X => 1,
                        RectilinearAxisPolicy::Y => 0,
                        RectilinearAxisPolicy::AlternatingXY => {
                            if course.is_multiple_of(2) {
                                1
                            } else {
                                0
                            }
                        }
                        RectilinearAxisPolicy::AlternatingYX => {
                            if course.is_multiple_of(2) {
                                0
                            } else {
                                1
                            }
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
                            return Err(failed("actual grid deposition must follow build X or Y"));
                        };
                    }
                    if from[fixed_axis] != position[fixed_axis] && !connector {
                        return Err(failed(
                            "actual ordinary deposition violates its authored axis policy",
                        ));
                    }
                }
                let length = arc_segment.map_or_else(|| distance(from, position), |arc| arc.length);
                if let Some(hardware) = &ctx.intent.hardware {
                    let radius = association.map_or(recipe.bead_width_mm, |a| a.width) * 0.5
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
                    let planar_nominal = if association.is_some_and(|a| a.scarf_fraction.is_some())
                    {
                        (target[0] - source[0]).hypot(target[1] - source[1])
                    } else {
                        nominal_length
                    };
                    layer_nominal_volume += planar_nominal * volume_per_mm;
                }
                if retracted_endpoint.is_some() {
                    return Err(failed("deposition before exact stationary recovery"));
                }
                let next_e = decoded.fields[3].ok_or_else(|| failed("missing extrusion"))?;
                let delta_e = next_e - state.extrusion;
                let nominal_e = match (arc_segment, arc_replay.as_mut()) {
                    (Some(arc), Some(replay)) => {
                        let start = *replay.expected_start.get_or_insert(expected_e);
                        let total = start + arc.swept * volume_per_mm / ctx.filament_area;
                        let nominal = total - expected_e;
                        expected_e = total;
                        nominal
                    }
                    _ => {
                        let nominal = length * volume_per_mm / ctx.filament_area;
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
                if arc_segment.is_none() && !program_coordinates::meets_minimum_command(length) {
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
                    ctx.filament_area,
                    association.physical_z[1] - association.physical_z[0],
                    effective_flow,
                )?;
                let represented = program_coordinates::commanded_stadium_width_enclosure_mm(
                    length,
                    length_error,
                    delta_e,
                    (extrusion_error + 2.0 * E_HALF_STEP)
                        .next_up()
                        .min(delta_e.abs() * (1.0 - 1e-9)),
                    ctx.filament_area,
                    association.physical_z[1] - association.physical_z[0],
                    effective_flow,
                )?;
                let width_error = (represented[0] - association.width)
                    .max(association.width - represented[1])
                    .max(0.0);
                let lateral = |a: [f64; 3], b: [f64; 3]| {
                    let dx = a[0] - b[0];
                    let dy = a[1] - b[1];
                    (dx * dx + dy * dy).sqrt()
                };
                let centre_rounding = std::f64::consts::SQRT_2 * XYZ_HALF_STEP;
                let center_error = lateral(source, from)
                    .max(lateral(target, position))
                    .max(arc_segment.map_or(0.0, |arc| (arc.deviation - centre_rounding).max(0.0)));
                if represented[1] < printer.deposition_limits.min_bead_width_mm
                    || represented[0] > printer.deposition_limits.max_bead_width_mm
                    || width_error + center_error
                        > program_coordinates::MAX_BEAD_COMMAND_LATERAL_ERROR_MM
                {
                    return Err(failed(format!(
                        "decoded XYZ6/E8 nominal bead width exceeds its process or lateral command enclosure: width {} in [{}, {}], width error {}, centre error {}, length {}",
                        association.width, bounds[0], bounds[1], width_error, center_error, length,
                    )));
                }
                if ctx.with_ticks
                    && !deposition_kind.is_ironing()
                    && !association.scarf_tail
                    && let Some(road) = grid::Clearance::build_road(grid::RoadInput {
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
                    })?
                {
                    roads.push(road);
                }
                if association.owner == Some(DepositionOwner::Wall) && !association.scarf_tail {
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
                let flow = delta_e * ctx.filament_area * speed / length;
                let position_delta_bound =
                    2.0 * 3.0_f64.sqrt() * XYZ_HALF_STEP + arithmetic_slack(nominal_length);
                let rounding_flow_slack = (process.max_volumetric_flow_mm3_s
                    * position_delta_bound
                    + 2.0 * E_HALF_STEP * ctx.filament_area * speed)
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
                state.extrusion = next_e;
                if support {
                    support_deposition_segments = count_event(support_deposition_segments)?;
                    support_filament += delta_e;
                } else if adhesion {
                    adhesion_deposition_segments = count_event(adhesion_deposition_segments)?;
                    adhesion_filament += delta_e;
                } else {
                    deposition_segments = count_event(deposition_segments)?;
                    object_filament += delta_e;
                }
            } else {
                first_wall_edge = None;
                previous_wall_edge = None;
                travel_segments = count_event(travel_segments)?;
            }

            if let Some(chunk) = replay.as_mut() {
                let kind = if source.is_none() {
                    0
                } else {
                    match deposition_kind {
                        DepositionKind::Perimeter => 1,
                        DepositionKind::SolidFill => 2,
                        DepositionKind::BottomSkin => 3,
                        DepositionKind::TopSkin => 4,
                        DepositionKind::SparseFill => 5,
                        DepositionKind::Bridge => 8,
                        DepositionKind::Support => 9,
                        DepositionKind::SupportInterface => 10,
                        DepositionKind::SeparatorWall => 13,
                        DepositionKind::Skirt | DepositionKind::Brim | DepositionKind::Ironing => {
                            15
                        }
                    }
                };
                chunk.push_associated(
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

    if expected.next().transpose()?.is_some() || retracted_endpoint.is_some() {
        return Err(failed("program is missing setup or normalized motions"));
    }
    verify_region_volume(
        &ctx.plan.layers[volume_layer as usize],
        layer_nominal_volume,
        layer_support_volume,
    )?;
    for layer in &ctx.plan.layers[(volume_layer as usize + 1)..last_layer] {
        verify_region_volume(layer, 0.0, 0.0)?;
    }

    let (estimate_seconds, trailing_estimate) = if start.is_last_group {
        (0.0, estimate)
    } else if let Some(est) = estimate {
        (est.finish()?, None)
    } else {
        (0.0, None)
    };

    Ok(GroupOutcome {
        cooling_slowed_layers,
        minimum_cooling_scale,
        flow_limited_segments,
        deposition_segments,
        travel_segments,
        max_position_error_mm,
        max_extrusion_error_mm,
        max_z,
        support_deposition_segments,
        object_filament,
        support_filament,
        adhesion_deposition_segments,
        adhesion_filament,
        retraction_count,
        retracted_filament_mm,
        final_position: state.position,
        final_extrusion: state.extrusion,
        final_expected_e: expected_e,
        final_grid_position: prior_grid_position,
        estimate_seconds,
        trailing_estimate,
        roads,
        replay,
    })
}

/// Run the full non-speculative parallel decode + body verification + lifecycle
/// verification over `raw`.
#[expect(
    clippy::too_many_arguments,
    reason = "Explicitly passes borrowed plan, intent, replay sink and support grid without duplicating state"
)]
pub(super) fn verify_raw_parallel(
    raw: &[u8],
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    alternation: &[u32],
    prime_exclusion: Option<PrimeExclusionBoundsMm>,
    outer_sheen_cap: Option<f64>,
    filament_area: f64,
    initial_position: Option<[f64; 3]>,
    lifecycle: &mut Option<lifecycle::Lifecycle>,
    bambu: &mut Option<bambu::Markers>,
    support_grid: &mut Option<grid::Clearance>,
    replay: &mut Option<&mut ReplaySink>,
    cancel: &AtomicBool,
) -> Result<ParallelDecodeOutcome, ManufacturingError> {
    let recipe = &intent.recipe;
    let printer = &intent.printer;
    let relative = matches!(printer.workflow, JobWorkflow::CompleteMarlin { .. });
    let job = match &printer.workflow {
        JobWorkflow::CompleteMarlin { job } => Some(job),
        JobWorkflow::DiagnosticBodyOnly | JobWorkflow::FixedDualMarlin { .. } => None,
    };
    let max_line = printer.capabilities.output_dialect.max_line_bytes();
    let with_ticks = support_grid.is_some();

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
    let mut setup_index = 0usize;
    let mut state = MotionState {
        position: None,
        extrusion: 0.0,
    };
    let mut prior_grid_position: Option<[i64; 3]> = None;
    let mut expected_e = 0.0f64;
    let mut max_z = f64::NEG_INFINITY;
    let mut max_position_error_mm = 0.0f64;
    let mut max_extrusion_error_mm = 0.0f64;
    let mut priming_filament_length_mm = 0.0f64;
    let mut estimate = job
        .and_then(|j| j.timing_model.as_ref())
        .map(cost::PrintTimeEstimate::new)
        .transpose()?;

    // Stage 1: Match setup and lifecycle-start sequentially at the front of `raw`.
    let mut cursor = ByteLines::new(raw, 0, 0);
    while setup_index < setup.len() || lifecycle.as_mut().is_some_and(|lc| lc.in_start()) {
        let Some((line_index, _start, _end, line)) = cursor.next_line(max_line)? else {
            return Err(failed("program is missing setup or normalized motions"));
        };
        cancelled(cancel)?;
        if let Some(markers) = bambu.as_mut()
            && markers.accept(line, line_index + 1)?
        {
            continue;
        }
        if let Some(lc) = lifecycle.as_mut()
            && setup_index == setup.len()
            && lc.in_start()
            && let Some(lifecycle::Item::Text(text)) = lc.next_start()
        {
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
        let mut coordinate_ticks = [None; 3];
        let decoded = if with_ticks {
            decode_with_xyz6(line, false, |axis, word, fast_ticks| {
                let resolved = match fast_ticks {
                    Some(t) => t,
                    None => grid::xyz6_ticks(word)?,
                };
                coordinate_ticks[axis] = Some(resolved);
                Ok(())
            })
        } else {
            decode(line, false)
        }
        .map_err(|reason| {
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
        let Some(mut decoded) = decoded else {
            continue;
        };
        if relative
            && matches!(decoded.command, Command::Deposit | Command::Recovery)
            && let Some(delta) = decoded.fields[3]
        {
            decoded.fields[3] = Some(relative_e8(state.extrusion, delta)?);
        }
        if matches!(decoded.command, Command::Travel | Command::Deposit)
            && let Some(z) = decoded.fields[2]
        {
            max_z = max_z.max(z);
        }
        if let Some(est) = &mut estimate {
            est.observe(&decoded, &state)?;
        }
        if setup_index < setup.len() {
            if decoded.command != setup[setup_index] {
                return Err(failed(
                    "program must establish G21, G90, the extrusion mode and G92 E0 in order",
                ));
            }
            setup_index += 1;
            continue;
        }
        if let (Some(job), Some(lc)) = (job, lifecycle.as_mut())
            && lc.in_start()
            && let Some(item) = lc.next_start()
        {
            let kind = match item {
                lifecycle::Item::PrimeTravel => 0,
                lifecycle::Item::PrimeLine => 1,
                _ => {
                    return Err(failed(format!(
                        "program line {}: command differs from the declared lifecycle step",
                        line_index + 1
                    )));
                }
            };
            lc.check_motion(kind, &state)?;
            lc.pop();
            let operation = match kind {
                0 => Lifecycle::Motion(job.prime_start_mm, recipe.travel_speed_mm_s, None),
                _ => Lifecycle::Motion(
                    job.prime_end_mm,
                    job.prime_speed_mm_s,
                    Some(job.prime_filament_length_mm),
                ),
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
            }
            if command_ticks.is_some() {
                prior_grid_position = command_ticks;
            }
        }
    }

    let mut pclock = crate::timing::Clock::new("verifier.parallel");
    let body_byte_start = cursor.pos;
    let body_line_start = cursor.index;

    // Stage 2: Concurrently (a) compute per-layer expected metadata & entry
    // states, and (b) parallel-scan raw body lines into compact `LineSpan`s.
    let working_set = crate::working_set::current();
    let (meta_res, lines_res) = rayon::join(
        || {
            crate::working_set::scope(working_set, || {
                let coolings: Vec<speeds::LayerCooling> = (0..plan.layers.len())
                    .into_par_iter()
                    .map(|l| {
                        crate::working_set::scope(working_set, || {
                            speeds::layer_cooling(intent, &plan.layers[l], l as u32)
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let entries = expected::Expected::compute_layer_entries(
                    plan,
                    intent,
                    initial_position,
                    &coolings,
                )?;
                let arc_moves = intent.printer.capabilities.arc_moves;
                let metas: Vec<LayerMeta> = (0..plan.layers.len())
                    .into_par_iter()
                    .map(|l| {
                        crate::working_set::scope(working_set, || {
                            cancelled(cancel)?;
                            let mut exp = expected::Expected::for_layers(
                                plan,
                                intent,
                                l..l + 1,
                                entries[l],
                                Some((l, coolings[l])),
                            );
                            let mut cmd_count = 0usize;
                            let mut starts_with_stop = false;
                            let mut nominal_es = Vec::new();
                            let mut has_motion_event = false;
                            let mut pos =
                                entries[l].position.map(project_xyz6_point_mm).transpose()?;
                            let process = intent.process_for_tool(None)?;
                            while let Some(action) = exp.next() {
                                let action = action?;
                                if !has_motion_event
                                    && matches!(
                                        action,
                                        expected::Action::Recovery { .. }
                                            | expected::Action::Acceleration(_)
                                            | expected::Action::LayerPause { .. }
                                    )
                                {
                                    starts_with_stop = true;
                                }
                                cmd_count += 1;
                                match action {
                                    expected::Action::Recovery { wipe_target, .. } => {
                                        has_motion_event = true;
                                        if let Some(wp) = wipe_target {
                                            pos = Some(project_xyz6_point_mm(wp)?);
                                        }
                                    }
                                    expected::Action::Move {
                                        target,
                                        source,
                                        layer,
                                        role,
                                        association,
                                        arc,
                                        ..
                                    } => {
                                        has_motion_event = true;
                                        if arc_moves
                                            && source.is_some()
                                            && let (Some(run), Some(from), Some(assoc)) =
                                                (arc, pos, association)
                                        {
                                            let remaining = (run.last.saturating_sub(run.first)
                                                as usize)
                                                .saturating_sub(1);
                                            let mut end_target = target;
                                            let mut consumed = 0usize;
                                            while consumed < remaining {
                                                let Some(next_act) = exp.next() else {
                                                    break;
                                                };
                                                match next_act? {
                                                    expected::Action::Move {
                                                        target: t, ..
                                                    } => {
                                                        end_target = t;
                                                        consumed += 1;
                                                    }
                                                    _ => {
                                                        cmd_count += 1;
                                                    }
                                                }
                                            }
                                            let arc_end = project_xyz6_point_mm(end_target)?;
                                            let raw_center = [
                                                project_xyz6_coordinate_mm(run.center_mm[0])?,
                                                project_xyz6_coordinate_mm(run.center_mm[1])?,
                                            ];
                                            let ij = [
                                                project_xyz6_coordinate_mm(
                                                    raw_center[0] - from[0],
                                                )?,
                                                project_xyz6_coordinate_mm(
                                                    raw_center[1] - from[1],
                                                )?,
                                            ];
                                            let center = [from[0] + ij[0], from[1] + ij[1]];
                                            let commanded = program_coordinates::CommandedArc::new(
                                                from,
                                                arc_end,
                                                center,
                                                run.clockwise,
                                            )
                                            .map_err(|e| failed(e.message))?;
                                            let process_flow =
                                                speeds::flow_factor(recipe, &process, role, layer);
                                            let eff_flow =
                                                process_flow * assoc.scarf_fraction.unwrap_or(1.0);
                                            let h = assoc.physical_z[1] - assoc.physical_z[0];
                                            let v_per_mm = ((assoc.width - h) * h
                                                + std::f64::consts::PI * (h * 0.5).powi(2))
                                                * eff_flow;
                                            nominal_es.push(
                                                commanded.length_mm * v_per_mm / filament_area,
                                            );
                                            pos = Some(arc_end);
                                        } else {
                                            let next_pos = project_xyz6_point_mm(target)?;
                                            if source.is_some()
                                                && let (Some(from), Some(assoc)) =
                                                    (pos, association)
                                            {
                                                let process_flow = speeds::flow_factor(
                                                    recipe, &process, role, layer,
                                                );
                                                let eff_flow = process_flow
                                                    * assoc.scarf_fraction.unwrap_or(1.0);
                                                let h = assoc.physical_z[1] - assoc.physical_z[0];
                                                let v_per_mm = ((assoc.width - h) * h
                                                    + std::f64::consts::PI * (h * 0.5).powi(2))
                                                    * eff_flow;
                                                let len = distance(from, next_pos);
                                                nominal_es.push(len * v_per_mm / filament_area);
                                            }
                                            pos = Some(next_pos);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Ok(LayerMeta {
                                cmd_count,
                                starts_with_stop,
                                nominal_es,
                                has_motion_event,
                            })
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, ManufacturingError>((coolings, entries, metas))
            })
        },
        || {
            crate::working_set::scope(working_set, || {
                scan_body_lines(
                    raw,
                    body_byte_start,
                    body_line_start,
                    max_line,
                    bambu.is_some(),
                    cancel,
                )
            })
        },
    );
    let (coolings, entries, mut metas) = meta_res?;
    let (cmd_lines, bambu_markers) = lines_res?;
    pclock.mark("meta_and_scan");

    // Compute exact per-layer command slices.
    let mut layer_ranges: Vec<(usize, usize)> = Vec::with_capacity(plan.layers.len());
    let mut cmd_pos = 0usize;
    for meta in &metas {
        let next = cmd_pos + meta.cmd_count;
        layer_ranges.push((cmd_pos, next));
        cmd_pos = next;
    }
    let total_body_cmds = cmd_pos;
    if cmd_lines.len() < total_body_cmds {
        return Err(failed("program is missing setup or normalized motions"));
    }

    if let Some(markers) = bambu.as_mut() {
        let mut m_idx = 0usize;
        for (l, &(l_start, l_end)) in layer_ranges.iter().enumerate() {
            while m_idx < bambu_markers.len()
                && bambu_markers[m_idx].0 == l_start
                && bambu_markers[m_idx].0 < total_body_cmds
            {
                let span = bambu_markers[m_idx].1;
                let line = std::str::from_utf8(&raw[span.start as usize..span.end as usize])
                    .expect("validated UTF-8");
                if !markers.accept(line, span.line_index as usize + 1)? {
                    return Err(failed(format!(
                        "program line {}: unsupported Bambu marker form",
                        span.line_index + 1
                    )));
                }
                m_idx += 1;
            }
            if l_start < l_end {
                markers.before_layer_motion(l as u32)?;
            }
            while m_idx < bambu_markers.len() && bambu_markers[m_idx].0 < l_end {
                let span = bambu_markers[m_idx].1;
                let line = std::str::from_utf8(&raw[span.start as usize..span.end as usize])
                    .expect("validated UTF-8");
                if !markers.accept(line, span.line_index as usize + 1)? {
                    return Err(failed(format!(
                        "program line {}: unsupported Bambu marker form",
                        span.line_index + 1
                    )));
                }
                markers.before_layer_motion(l as u32)?;
                m_idx += 1;
            }
        }
    }

    let start_extrusions = compute_layer_start_extrusion(
        raw,
        &cmd_lines,
        &layer_ranges,
        relative,
        state.extrusion,
        cancel,
    )?;
    pclock.mark("prefix_extrusion");

    let mut start_expected_es = Vec::with_capacity(plan.layers.len());
    let mut run_expected_e = expected_e;
    for meta in &mut metas {
        start_expected_es.push(run_expected_e);
        for &d in &meta.nominal_es {
            run_expected_e += d;
        }
        meta.nominal_es = Vec::new();
    }
    pclock.mark("prefix_expected_e");

    let mut has_prior_event = Vec::with_capacity(plan.layers.len());
    let mut seen_event = replay.as_deref().is_some_and(ReplaySink::has_events);
    for meta in &metas {
        has_prior_event.push(seen_event);
        seen_event |= meta.has_motion_event;
    }

    // Build stop-bounded layer groups so `PrintTimeEstimate` is bit-identical.
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    let has_estimate = estimate.is_some();
    let mut g_start = 0usize;
    for (l, meta) in metas.iter().enumerate().skip(1) {
        let can_split = if !has_estimate {
            true
        } else if meta.cmd_count == 0 {
            false
        } else {
            meta.starts_with_stop
        };
        if can_split {
            groups.push(g_start..l);
            g_start = l;
        }
    }
    if g_start < plan.layers.len() {
        groups.push(g_start..plan.layers.len());
    }

    // Flush the lifecycle-start `PrintTimeEstimate` into group 0 ONLY when
    // group 0 begins with a stop; otherwise keep group 0's start acceleration
    // and let lifecycle-start's estimate carry seamlessly.
    let mut leading_estimate_seconds = 0.0f64;
    let base_accel = job
        .and_then(|j| j.timing_model.as_ref())
        .map_or(0.0, |m| m.acceleration_mm_s2);
    if let Some(mut est) = estimate.take() {
        if groups
            .first()
            .is_some_and(|g| metas[g.start].starts_with_stop)
        {
            est.flush_stop();
            leading_estimate_seconds = est.finish()?;
        } else {
            // PrimeLine ended with an un-stopped move and layer 0 starts without
            // a stop (rare): flush into leading_estimate_seconds? No — if layer
            // 0 didn't start with a stop, fall back cleanly by passing `est`
            // directly into group 0 only if needed; check: in `CompleteMarlin`,
            // `PrimeLine` is followed by layer 0's `M204` or `G1 E-` or a travel.
            // To guarantee 100% bit-identical timing even without a stop after
            // PrimeLine, attach `est` to group 0 below.
            estimate = Some(est);
        }
    }

    // Precompute exact projected starting position & grid ticks for each group.
    let group_starts: Vec<GroupStart> = groups
        .iter()
        .enumerate()
        .map(|(gi, range)| {
            let l0 = range.start;
            let l1 = range.end;
            let cmd_s = layer_ranges[l0].0;
            let cmd_e = layer_ranges[l1 - 1].1;
            let (start_position, start_grid_position) = if l0 == 0 {
                (state.position, prior_grid_position)
            } else {
                let pos = entries[l0]
                    .position
                    .map(project_xyz6_point_mm)
                    .transpose()?;
                let ticks = if with_ticks {
                    pos.map(|p| {
                        Ok::<_, ManufacturingError>([
                            spiling_contracts::units::Nm::from_mm(p[0])
                                .map_err(|e| failed(e.to_string()))?
                                .raw(),
                            spiling_contracts::units::Nm::from_mm(p[1])
                                .map_err(|e| failed(e.to_string()))?
                                .raw(),
                            spiling_contracts::units::Nm::from_mm(p[2])
                                .map_err(|e| failed(e.to_string()))?
                                .raw(),
                        ])
                    })
                    .transpose()?
                } else {
                    None
                };
                (pos, ticks)
            };
            let start_accel = entries[l0].active_accel.map_or(base_accel, f64::from);
            Ok(GroupStart {
                layer_range: range.clone(),
                cmd_range: cmd_s..cmd_e,
                entry: entries[l0],
                start_position,
                start_grid_position,
                start_extrusion: start_extrusions[l0],
                start_expected_e: start_expected_es[l0],
                start_accel_mm_s2: start_accel,
                has_prior_replay_event: has_prior_event[l0],
                is_last_group: gi + 1 == groups.len(),
            })
        })
        .collect::<Result<Vec<_>, ManufacturingError>>()?;

    // If `estimate` was NOT flushed before group 0 (no stop after PrimeLine),
    // seed group 0's `estimate` from it and run group 0 + groups 1.. in parallel
    // (wait: groups 1.. all start with a stop!).
    let carried_group0_est = estimate.take();
    let ctx = GroupContext {
        raw,
        cmd_lines: &cmd_lines,
        plan,
        intent,
        alternation,
        coolings: &coolings,
        outer_sheen_cap,
        filament_area,
        relative,
        with_ticks,
        record_replay: replay.is_some(),
        job,
        cancel,
    };

    let group_outcomes: Vec<Result<GroupOutcome, ManufacturingError>> =
        if let Some(est0) = carried_group0_est {
            let mut iter = group_starts.into_iter();
            let first = iter.next().expect("at least one group");
            let rest: Vec<GroupStart> = iter.collect();
            let (first_res, rest_res) = rayon::join(
                || crate::working_set::scope(working_set, || verify_group(&ctx, first, Some(est0))),
                || {
                    rest.into_par_iter()
                        .map(|gs| {
                            crate::working_set::scope(working_set, || verify_group(&ctx, gs, None))
                        })
                        .collect::<Vec<_>>()
                },
            );
            let mut all = Vec::with_capacity(1 + rest_res.len());
            all.push(first_res);
            all.extend(rest_res);
            all
        } else {
            group_starts
                .into_par_iter()
                .map(|gs| crate::working_set::scope(working_set, || verify_group(&ctx, gs, None)))
                .collect()
        };
    pclock.mark("verify_groups");

    // Stage 4: Reduce group outcomes in exact ascending layer order (first error wins).
    let mut verified_groups = Vec::with_capacity(group_outcomes.len());
    for outcome in group_outcomes {
        verified_groups.push(outcome?);
    }
    if let Some(grid) = support_grid.as_mut() {
        let total_roads: usize = verified_groups.iter().map(|g| g.roads.len()).sum();
        grid.reserve_roads(total_roads)?;
    }
    let mut cooling_slowed_layers = 0u32;
    let mut minimum_cooling_scale = 1.0f64;
    let mut flow_limited_segments = 0u32;
    let mut deposition_segments = 0u32;
    let mut travel_segments = 0u32;
    let mut support_deposition_segments = 0u32;
    let mut object_filament = 0.0f64;
    let mut support_filament = 0.0f64;
    let mut adhesion_deposition_segments = 0u32;
    let mut adhesion_filament = 0.0f64;
    let mut retraction_count = 0u32;
    let mut retracted_filament_mm = 0.0f64;
    let mut total_estimate_seconds = leading_estimate_seconds;
    let mut final_estimate: Option<cost::PrintTimeEstimate> = None;

    for g in verified_groups {
        cooling_slowed_layers = cooling_slowed_layers
            .checked_add(g.cooling_slowed_layers)
            .ok_or_else(|| failed("cooling slowed layer count overflow"))?;
        minimum_cooling_scale = minimum_cooling_scale.min(g.minimum_cooling_scale);
        flow_limited_segments = flow_limited_segments
            .checked_add(g.flow_limited_segments)
            .ok_or_else(|| failed("flow limited segment count overflow"))?;
        deposition_segments = deposition_segments
            .checked_add(g.deposition_segments)
            .ok_or_else(|| failed("deposition segment count overflow"))?;
        travel_segments = travel_segments
            .checked_add(g.travel_segments)
            .ok_or_else(|| failed("travel segment count overflow"))?;
        support_deposition_segments = support_deposition_segments
            .checked_add(g.support_deposition_segments)
            .ok_or_else(|| failed("support deposition segment count overflow"))?;
        adhesion_deposition_segments = adhesion_deposition_segments
            .checked_add(g.adhesion_deposition_segments)
            .ok_or_else(|| failed("adhesion deposition segment count overflow"))?;
        if deposition_segments
            .checked_add(support_deposition_segments)
            .and_then(|n| n.checked_add(adhesion_deposition_segments))
            .is_none()
        {
            return Err(failed(
                "deposition segment count exceeds its u32 representation",
            ));
        }
        retraction_count = retraction_count
            .checked_add(g.retraction_count)
            .ok_or_else(|| failed("retraction count overflow"))?;
        retracted_filament_mm += g.retracted_filament_mm;
        object_filament += g.object_filament;
        support_filament += g.support_filament;
        adhesion_filament += g.adhesion_filament;
        max_position_error_mm = max_position_error_mm.max(g.max_position_error_mm);
        max_extrusion_error_mm = max_extrusion_error_mm.max(g.max_extrusion_error_mm);
        max_z = max_z.max(g.max_z);
        state.position = g.final_position;
        state.extrusion = g.final_extrusion;
        expected_e = g.final_expected_e;
        prior_grid_position = g.final_grid_position;
        total_estimate_seconds += g.estimate_seconds;
        if let Some(trailing) = g.trailing_estimate {
            final_estimate = Some(trailing);
        }
        if let Some(grid) = support_grid.as_mut() {
            grid.extend_roads(&g.roads)?;
        }
        if let (Some(sink), Some(chunk)) = (replay.as_deref_mut(), g.replay.as_ref()) {
            sink.append_chunk(chunk)?;
        }
    }
    let _ = prior_grid_position;
    let _ = expected_e;
    if let Some(est) = final_estimate.as_mut() {
        est.add_seconds(total_estimate_seconds);
    }
    pclock.mark("reduce");

    // Stage 5: Match lifecycle-end sequentially on the remaining bytes after the body.
    let (tail_byte_start, tail_line_start) = if total_body_cmds > 0 {
        let last = cmd_lines[total_body_cmds - 1];
        (last.next_byte as usize, last.line_index as usize + 1)
    } else {
        (body_byte_start, body_line_start)
    };
    let mut tail_cursor = ByteLines::new(raw, tail_byte_start, tail_line_start);
    while let Some((line_index, _s, _e, line)) = tail_cursor.next_line(max_line)? {
        cancelled(cancel)?;
        if let Some(markers) = bambu.as_mut()
            && markers.accept(line, line_index + 1)?
        {
            continue;
        }
        if let Some(lc) = lifecycle.as_mut()
            && let Some(lifecycle::Item::Text(text)) = lc.next_end()
        {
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
        let decoded = decode(line, false).map_err(|reason| {
            let shown: String = line.chars().take(96).collect();
            failed(format!(
                "program line {}: {reason}: {shown:?}",
                line_index + 1
            ))
        })?;
        let Some(mut decoded) = decoded else {
            continue;
        };
        if relative
            && matches!(decoded.command, Command::Deposit | Command::Recovery)
            && let Some(delta) = decoded.fields[3]
        {
            decoded.fields[3] = Some(relative_e8(state.extrusion, delta)?);
        }
        let top_before = max_z;
        if matches!(decoded.command, Command::Travel | Command::Deposit)
            && let Some(z) = decoded.fields[2]
        {
            max_z = max_z.max(z);
        }
        if let Some(est) = final_estimate.as_mut() {
            est.observe(&decoded, &state)?;
        }
        let Some((job, lc)) = job.zip(lifecycle.as_mut()) else {
            return Err(failed("extra command after final normalized motion"));
        };
        let item = lc
            .next_end()
            .ok_or_else(|| failed("extra command after shutdown"))?;
        let kind = match item {
            lifecycle::Item::Lift => 2,
            lifecycle::Item::ParkXy => 3,
            _ => {
                return Err(failed(format!(
                    "program line {}: command differs from the declared lifecycle step",
                    line_index + 1
                )));
            }
        };
        lc.check_motion(kind, &state)?;
        lc.pop();
        let operation = match kind {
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
                let z = lc.lift_z.ok_or_else(|| failed("XY park without a lift"))?;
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
    }

    if deposition_segments + support_deposition_segments == 0
        || lifecycle.as_mut().is_some_and(|lc| !lc.done())
    {
        return Err(failed("program is missing setup or normalized motions"));
    }
    if let Some(lc) = &lifecycle {
        lc.check_shutdown()?;
    }
    if let Some(markers) = &bambu {
        markers.finish(plan.layers.len())?;
    }

    Ok(ParallelDecodeOutcome {
        cooling_slowed_layers,
        minimum_cooling_scale,
        flow_limited_segments,
        deposition_segments,
        travel_segments,
        max_position_error_mm,
        max_extrusion_error_mm,
        priming_filament_length_mm,
        support_deposition_segments,
        object_filament,
        support_filament,
        adhesion_deposition_segments,
        adhesion_filament,
        retraction_count,
        retracted_filament_mm,
        estimate: final_estimate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_verify_matches_serial_report_and_replay_and_rejects_tampering() {
        let cancel = AtomicBool::new(false);
        let (mut intent, mut plan) = super::super::tests::complete_fixture();
        // Expand to 12 layers with retraction, role accelerations, later-layer
        // temperature targets, and PrintTimeModel to exercise every cross-layer
        // boundary (stop-bounded groups, E8 relative prefix sums, cooling, fan,
        // accel, and SPLR v8 replay chunks).
        intent.recipe.process.retraction = RetractionPolicy::Enabled {
            distance_mm: 0.8,
            speed_mm_s: 35.0,
            minimum_travel_mm: 1.0,
            z_hop_mm: 0.2,
            wipe_distance_mm: 0.0,
            z_hop_style: ZHopStyle::Vertical,
        };
        intent.recipe.role_accelerations = Some(RoleAccelerations {
            outer_wall_mm_s2: 1500.0,
            inner_wall_mm_s2: 2000.0,
            first_layer_mm_s2: 1000.0,
            sparse_infill_mm_s2: 3000.0,
            solid_infill_mm_s2: 2500.0,
            top_skin_mm_s2: 1500.0,
            bridge_mm_s2: 1500.0,
            support_mm_s2: 2000.0,
            travel_mm_s2: 4000.0,
        });
        if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
            job.first_layer_nozzle_temperature_c = 210.0;
            job.nozzle_temperature_c = 200.0;
            job.first_layer_bed_temperature_c = 65.0;
            job.bed_temperature_c = 60.0;
            job.timing_model = Some(PrintTimeModel {
                acceleration_mm_s2: 4000.0,
                junction_deviation_mm: 0.013,
            });
        }
        let template_layer = plan.layers[0].clone();
        plan.layers.clear();
        for l in 0..12u32 {
            let mut layer = template_layer.clone();
            let z_lo = f64::from(l);
            let z_hi = f64::from(l + 1);
            layer.index = l;
            layer.hatch_course = l;
            layer.lower_z_mm = z_lo;
            layer.z_mm = z_hi;
            layer.section_z_mm = z_lo + 0.5;
            layer.height_mm = 1.0;
            // Keep only Perimeter paths (valid on every layer) with 2 separated
            // squares so every layer has multiple retractions and travels.
            layer.paths.truncate(1);
            for path in &mut layer.paths {
                path.physical_z_mm = [z_lo, z_hi];
                for pt in &mut path.points_mm {
                    pt[0] += 30.0;
                    pt[1] += 30.0;
                    pt[2] = z_hi;
                }
            }
            let mut second = layer.paths[0].clone();
            for pt in &mut second.points_mm {
                pt[0] += 10.0;
                pt[1] += 10.0;
            }
            layer.paths.push(second);
            plan.layers.push(layer);
        }
        super::super::tests::refresh_volumes(&intent, &mut plan);
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();

        let program = crate::backend::emit(&plan, &intent, &cancel).unwrap();
        let raw = program.to_vec().unwrap();

        let mut serial_sink = None;
        let serial_report = verify_reader_with_mode(
            std::io::Cursor::new(&raw),
            &plan,
            &intent,
            &cancel,
            Some(ReplayTarget::Capture(&mut serial_sink)),
            VerifyMode::ForceSerial,
        )
        .unwrap();
        let (serial_replay, serial_bounds) = serial_sink.unwrap().finish().unwrap();

        let mut parallel_sink = None;
        let parallel_report = verify_reader_with_mode(
            std::io::Cursor::new(&raw),
            &plan,
            &intent,
            &cancel,
            Some(ReplayTarget::Capture(&mut parallel_sink)),
            VerifyMode::ForceParallel,
        )
        .unwrap();
        let (parallel_replay, parallel_bounds) = parallel_sink.unwrap().finish().unwrap();

        assert_eq!(parallel_report.verified, serial_report.verified);
        assert_eq!(
            parallel_report.deposition_segments,
            serial_report.deposition_segments
        );
        assert_eq!(
            parallel_report.travel_segments,
            serial_report.travel_segments
        );
        assert_eq!(
            parallel_report.support_deposition_segments,
            serial_report.support_deposition_segments
        );
        assert_eq!(
            parallel_report.adhesion_deposition_segments,
            serial_report.adhesion_deposition_segments
        );
        assert_eq!(
            parallel_report.retraction_count,
            serial_report.retraction_count
        );
        assert_eq!(
            parallel_report.cooling_slowed_layers,
            serial_report.cooling_slowed_layers
        );
        assert_eq!(
            parallel_report.flow_limited_segments,
            serial_report.flow_limited_segments
        );
        assert_eq!(parallel_report.limitations, serial_report.limitations);
        assert_eq!(parallel_report.coverage, serial_report.coverage);
        assert!(
            (parallel_report.deposited_volume_mm3 - serial_report.deposited_volume_mm3).abs()
                <= 1e-9
        );
        assert!(
            (parallel_report.estimated_seconds.unwrap() - serial_report.estimated_seconds.unwrap())
                .abs()
                <= 1e-9,
            "parallel {:?} vs serial {:?}",
            parallel_report.estimated_seconds,
            serial_report.estimated_seconds
        );
        assert_eq!(parallel_bounds, serial_bounds);
        assert_eq!(
            parallel_replay.digest(),
            serial_replay.digest(),
            "parallel SPLR v8 replay bytes must match serial bit-for-bit"
        );

        // Tampering checks under parallel verification.
        let text = String::from_utf8(raw.clone()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let dep_idx = lines
            .iter()
            .rposition(|l| l.starts_with("G1 X") && l.contains(" E"))
            .expect("deposition line");

        // 1. Mutated X coordinate
        let mut bad_x = lines.clone();
        let mutated_x = lines[dep_idx].replacen("G1 X", "G1 X9", 1);
        bad_x[dep_idx] = &mutated_x;
        let bad_x_bytes = format!("{}\n", bad_x.join("\n"));
        assert!(
            verify_reader_with_mode(
                std::io::Cursor::new(bad_x_bytes.as_bytes()),
                &plan,
                &intent,
                &cancel,
                None,
                VerifyMode::ForceParallel,
            )
            .is_err(),
            "mutated X must be rejected"
        );

        // 2. Deleted body line
        let mut deleted = lines.clone();
        deleted.remove(dep_idx);
        let deleted_bytes = format!("{}\n", deleted.join("\n"));
        assert!(
            verify_reader_with_mode(
                std::io::Cursor::new(deleted_bytes.as_bytes()),
                &plan,
                &intent,
                &cancel,
                None,
                VerifyMode::ForceParallel,
            )
            .is_err(),
            "deleted body line must be rejected"
        );

        // 3. Extra injected body line
        let mut extra = lines.clone();
        extra.insert(dep_idx, lines[dep_idx]);
        let extra_bytes = format!("{}\n", extra.join("\n"));
        assert!(
            verify_reader_with_mode(
                std::io::Cursor::new(extra_bytes.as_bytes()),
                &plan,
                &intent,
                &cancel,
                None,
                VerifyMode::ForceParallel,
            )
            .is_err(),
            "extra injected line must be rejected"
        );

        // 4. Malformed command
        let mut malformed = lines.clone();
        malformed[dep_idx] = "G99 X1 Y2";
        let malformed_bytes = format!("{}\n", malformed.join("\n"));
        assert!(
            verify_reader_with_mode(
                std::io::Cursor::new(malformed_bytes.as_bytes()),
                &plan,
                &intent,
                &cancel,
                None,
                VerifyMode::ForceParallel,
            )
            .is_err(),
            "malformed command must be rejected"
        );
    }

    #[test]
    fn parallel_verify_matches_serial_with_arcs_and_rejects_arc_tampering() {
        let cancel = AtomicBool::new(false);
        let (mut intent, mut plan) = super::super::tests::complete_fixture();
        intent.printer.capabilities.arc_moves = true;
        intent.recipe.process.retraction = RetractionPolicy::Enabled {
            distance_mm: 0.8,
            speed_mm_s: 35.0,
            minimum_travel_mm: 1.0,
            z_hop_mm: 0.0,
            wipe_distance_mm: 0.0,
            z_hop_style: ZHopStyle::Vertical,
        };
        if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
            job.timing_model = Some(PrintTimeModel {
                acceleration_mm_s2: 4000.0,
                junction_deviation_mm: 0.013,
            });
        }
        let template_layer = plan.layers[0].clone();
        plan.layers.clear();
        let center = [55.0, 55.0];
        let radius = 20.0;
        let n_seg = 128usize;
        for l in 0..10u32 {
            let mut layer = template_layer.clone();
            let z_lo = f64::from(l);
            let z_hi = f64::from(l + 1);
            layer.index = l;
            layer.hatch_course = l;
            layer.lower_z_mm = z_lo;
            layer.z_mm = z_hi;
            layer.section_z_mm = z_lo + 0.5;
            layer.height_mm = 1.0;
            let mut pts = Vec::with_capacity(n_seg + 2);
            for k in 0..=n_seg {
                let theta = std::f64::consts::PI * (k as f64) / (n_seg as f64);
                pts.push([
                    center[0] + radius * theta.cos(),
                    center[1] + radius * theta.sin(),
                    z_hi,
                ]);
            }
            pts.push(pts[0]);
            layer.paths.truncate(1);
            let path = &mut layer.paths[0];
            path.physical_z_mm = [z_lo, z_hi];
            path.points_mm = pts;
            path.arcs = vec![
                ArcRun {
                    first: 0,
                    last: 64,
                    center_mm: center,
                    clockwise: false,
                },
                ArcRun {
                    first: 64,
                    last: 128,
                    center_mm: center,
                    clockwise: false,
                },
            ];
            plan.layers.push(layer);
        }
        super::super::tests::refresh_volumes(&intent, &mut plan);
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();

        let chunk = crate::backend::emit(&plan, &intent, &cancel).unwrap();
        let raw = chunk.to_vec().unwrap();
        let text = String::from_utf8(raw.clone()).unwrap();
        assert!(
            text.contains("\nG3 "),
            "fixture must emit G3 arc commands for parallel arc test"
        );

        let mut serial_sink = None;
        let serial_report = verify_reader_with_mode(
            std::io::Cursor::new(&raw),
            &plan,
            &intent,
            &cancel,
            Some(ReplayTarget::Capture(&mut serial_sink)),
            VerifyMode::ForceSerial,
        )
        .unwrap();
        let (serial_replay, serial_bounds) = serial_sink.unwrap().finish().unwrap();

        let mut parallel_sink = None;
        let parallel_report = verify_reader_with_mode(
            std::io::Cursor::new(&raw),
            &plan,
            &intent,
            &cancel,
            Some(ReplayTarget::Capture(&mut parallel_sink)),
            VerifyMode::ForceParallel,
        )
        .unwrap();
        let (parallel_replay, parallel_bounds) = parallel_sink.unwrap().finish().unwrap();

        assert_eq!(parallel_report.verified, serial_report.verified);
        assert_eq!(
            parallel_report.deposition_segments,
            serial_report.deposition_segments
        );
        assert_eq!(parallel_report.limitations, serial_report.limitations);
        assert!(
            (parallel_report.estimated_seconds.unwrap() - serial_report.estimated_seconds.unwrap())
                .abs()
                <= 1e-9
        );
        assert_eq!(parallel_bounds, serial_bounds);
        assert_eq!(parallel_replay.digest(), serial_replay.digest());

        // Tamper with a G3 arc I offset and verify rejection under parallel mode.
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let arc_idx = lines
            .iter()
            .rposition(|l| l.starts_with("G3 "))
            .expect("G3 line");
        lines[arc_idx] = lines[arc_idx].replacen(" I", " I1.5", 1);
        let bad_arc_bytes = format!("{}\n", lines.join("\n"));
        assert!(
            verify_reader_with_mode(
                std::io::Cursor::new(bad_arc_bytes.as_bytes()),
                &plan,
                &intent,
                &cancel,
                None,
                VerifyMode::ForceParallel,
            )
            .is_err(),
            "mutated G3 arc center must be rejected"
        );
    }
}
