// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Independent borrowed stored-path semantic cursor. No realization/emitter imports.
use spiling_contracts::manufacturing::*;
use std::cmp::Ordering;
use std::sync::atomic::AtomicBool;

/// Build-XY seam directions for Distributed walls: the verifier's own copy of
/// the authored rule, exact small integers in compass order.
const COMPASS: [[f64; 2]; 16] = [
    [1.0, 0.0],
    [2.0, 1.0],
    [1.0, 1.0],
    [1.0, 2.0],
    [0.0, 1.0],
    [-1.0, 2.0],
    [-1.0, 1.0],
    [-2.0, 1.0],
    [-1.0, 0.0],
    [-2.0, -1.0],
    [-1.0, -1.0],
    [-1.0, -2.0],
    [0.0, -1.0],
    [1.0, -2.0],
    [1.0, -1.0],
    [2.0, -1.0],
];

/// Check authored seam semantics independently of path/program correspondence.
/// The prior endpoint is projected because accepted byte replay must reach that
/// exact command-space point. No path is reordered or copied here. Proximity
/// ties follow the actual previous path end through every layer (or a fixed-
/// dual group's waste end). A Distributed wall maximizes its dot product with
/// compass entry `(7 * layer + identity) mod 16`, `identity` mixing its least
/// projected XY; no history crosses walls or layers.
pub(super) fn validate_wall_seams(
    plan: &NormalizedPrintPlan,
    recipe: &PlanarPrintRecipe,
    mut previous: Option<[f64; 3]>,
    routing: Option<&FixedDualRouter>,
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    let zero = |value: f64| if value == 0.0 { 0.0 } else { value };
    let lex_xy = |a: [f64; 3], b: [f64; 3]| {
        zero(a[0])
            .total_cmp(&zero(b[0]))
            .then_with(|| zero(a[1]).total_cmp(&zero(b[1])))
    };
    let mut previous_group = None;
    for layer in &plan.layers {
        for path in &layer.paths {
            let tool = routing.map_or(Ok(0), |job| job.tool_for_path(path))?;
            if let Some(job) = routing
                && previous_group != Some((layer.index, tool))
            {
                let endpoint = job.waste_end_mm(tool, layer.z_mm);
                previous = Some(if recipe.seam_policy == SeamPolicy::Distributed {
                    super::project_xyz6_point_mm(endpoint)?
                } else {
                    endpoint
                });
                previous_group = Some((layer.index, tool));
            }
            super::cancelled(cancel)?;
            let points = &path.points_mm;
            if path.owner == Some(DepositionOwner::Wall) && points.first() == points.last() {
                let effective_seam_policy = match (path.kind, path.exposed) {
                    (DepositionKind::Perimeter, true) => {
                        match resolve_loop_seam_avoid_xy(
                            &plan.resolved_seam_avoid_zones,
                            layer.lower_z_mm,
                            layer.z_mm,
                            points,
                        ) {
                            Some(xy) => SeamPolicy::PreferredBuildDirection { xy },
                            None => recipe.seam_policy,
                        }
                    }
                    _ => recipe.seam_policy,
                };
                let vertices = &points[..points.len() - 1];
                let direction = match effective_seam_policy {
                    SeamPolicy::Nearest | SeamPolicy::AlignedCorner => None,
                    SeamPolicy::PreferredBuildDirection { xy } => Some(xy),
                    SeamPolicy::Distributed => {
                        let mut least = super::project_xyz6_point_mm(vertices[0])?;
                        for &raw in vertices {
                            let p = super::project_xyz6_point_mm(raw)?;
                            if lex_xy(p, least).is_lt() {
                                least = p;
                            }
                        }
                        let key = |v: f64| (v * 1e6).round() as i64 as u64;
                        let identity = (key(least[0]) ^ key(least[1]).rotate_left(32))
                            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                            >> 60;
                        Some(COMPASS[((7 * u64::from(layer.index) + identity) % 16) as usize])
                    }
                };
                let corner_scores = if effective_seam_policy == SeamPolicy::AlignedCorner {
                    let vn = vertices.len();
                    let mut pts = Vec::with_capacity(vn);
                    for &raw in vertices {
                        pts.push(super::project_xyz6_point_mm(raw)?);
                    }
                    let mut area2 = 0.0;
                    for i in 0..vn {
                        let a = pts[i];
                        let b = pts[(i + 1) % vn];
                        area2 += a[0] * b[1] - b[0] * a[1];
                    }
                    let mut out = Vec::with_capacity(vn);
                    for i in 0..vn {
                        let prev = pts[(i + vn - 1) % vn];
                        let curr = pts[i];
                        let next = pts[(i + 1) % vn];
                        let (ux, uy) = (curr[0] - prev[0], curr[1] - prev[1]);
                        let (vx, vy) = (next[0] - curr[0], next[1] - curr[1]);
                        let lu = ux.hypot(uy);
                        let lv = vx.hypot(vy);
                        let (tier, sharpness) = if lu > 1e-9 && lv > 1e-9 {
                            let (ux, uy) = (ux / lu, uy / lu);
                            let (vx, vy) = (vx / lv, vy / lv);
                            let cos_turn = (ux * vx + uy * vy).clamp(-1.0, 1.0);
                            let cross = ux * vy - uy * vx;
                            let reflex = area2.abs() > 1e-9 && (cross * area2) < -1e-6;
                            let bucket = ((1.0 - cos_turn) * 100.0).round() as i32;
                            if reflex && cos_turn < 0.94 {
                                (3u8, bucket)
                            } else if cos_turn < 0.90 {
                                (2u8, bucket)
                            } else if cos_turn < 0.965 {
                                (1u8, bucket)
                            } else {
                                (0u8, 0)
                            }
                        } else {
                            (0u8, 0)
                        };
                        let back_y = if tier == 0 {
                            (curr[1] * 100.0).round() as i64
                        } else {
                            (curr[1] * 10.0).round() as i64
                        };
                        out.push((tier, sharpness, back_y));
                    }
                    Some(out)
                } else {
                    None
                };
                let score =
                    |p: [f64; 3]| direction.map_or(0.0, |xy| zero(p[0] * xy[0] + p[1] * xy[1]));
                let start = super::project_xyz6_point_mm(points[0])?;
                let start_score = score(start);
                for (offset, &raw) in vertices[1..].iter().enumerate() {
                    super::cancelled(cancel)?;
                    let candidate = super::project_xyz6_point_mm(raw)?;
                    let score_cmp = if let Some(scores) = &corner_scores {
                        scores[offset + 1].cmp(&scores[0])
                    } else {
                        score(candidate).total_cmp(&start_score)
                    };
                    let precedes_start = match score_cmp {
                        Ordering::Greater => true,
                        Ordering::Less => false,
                        Ordering::Equal => {
                            let proximity = previous.map_or(Ordering::Equal, |from| {
                                super::distance(from, candidate)
                                    .total_cmp(&super::distance(from, start))
                            });
                            proximity
                                .then_with(|| lex_xy(candidate, start))
                                .then_with(|| lex_xy(raw, points[0]))
                                .is_lt()
                        }
                    };
                    if precedes_start {
                        return Err(super::failed(
                            "closed wall start violates authored seam policy",
                        ));
                    }
                }
                // Identical projected/raw XY ties have the same physical seam;
                // their pre-rotation cyclic indices are not retained by the plan.
                previous = Some(start);
            } else {
                previous = points
                    .last()
                    .copied()
                    .map(super::project_xyz6_point_mm)
                    .transpose()?;
            }
        }
    }
    Ok(())
}

/// Independently check that exposed TopSkin paths on each layer are ordered
/// monotonically along the layer's normal-to-hatch axis when
/// `recipe.top_surface.monotonic` is enabled.
pub(super) fn validate_monotonic_top_skins(
    plan: &NormalizedPrintPlan,
    recipe: &PlanarPrintRecipe,
    cancel: &AtomicBool,
) -> Result<(), ManufacturingError> {
    if !recipe.top_surface.monotonic {
        return Ok(());
    }
    let alternation = hatch_alternation_keys(&plan.layers);
    let bucket_step = (0.25 * recipe.bead_width_mm).max(1e-3);
    for layer in &plan.layers {
        super::cancelled(cancel)?;
        let course = alternation[layer.index as usize];
        let fixed_axis = match recipe.top_skin_axis {
            RectilinearAxisPolicy::X => 1usize,
            RectilinearAxisPolicy::Y => 0usize,
            RectilinearAxisPolicy::AlternatingXY => usize::from(course.is_multiple_of(2)),
            RectilinearAxisPolicy::AlternatingYX => usize::from(!course.is_multiple_of(2)),
        };
        let mut last_bucket: Option<i64> = None;
        for path in &layer.paths {
            if path.kind == DepositionKind::TopSkin && path.exposed && !path.points_mm.is_empty() {
                let coord = path.points_mm.iter().map(|p| p[fixed_axis]).sum::<f64>()
                    / path.points_mm.len() as f64;
                let bucket = (coord / bucket_step).round() as i64;
                if let Some(prev) = last_bucket
                    && bucket < prev
                {
                    return Err(super::failed(
                        "exposed TopSkin paths violate monotonic normal-axis ordering",
                    ));
                }
                last_bucket = Some(bucket);
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct Association {
    pub path: usize,
    pub width: f64,
    pub physical_z: [f64; 2],
    pub owner: Option<DepositionOwner>,
    pub exposed: bool,
    pub overhang_band: u8,
    /// Height/flow fraction on a scarf joint ramp or complementary overlap tail.
    pub scarf_fraction: Option<f64>,
    /// True on the complementary overlap tail pass of a scarf joint seam.
    pub scarf_tail: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    BeginTool {
        layer: u32,
        tool: u8,
    },
    Fan(u8),
    /// Per-role or travel acceleration in integer mm/s² (`M204 S<val>`).
    Acceleration(u32),
    /// Single-extruder later-layer nozzle/bed targets (no wait).
    NozzleTarget(f64),
    BedTarget(f64),
    /// Declared `M117` display message preceding a layer pause (`index` into
    /// `recipe.layer_pauses`).
    DisplayMessage {
        pause_index: usize,
    },
    /// Declared mid-print pause or manual filament swap (`index` into
    /// `recipe.layer_pauses`).
    LayerPause {
        pause_index: usize,
    },
    /// Single-nozzle Bambu AMS support frame on a non-switch layer <= last change.
    AmsTowerFrame {
        layer: u32,
        slot: u8,
    },
    /// Single-nozzle Bambu AMS mid-print switch + flush + optional tower prime.
    AmsSwitch {
        from: u8,
        to: u8,
        layer: u32,
        path_index: usize,
    },
    Move {
        target: [f64; 3],
        tool: Option<u8>,
        source: Option<[f64; 3]>,
        layer: u32,
        role: DepositionKind,
        speed_role: DepositionKind,
        association: Option<Association>,
        closes_wall: bool,
        /// The planned arc run this edge starts, if any.
        arc: Option<ArcRun>,
        /// A short interior edge joining two straight rows of one continuous
        /// skin or solid-fill path; exempt from the row-axis rule only.
        connector: bool,
    },
    Recovery {
        retract: bool,
        layer: u32,
        /// The role the speed rule and fan follow ([`speeds::speed_role`]).
        speed_role: DepositionKind,
        /// Optional wipe-while-retracting target along the previous segment.
        wipe_target: Option<[f64; 3]>,
        /// Number of travel/hop moves expected between retract and unretract.
        expected_moves: u8,
    },
}
#[derive(Clone, Copy)]
pub(super) struct LayerEntryState {
    pub position: Option<[f64; 3]>,
    pub prev_segment: Option<([f64; 3], [f64; 3])>,
    pub fan: Option<u8>,
    pub active_accel: Option<u32>,
    pub later_nozzle_done: bool,
    pub later_bed_done: bool,
}

pub(super) struct Expected<'a> {
    plan: &'a NormalizedPrintPlan,
    intent: &'a ManufacturingIntent,
    recipe: &'a PlanarPrintRecipe,
    /// The current layer's declared cooling decision, recomputed here.
    cooling: Option<(usize, speeds::LayerCooling)>,
    /// The later-layer temperature targets have been expected.
    later_nozzle_done: bool,
    later_bed_done: bool,
    bambu_ams: Option<&'a BambuAms>,
    last_ams_change: Option<u32>,
    ams_active_slot: u8,
    ams_frame_checked_layer: Option<usize>,
    layer_pause_checked_layer: Option<usize>,
    pending_layer_pause: Option<usize>,
    layer: usize,
    end_layer: usize,
    path: usize,
    prefix: [Option<Action>; 16],
    prefix_index: usize,
    edge: usize,
    edges: Option<DepositionEdges<'a>>,
    scarf: Option<ScarfRampPlan>,
    scarf_tail_edge: usize,
    position: Option<[f64; 3]>,
    prev_segment: Option<([f64; 3], [f64; 3])>,
    fan: Option<u8>,
    active_accel: Option<u32>,
    pending_move: Option<Action>,
    loaded: bool,
    routing: Option<&'a FixedDualRouter<'a>>,
    previous_group: Option<(u32, u8)>,
    groups_started: u8,
    safe_z: f64,
}
impl<'a> Expected<'a> {
    pub(super) fn new(
        plan: &'a NormalizedPrintPlan,
        intent: &'a ManufacturingIntent,
        position: Option<[f64; 3]>,
        routing: Option<&'a FixedDualRouter<'a>>,
    ) -> Self {
        let bambu_ams = match &intent.printer.workflow {
            JobWorkflow::CompleteMarlin { job } => job.bambu_ams(),
            _ => None,
        };
        let last_ams_change = bambu_ams.and_then(|ams| super::ams::last_change_layer(plan, ams));
        Self {
            plan,
            intent,
            recipe: &intent.recipe,
            cooling: None,
            later_nozzle_done: false,
            later_bed_done: false,
            bambu_ams,
            last_ams_change,
            ams_active_slot: 0,
            ams_frame_checked_layer: None,
            layer_pause_checked_layer: None,
            pending_layer_pause: None,
            layer: 0,
            end_layer: plan.layers.len(),
            path: 0,
            prefix: [None; 16],
            prefix_index: 0,
            edge: 0,
            edges: None,
            scarf: None,
            scarf_tail_edge: 0,
            position,
            prev_segment: None,
            fan: None,
            active_accel: None,
            pending_move: None,
            loaded: false,
            routing,
            previous_group: None,
            groups_started: 0,
            safe_z: routing.map_or(0.0, |job| {
                plan.layers.last().unwrap().z_mm + job.transition_lift_mm
            }),
        }
    }

    pub(super) fn for_layers(
        plan: &'a NormalizedPrintPlan,
        intent: &'a ManufacturingIntent,
        range: std::ops::Range<usize>,
        entry: LayerEntryState,
        cooling: Option<(usize, speeds::LayerCooling)>,
    ) -> Self {
        Self {
            plan,
            intent,
            recipe: &intent.recipe,
            cooling,
            later_nozzle_done: entry.later_nozzle_done,
            later_bed_done: entry.later_bed_done,
            bambu_ams: None,
            last_ams_change: None,
            ams_active_slot: 0,
            ams_frame_checked_layer: None,
            layer_pause_checked_layer: None,
            pending_layer_pause: None,
            layer: range.start,
            end_layer: range.end.min(plan.layers.len()),
            path: 0,
            prefix: [None; 16],
            prefix_index: 0,
            edge: 0,
            edges: None,
            scarf: None,
            scarf_tail_edge: 0,
            position: entry.position,
            prev_segment: entry.prev_segment,
            fan: entry.fan,
            active_accel: entry.active_accel,
            pending_move: None,
            loaded: false,
            routing: None,
            previous_group: None,
            groups_started: 0,
            safe_z: 0.0,
        }
    }

    /// Compute exact non-routed, non-AMS cross-layer entry states in O(layers).
    pub(super) fn compute_layer_entries(
        plan: &NormalizedPrintPlan,
        intent: &ManufacturingIntent,
        initial_position: Option<[f64; 3]>,
        coolings: &[speeds::LayerCooling],
    ) -> Result<Vec<LayerEntryState>, ManufacturingError> {
        let recipe = &intent.recipe;
        let mut entries = Vec::with_capacity(plan.layers.len());
        let mut current = LayerEntryState {
            position: initial_position,
            prev_segment: None,
            fan: None,
            active_accel: None,
            later_nozzle_done: false,
            later_bed_done: false,
        };
        for (layer_idx, layer) in plan.layers.iter().enumerate() {
            entries.push(current);
            let Some(last_path) = layer.paths.last() else {
                continue;
            };
            let edges = last_path.checked_edges()?;
            let edge_count = edges.len();
            if edge_count == 0 {
                continue;
            }
            if layer_idx > 0
                && matches!(intent.printer.workflow, JobWorkflow::CompleteMarlin { .. })
            {
                current.later_nozzle_done = true;
                current.later_bed_done = true;
            }
            let speed_role = speeds::speed_role(recipe, layer, last_path.kind, last_path.owner);
            let last_regular_idx = edge_count - 1;
            let overhang_band = last_path.overhang_band(last_regular_idx);
            let fan_blend = coolings[layer_idx].fan_blend;
            current.fan = Some(speeds::edge_fan_pwm(
                &recipe.process,
                speed_role,
                layer_idx as u32,
                fan_blend,
                overhang_band,
            ));
            if let Some(accels) = &recipe.role_accelerations {
                current.active_accel = Some(
                    accels
                        .for_role(speed_role, last_path.exposed, layer_idx as u32)
                        .round() as u32,
                );
            }
            let scarf = scarf_ramp_plan(recipe.scarf_seam, layer_idx as u32, last_path);
            let (source, target) = if let Some(ref sr) = scarf
                && sr.prefix_edges > 0
            {
                let tail_idx = sr.prefix_edges - 1;
                let e = edges.edge(tail_idx).unwrap();
                (e.points_mm[0], e.points_mm[1])
            } else if let Some(ref sr) = scarf
                && last_regular_idx < sr.prefix_edges
            {
                let e = edges.edge(last_regular_idx).unwrap();
                let height = last_path.height_mm();
                let z0 = last_path.physical_z_mm[0]
                    + sr.vertex_height_fraction(last_regular_idx) * height;
                let z1 = if last_regular_idx + 1 == sr.prefix_edges {
                    last_path.physical_z_mm[1]
                } else {
                    last_path.physical_z_mm[0]
                        + sr.vertex_height_fraction(last_regular_idx + 1) * height
                };
                (
                    [e.points_mm[0][0], e.points_mm[0][1], z0],
                    [e.points_mm[1][0], e.points_mm[1][1], z1],
                )
            } else {
                let e = edges.edge(last_regular_idx).unwrap();
                (e.points_mm[0], e.points_mm[1])
            };
            current.position = Some(target);
            current.prev_segment = Some((source, target));
        }
        Ok(entries)
    }
    fn load(&mut self) -> Result<(), ManufacturingError> {
        let p = &self.plan.layers[self.layer].paths[self.path];
        let layer = self.layer as u32;
        self.scarf = if self.routing.is_some() {
            None
        } else {
            scarf_ramp_plan(self.recipe.scarf_seam, layer, p)
        };
        self.scarf_tail_edge = 0;
        let target = if let Some(ref sr) = self.scarf {
            let p0 = p.points_mm[0];
            [
                p0[0],
                p0[1],
                p.physical_z_mm[0] + sr.start_height_fraction * p.height_mm(),
            ]
        } else {
            p.points_mm[0]
        };
        let path_tool = self.routing.map(|job| job.tool_for_path(p)).transpose()?;
        let role = p.kind;
        let speed_role =
            speeds::speed_role(self.recipe, &self.plan.layers[self.layer], role, p.owner);
        let travel = |target| {
            Some(Action::Move {
                target,
                source: None,
                layer,
                role,
                speed_role,
                tool: path_tool,
                association: None,
                closes_wall: false,
                arc: None,
                connector: false,
            })
        };
        self.prefix = [None; 16];
        self.prefix_index = 0;
        self.edge = 1;
        self.edges = Some(p.checked_edges()?);
        if self.cooling.is_none_or(|(layer, _)| layer != self.layer) {
            let cooling = speeds::layer_cooling(self.intent, &self.plan.layers[self.layer], layer)?;
            self.cooling = Some((self.layer, cooling));
        }
        let fan_blend = self.cooling.map_or(0.0, |(_, c)| c.fan_blend);
        let policy = self
            .routing
            .zip(path_tool)
            .map_or(&self.recipe.process, |(job, tool)| {
                job.tools[usize::from(tool)].process(self.recipe)
            });
        let pwm = speeds::path_fan_pwm(policy, speed_role, layer, fan_blend);
        let mut n = 0;
        if let Some(ams) = self.bambu_ams {
            let needed = ams.slot_for_path(p);
            if needed != self.ams_active_slot {
                self.prefix[n] = Some(Action::AmsSwitch {
                    from: self.ams_active_slot,
                    to: needed,
                    layer,
                    path_index: self.path,
                });
                n += 1;
                self.ams_active_slot = needed;
                self.fan = Some(0);
                self.active_accel = None;
                self.prev_segment = None;
                self.position = None;
                if self.layer > 0 {
                    self.later_nozzle_done = true;
                }
            }
        }
        // The second layer's first path is preceded by the later-layer
        // targets when they differ from the first-layer ones.
        if let JobWorkflow::CompleteMarlin { job } = &self.intent.printer.workflow
            && self.layer > 0
        {
            if !self.later_nozzle_done {
                self.later_nozzle_done = true;
                let (nozzle_c, first_nozzle_c) = match self.bambu_ams {
                    Some(ams) => {
                        let s = &ams.slots[usize::from(self.ams_active_slot)];
                        (s.nozzle_temperature_c, s.first_layer_nozzle_temperature_c)
                    }
                    None => (
                        job.nozzle_temperature_c,
                        job.first_layer_nozzle_temperature_c,
                    ),
                };
                if nozzle_c != first_nozzle_c {
                    self.prefix[n] = Some(Action::NozzleTarget(nozzle_c));
                    n += 1;
                }
            }
            if !self.later_bed_done {
                self.later_bed_done = true;
                if job.bed_temperature_c != job.first_layer_bed_temperature_c {
                    self.prefix[n] = Some(Action::BedTarget(job.bed_temperature_c));
                    n += 1;
                }
            }
        }
        if let Some(job) = self.routing {
            let tool = job.tool_for_path(p)?;
            if self.previous_group != Some((layer, tool)) {
                self.prefix[n] = Some(Action::BeginTool { layer, tool });
                n += 1;
                self.position = Some(job.waste_end_mm(tool, p.physical_z_mm[1]));
                self.previous_group = Some((layer, tool));
            }
        }
        if self.fan != Some(pwm) {
            self.prefix[n] = Some(Action::Fan(pwm));
            n += 1;
            self.fan = Some(pwm);
        }
        if self.routing.is_none()
            && let Some(accels) = &self.recipe.role_accelerations
        {
            let travel_accel = accels.travel_mm_s2.round() as u32;
            if self.active_accel != Some(travel_accel) {
                self.prefix[n] = Some(Action::Acceleration(travel_accel));
                n += 1;
                self.active_accel = Some(travel_accel);
            }
        }
        if self.routing.is_some() {
            let previous = self
                .position
                .ok_or_else(|| super::failed("routed path entry lacks a known position"))?;
            self.prefix[n] = travel([previous[0], previous[1], self.safe_z]);
            self.prefix[n + 1] = travel([target[0], target[1], self.safe_z]);
            self.prefix[n + 2] = travel(target);
            self.loaded = true;
            return Ok(());
        }
        let retract = match (&self.recipe.process.retraction, self.position) {
            (
                RetractionPolicy::Enabled {
                    minimum_travel_mm, ..
                },
                Some(last),
            ) => super::distance(last, target) >= *minimum_travel_mm,
            _ => false,
        };
        let envelope = &self.intent.printer.build_envelope;
        let current_layer = &self.plan.layers[self.layer];
        if retract {
            let RetractionPolicy::Enabled {
                z_hop_mm,
                wipe_distance_mm,
                z_hop_style,
                ..
            } = self.recipe.process.retraction
            else {
                unreachable!()
            };
            let last = self.position.unwrap();
            let wipe_pt = expected_wipe_target(self.prev_segment, last, wipe_distance_mm, envelope);
            let travel_start = wipe_pt.unwrap_or(last);
            let corridor = if self.recipe.process.avoid_crossing_walls {
                expected_avoid_crossing_waypoint(current_layer, travel_start, target, envelope)
            } else {
                None
            };
            let moves: [Option<[f64; 3]>; 4] = if z_hop_mm > 0.0 {
                let z = travel_start[2].max(target[2]) + z_hop_mm;
                let lift = if z_hop_style == ZHopStyle::Sloped {
                    let aim = corridor.unwrap_or([target[0], target[1]]);
                    let d_xy = (aim[0] - travel_start[0]).hypot(aim[1] - travel_start[1]);
                    if d_xy > 0.5 {
                        let ramp = (2.0 * z_hop_mm).min(0.25 * d_xy);
                        [
                            travel_start[0] + (aim[0] - travel_start[0]) * (ramp / d_xy),
                            travel_start[1] + (aim[1] - travel_start[1]) * (ramp / d_xy),
                            z,
                        ]
                    } else {
                        [travel_start[0], travel_start[1], z]
                    }
                } else {
                    [travel_start[0], travel_start[1], z]
                };
                [
                    Some(lift),
                    corridor.map(|wp| [wp[0], wp[1], z]),
                    Some([target[0], target[1], z]),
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
            let expected_moves = moves.iter().filter(|m| m.is_some()).count() as u8;
            self.prefix[n] = Some(Action::Recovery {
                retract: true,
                layer,
                speed_role,
                wipe_target: wipe_pt,
                expected_moves,
            });
            n += 1;
            for p in moves.into_iter().flatten() {
                self.prefix[n] = travel(p);
                n += 1;
            }
            self.prefix[n] = Some(Action::Recovery {
                retract: false,
                layer,
                speed_role,
                wipe_target: None,
                expected_moves,
            });
            n += 1;
        } else {
            if self.recipe.process.avoid_crossing_walls
                && let Some(last) = self.position
                && let Some(wp) =
                    expected_avoid_crossing_waypoint(current_layer, last, target, envelope)
            {
                self.prefix[n] = travel([wp[0], wp[1], target[2]]);
                n += 1;
            }
            self.prefix[n] = travel(target);
            n += 1;
        }
        if let Some(accels) = &self.recipe.role_accelerations {
            let role_accel = accels.for_role(speed_role, p.exposed, layer).round() as u32;
            if self.active_accel != Some(role_accel) {
                self.prefix[n] = Some(Action::Acceleration(role_accel));
                self.active_accel = Some(role_accel);
            }
        }
        self.loaded = true;
        Ok(())
    }
}
impl Iterator for Expected<'_> {
    type Item = Result<Action, ManufacturingError>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(pending) = self.pending_move.take() {
                return Some(Ok(pending));
            }
            if let Some(pause_index) = self.pending_layer_pause.take() {
                return Some(Ok(Action::LayerPause { pause_index }));
            }
            if self.layer == self.end_layer {
                return None;
            }
            if self.layer_pause_checked_layer != Some(self.layer) {
                self.layer_pause_checked_layer = Some(self.layer);
                let layer_index = self.plan.layers[self.layer].index;
                if let Some(pause_index) = self
                    .recipe
                    .layer_pauses
                    .iter()
                    .position(|lp| lp.layer_index == layer_index)
                {
                    if self.recipe.layer_pauses[pause_index].message.is_some() {
                        self.pending_layer_pause = Some(pause_index);
                        return Some(Ok(Action::DisplayMessage { pause_index }));
                    }
                    return Some(Ok(Action::LayerPause { pause_index }));
                }
            }
            if let Some(ams) = self.bambu_ams
                && self.ams_frame_checked_layer != Some(self.layer)
            {
                self.ams_frame_checked_layer = Some(self.layer);
                let layer = &self.plan.layers[self.layer];
                if ams.prime_tower.is_some()
                    && self.last_ams_change.is_some_and(|lc| layer.index <= lc)
                    && !super::ams::layer_has_switch(layer, ams, self.ams_active_slot)
                {
                    self.position = None;
                    self.prev_segment = None;
                    self.active_accel = None;
                    return Some(Ok(Action::AmsTowerFrame {
                        layer: layer.index,
                        slot: self.ams_active_slot,
                    }));
                }
            }
            if let Some(job) = self.routing
                && !self.loaded
                && self.groups_started < 2
            {
                let next = self.plan.layers[self.layer]
                    .paths
                    .get(self.path)
                    .map(|p| job.tool_for_path(p))
                    .transpose();
                let next = match next {
                    Ok(value) => value,
                    Err(error) => {
                        self.layer = self.end_layer;
                        return Some(Err(error));
                    }
                };
                let order = self.plan.routing_tool_orders[self.layer];
                if self.groups_started == 0
                    || next.is_none_or(|tool| tool == order[self.groups_started as usize])
                {
                    let tool = order[self.groups_started as usize];
                    self.groups_started += 1;
                    self.position = Some(job.waste_end_mm(tool, self.plan.layers[self.layer].z_mm));
                    self.previous_group = Some((self.layer as u32, tool));
                    return Some(Ok(Action::BeginTool {
                        layer: self.layer as u32,
                        tool,
                    }));
                }
            }
            if self.path == self.plan.layers[self.layer].paths.len() {
                self.layer += 1;
                self.path = 0;
                self.groups_started = 0;
                continue;
            }
            if !self.loaded
                && let Err(error) = self.load()
            {
                self.layer = self.end_layer;
                return Some(Err(error));
            }
            while self.prefix_index < self.prefix.len() {
                let value = self.prefix[self.prefix_index];
                self.prefix_index += 1;
                if value.is_some() {
                    return value.map(Ok);
                }
            }
            let path = &self.plan.layers[self.layer].paths[self.path];
            if let Some(edge) = self.edges.as_mut().and_then(Iterator::next) {
                let edge_idx = self.edge - 1;
                let (source, target, scarf_fraction) = if let Some(ref sr) = self.scarf
                    && edge_idx < sr.prefix_edges
                {
                    let height = path.height_mm();
                    let z0 = path.physical_z_mm[0] + sr.vertex_height_fraction(edge_idx) * height;
                    let z1 = if edge_idx + 1 == sr.prefix_edges {
                        path.physical_z_mm[1]
                    } else {
                        path.physical_z_mm[0] + sr.vertex_height_fraction(edge_idx + 1) * height
                    };
                    (
                        [edge.points_mm[0][0], edge.points_mm[0][1], z0],
                        [edge.points_mm[1][0], edge.points_mm[1][1], z1],
                        Some(sr.ramp_edge_fraction(edge_idx)),
                    )
                } else {
                    (edge.points_mm[0], edge.points_mm[1], None)
                };
                let owner = match path.owner {
                    Some(DepositionOwner::RegionalSkinBridge {
                        region_index,
                        skin,
                        skin_first,
                    }) => Some(if skin_first == (self.edge == 1) {
                        DepositionOwner::MandatorySkin { skin }
                    } else {
                        DepositionOwner::Regional { region_index }
                    }),
                    owner => owner,
                };
                self.edge += 1;
                self.position = Some(target);
                self.prev_segment = Some((source, target));
                let connector = path.is_connector_edge(edge_idx);
                let overhang_band = if self.routing.is_some() {
                    0
                } else {
                    path.overhang_band(edge_idx)
                };
                let speed_role = speeds::speed_role(
                    self.recipe,
                    &self.plan.layers[self.layer],
                    path.kind,
                    path.owner,
                );
                let action = Action::Move {
                    connector,
                    target,
                    tool: self.routing.map(|_| self.previous_group.unwrap().1),
                    source: Some(source),
                    layer: self.layer as u32,
                    role: path.kind,
                    speed_role,
                    association: Some(Association {
                        path: self.path,
                        width: edge.width_mm,
                        physical_z: path.physical_z_mm,
                        owner,
                        exposed: path.exposed,
                        overhang_band,
                        scarf_fraction,
                        scarf_tail: false,
                    }),
                    closes_wall: path.owner == Some(DepositionOwner::Wall)
                        && path.points_mm.first() == path.points_mm.last()
                        && self.edge == path.points_mm.len(),
                    arc: path
                        .arcs
                        .iter()
                        .find(|run| run.first as usize + 2 == self.edge)
                        .copied(),
                };
                if self.routing.is_none() {
                    let fan_blend = self.cooling.map_or(0.0, |(_, c)| c.fan_blend);
                    let edge_pwm = speeds::edge_fan_pwm(
                        &self.recipe.process,
                        speed_role,
                        self.layer as u32,
                        fan_blend,
                        overhang_band,
                    );
                    if self.fan != Some(edge_pwm) {
                        self.fan = Some(edge_pwm);
                        self.pending_move = Some(action);
                        return Some(Ok(Action::Fan(edge_pwm)));
                    }
                }
                return Some(Ok(action));
            }
            if let Some(ref sr) = self.scarf
                && self.scarf_tail_edge < sr.prefix_edges
            {
                let edge_idx = self.scarf_tail_edge;
                let edges = match path.checked_edges() {
                    Ok(e) => e,
                    Err(err) => {
                        self.layer = self.end_layer;
                        return Some(Err(err));
                    }
                };
                let edge = edges.edge(edge_idx).unwrap();
                let source = edge.points_mm[0];
                let target = edge.points_mm[1];
                self.scarf_tail_edge += 1;
                self.position = Some(target);
                self.prev_segment = Some((source, target));
                let speed_role = speeds::speed_role(
                    self.recipe,
                    &self.plan.layers[self.layer],
                    path.kind,
                    path.owner,
                );
                let action = Action::Move {
                    connector: false,
                    target,
                    tool: None,
                    source: Some(source),
                    layer: self.layer as u32,
                    role: path.kind,
                    speed_role,
                    association: Some(Association {
                        path: self.path,
                        width: edge.width_mm,
                        physical_z: path.physical_z_mm,
                        owner: path.owner,
                        exposed: path.exposed,
                        overhang_band: 0,
                        scarf_fraction: Some(1.0 - sr.ramp_edge_fraction(edge_idx)),
                        scarf_tail: true,
                    }),
                    closes_wall: false,
                    arc: None,
                };
                return Some(Ok(action));
            }
            self.scarf = None;
            self.path += 1;
            self.loaded = false;
        }
    }
}

fn expected_wipe_target(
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
    (0..3)
        .all(|a| wp[a] >= envelope.min[a] && wp[a] <= envelope.max[a])
        .then_some(wp)
}

#[inline]
fn expected_seg_crosses(a: [f64; 2], b: [f64; 2], p: [f64; 2], q: [f64; 2]) -> bool {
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
    let denom = d1 - d2;
    if denom.abs() < 1e-12 {
        return false;
    }
    let t = d1 / denom;
    let ix = a[0] + t * (b[0] - a[0]);
    let iy = a[1] + t * (b[1] - a[1]);
    (ix - a[0]).hypot(iy - a[1]) > 1e-3 && (ix - b[0]).hypot(iy - b[1]) > 1e-3
}

fn expected_avoid_crossing_waypoint(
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
                    .any(|e| expected_seg_crosses(u, v, [e[0][0], e[0][1]], [e[1][0], e[1][1]]))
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
