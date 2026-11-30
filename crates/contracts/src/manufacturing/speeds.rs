// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! The declared deposition speed rule. Realization applies it and the
//! independent verifier recomputes it as policy, the way both consume
//! [`super::hatch_alternation_keys`]; the verifier still decodes and bounds
//! actual feed and volumetric flow from the emitted bytes itself.
//!
//! 1. Base speed: a role speed (outer/inner wall, sparse, solid/bottom and
//!    covered top skin, exposed top skin, support, bridge; skirt and brim
//!    take the outer-wall speed), capped by the first-layer wall (walls,
//!    skirt, brim) or infill speed on layer 0 and by the
//!    recipe's material print speed; without role speeds, the uniform print
//!    speed times the first-layer/bridge speed factors.
//! 2. Flow ceiling (single tool): an edge whose bead would exceed the
//!    effective volumetric flow limit slows to it, with a 1e-6 relative margin
//!    so rounded commands stay inside it. This is reported, never refused.
//! 3. Cooling (single tool): a layer whose deposition at those speeds takes
//!    less than the minimum layer time slows uniformly until it takes that
//!    long, but never below the minimum print speed (nor above an edge's own
//!    speed). Layer time counts deposition chords at their speeds only.
//!
//! All of these are software declarations, not measured cooling or flow.
use super::*;

/// A Bridge owned by a sparse process region (fraction below one): sparse
/// infill spanning the rows beneath it within the bridge limit, not a bridge
/// over a void. Its speed, fan and continuity follow sparse infill; flow
/// factors and bridge construction checks keep the Bridge role.
pub fn is_sparse_region_bridge(
    layer: &PrintLayer,
    kind: DepositionKind,
    owner: Option<DepositionOwner>,
) -> bool {
    match (kind, owner) {
        (DepositionKind::Bridge, Some(DepositionOwner::Regional { region_index })) => layer
            .region_coverage
            .process_regions
            .get(usize::from(region_index))
            .is_some_and(|region| region.fraction < 1.0),
        _ => false,
    }
}

/// The role a path's speed and fan follow. With role speeds, a sparse
/// region's Bridge ([`is_sparse_region_bridge`]) takes the sparse speed and
/// ordinary fan; every other path keeps its own role.
pub fn speed_role(
    recipe: &PlanarPrintRecipe,
    layer: &PrintLayer,
    kind: DepositionKind,
    owner: Option<DepositionOwner>,
) -> DepositionKind {
    if recipe.role_speeds.is_some() && is_sparse_region_bridge(layer, kind, owner) {
        DepositionKind::SparseFill
    } else {
        kind
    }
}

/// Relative margin under the volumetric flow ceiling for a flow-limited edge.
pub const FLOW_CEILING_MARGIN: f64 = 1e-6;

/// Nominal bead cross-section `(w-h)h + pi(h/2)^2`, before flow factors.
pub fn bead_area_mm2(width_mm: f64, height_mm: f64) -> f64 {
    (width_mm - height_mm) * height_mm + std::f64::consts::PI * (height_mm * 0.5).powi(2)
}

/// Flow multiplier and first-layer/bridge/ironing flow factors applied exactly once.
pub fn flow_factor(
    recipe: &PlanarPrintRecipe,
    process: &CapturedDepositionProcess<'_>,
    kind: DepositionKind,
    layer: u32,
) -> f64 {
    if kind == DepositionKind::Ironing {
        let iron_frac = recipe
            .top_surface
            .ironing
            .map_or(0.10, |iron| iron.flow_fraction);
        return process.flow_multiplier * iron_frac;
    }
    let mut flow = process.flow_multiplier;
    if layer == 0 {
        flow *= process.policy.first_layer_flow_factor;
    }
    if kind == DepositionKind::Bridge {
        flow *= process.policy.bridge_flow_factor;
    }
    flow
}

/// The role's speed before flow and cooling limits.
pub fn base_speed_mm_s(
    recipe: &PlanarPrintRecipe,
    process: &CapturedDepositionProcess<'_>,
    kind: DepositionKind,
    exposed: bool,
    layer: u32,
) -> f64 {
    if kind == DepositionKind::Ironing {
        let iron = recipe.top_surface.ironing.unwrap_or_default();
        return iron.speed_mm_s.min(process.speed_mm_s);
    }
    let Some(speeds) = &recipe.role_speeds else {
        let mut speed = process.speed_mm_s;
        if layer == 0 {
            speed *= process.policy.first_layer_speed_factor;
        }
        if kind == DepositionKind::Bridge {
            speed *= process.policy.bridge_speed_factor;
        }
        return speed;
    };
    let mut speed = match kind {
        DepositionKind::Perimeter if exposed => speeds.outer_wall_mm_s,
        DepositionKind::Perimeter | DepositionKind::SeparatorWall => speeds.inner_wall_mm_s,
        DepositionKind::SparseFill => speeds.sparse_infill_mm_s,
        DepositionKind::SolidFill | DepositionKind::BottomSkin => speeds.solid_infill_mm_s,
        // Only the exposed top surface takes the top speed; top skin under
        // the next layer's material is internal solid.
        DepositionKind::TopSkin if exposed => speeds.top_skin_mm_s,
        DepositionKind::TopSkin => speeds.solid_infill_mm_s,
        DepositionKind::Bridge => speeds.bridge_mm_s,
        DepositionKind::Support | DepositionKind::SupportInterface => speeds.support_mm_s,
        // First-layer loops: the outer-wall speed under the first-layer wall cap.
        DepositionKind::Skirt | DepositionKind::Brim => speeds.outer_wall_mm_s,
        DepositionKind::Ironing => speeds.top_skin_mm_s,
    };
    if layer == 0 {
        speed = speed.min(match kind {
            DepositionKind::Perimeter
            | DepositionKind::SeparatorWall
            | DepositionKind::Skirt
            | DepositionKind::Brim => speeds.first_layer_mm_s,
            _ => speeds.first_layer_infill_mm_s,
        });
    }
    speed.min(process.speed_mm_s)
}

/// The edge speed under the volumetric flow ceiling, and whether the ceiling
/// lowered it. Routed (fixed-dual) jobs keep their admitted base speed.
pub fn flow_limited_speed_mm_s(
    base_mm_s: f64,
    width_mm: f64,
    height_mm: f64,
    flow_factor: f64,
    max_volumetric_flow_mm3_s: f64,
    routed: bool,
) -> (f64, bool) {
    if routed {
        return (base_mm_s, false);
    }
    let ceiling = max_volumetric_flow_mm3_s / (bead_area_mm2(width_mm, height_mm) * flow_factor)
        * (1.0 - FLOW_CEILING_MARGIN);
    if ceiling.is_finite() && ceiling > 0.0 && ceiling < base_mm_s {
        (ceiling, true)
    } else {
        (base_mm_s, false)
    }
}

/// One layer's cooling decision.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayerCooling {
    /// Uniform speed scale in (0,1]; 1 when the layer is not slowed.
    pub scale: f64,
    /// Linear short-layer fan blend in [0, 1]: 0 at or above
    /// `fan_short_layer_time_s`, 1 at or below `minimum_layer_time_s` (or any
    /// layer under `fan_short_layer_time_s` when `minimum_layer_time_s` is not
    /// smaller), smoothly interpolated in between.
    pub fan_blend: f64,
    /// Deposition seconds at unslowed speeds.
    pub unslowed_seconds: f64,
}
impl LayerCooling {
    pub const NONE: Self = Self {
        scale: 1.0,
        fan_blend: 0.0,
        unslowed_seconds: 0.0,
    };
    pub fn slowed(&self) -> bool {
        self.scale < 1.0
    }
    pub fn short(&self) -> bool {
        self.fan_blend > 0.0
    }
    /// The cooled speed of an edge whose unslowed speed is `unslowed_mm_s`.
    pub fn speed_mm_s(&self, unslowed_mm_s: f64, minimum_print_speed_mm_s: f64) -> f64 {
        if self.scale < 1.0 {
            (unslowed_mm_s * self.scale).max(minimum_print_speed_mm_s.min(unslowed_mm_s))
        } else {
            unslowed_mm_s
        }
    }
}

/// Graduated overhang speed multiplier by severity band (`0` supported,
/// `1..=4` representing 10-25%, 25-50%, 50-75%, 75-100% unsupported width)
/// and job-level `PrintPriority`.
pub fn overhang_speed_factor(priority: PrintPriority, band: u8) -> f64 {
    let base: f64 = match band {
        0 => return 1.0,
        1 => 0.60,
        2 => 0.35,
        3 => 0.20,
        _ => 0.12,
    };
    match priority {
        PrintPriority::Fast => (base * 1.25).min(1.0),
        PrintPriority::Surface => base * 0.85,
        PrintPriority::Balanced | PrintPriority::Precision | PrintPriority::Strength => base,
    }
}

/// Edge speed after applying graduated overhang slowdown, floored at the
/// declared minimum print speed (never above `base_mm_s`).
pub fn overhang_edge_speed_mm_s(
    base_mm_s: f64,
    priority: PrintPriority,
    band: u8,
    minimum_print_speed_mm_s: f64,
) -> f64 {
    if band == 0 {
        return base_mm_s;
    }
    (base_mm_s * overhang_speed_factor(priority, band)).max(minimum_print_speed_mm_s.min(base_mm_s))
}

/// The unslowed speed of every deposition edge of `path` on layer `layer`,
/// with each edge's chord length: the input to the cooling rule.
pub fn unslowed_edges<'a>(
    intent: &'a ManufacturingIntent,
    path: &'a DepositionPath,
    owning: &PrintLayer,
    layer: u32,
) -> Result<impl Iterator<Item = (f64, f64, bool)> + 'a, ManufacturingError> {
    let process = intent.process_for_path(path)?;
    let routed = matches!(intent.printer.workflow, JobWorkflow::FixedDualMarlin { .. });
    let role = speed_role(&intent.recipe, owning, path.kind, path.owner);
    let base = base_speed_mm_s(&intent.recipe, &process, role, path.exposed, layer)
        .min(intent.printer.max_print_feed_mm_s);
    let flow = flow_factor(&intent.recipe, &process, path.kind, layer);
    let height = path.height_mm();
    let ceiling = process.max_volumetric_flow_mm3_s;
    let priority = intent.recipe.priority;
    let min_speed = intent.recipe.process.minimum_print_speed_mm_s;
    Ok(path.checked_edges()?.enumerate().map(move |(index, edge)| {
        let (a, b) = (edge.points_mm[0], edge.points_mm[1]);
        let length = (b[0] - a[0]).hypot(b[1] - a[1]).hypot(b[2] - a[2]);
        let edge_base = if routed {
            base
        } else {
            overhang_edge_speed_mm_s(base, priority, path.overhang_band(index), min_speed)
        };
        let (speed, limited) =
            flow_limited_speed_mm_s(edge_base, edge.width_mm, height, flow, ceiling, routed);
        (length, speed, limited)
    }))
}

/// The cooling decision for one scheduled layer (`index` is its position).
pub fn layer_cooling(
    intent: &ManufacturingIntent,
    layer: &PrintLayer,
    index: u32,
) -> Result<LayerCooling, ManufacturingError> {
    let policy = &intent.recipe.process;
    if matches!(intent.printer.workflow, JobWorkflow::FixedDualMarlin { .. })
        || (policy.minimum_layer_time_s == 0.0 && policy.fan_short_layer_time_s == 0.0)
    {
        return Ok(LayerCooling::NONE);
    }
    let mut seconds = 0.0;
    for path in &layer.paths {
        for (length, speed, _) in unslowed_edges(intent, path, layer, index)? {
            seconds += length / speed;
        }
    }
    if !seconds.is_finite() {
        return Err(invalid("layer deposition time is not finite"));
    }
    let scale = if seconds > 0.0 && seconds < policy.minimum_layer_time_s {
        seconds / policy.minimum_layer_time_s
    } else {
        1.0
    };
    let fan_blend = if seconds > 0.0
        && policy.fan_short_layer_time_s > 0.0
        && seconds < policy.fan_short_layer_time_s
    {
        if policy.fan_short_layer_time_s > policy.minimum_layer_time_s {
            ((policy.fan_short_layer_time_s - seconds)
                / (policy.fan_short_layer_time_s - policy.minimum_layer_time_s))
                .clamp(0.0, 1.0)
        } else {
            1.0
        }
    } else {
        0.0
    };
    Ok(LayerCooling {
        scale,
        fan_blend,
        unslowed_seconds: seconds,
    })
}

/// Uniform outer-wall speed cap for glossy/cosmetic surface finish.
///
/// When `intent.recipe.top_surface.uniform_outer_sheen` is enabled on a
/// single-tool workflow, computes each layer `index >= 1`'s cooled nominal
/// exposed outer-wall speed and returns the lower-quintile (20th-percentile)
/// outer-wall speed floored at `max(minimum_print_speed_mm_s, 0.35 * max_base)`.
/// Both realization and the independent verifier call this pure rule so outer
/// walls above layer 0 share uniform melt shear and gloss across stepped layers.
pub fn uniform_outer_wall_cap_mm_s(
    intent: &ManufacturingIntent,
    plan: &NormalizedPrintPlan,
) -> Result<Option<f64>, ManufacturingError> {
    if !intent.recipe.top_surface.uniform_outer_sheen
        || matches!(intent.printer.workflow, JobWorkflow::FixedDualMarlin { .. })
    {
        return Ok(None);
    }
    let min_speed = intent.recipe.process.minimum_print_speed_mm_s;
    let mut layer_speeds = Vec::new();
    let mut max_base = 0.0_f64;
    for layer in &plan.layers {
        if layer.index == 0 {
            continue;
        }
        let mut layer_outer_base: Option<f64> = None;
        for path in &layer.paths {
            if path.kind == DepositionKind::Perimeter && path.exposed {
                let process = intent.process_for_path(path)?;
                let base = base_speed_mm_s(
                    &intent.recipe,
                    &process,
                    DepositionKind::Perimeter,
                    true,
                    layer.index,
                )
                .min(intent.printer.max_print_feed_mm_s);
                let flow = flow_factor(&intent.recipe, &process, path.kind, layer.index);
                let width_mm = match &path.width {
                    WidthProfile::Constant { width_mm } => *width_mm,
                    WidthProfile::PerEdge { widths_mm } => widths_mm
                        .iter()
                        .copied()
                        .fold(intent.recipe.bead_width_mm, f64::max),
                };
                let (limited, _) = flow_limited_speed_mm_s(
                    base,
                    width_mm,
                    path.height_mm(),
                    flow,
                    process.max_volumetric_flow_mm3_s,
                    false,
                );
                layer_outer_base = Some(layer_outer_base.map_or(limited, |v| v.min(limited)));
                max_base = max_base.max(limited);
            }
        }
        let Some(outer_base) = layer_outer_base else {
            continue;
        };
        let cooling = layer_cooling(intent, layer, layer.index)?;
        layer_speeds.push(cooling.speed_mm_s(outer_base, min_speed));
    }
    if layer_speeds.len() < 2 {
        return Ok(None);
    }
    layer_speeds.sort_by(f64::total_cmp);
    let q_index = (layer_speeds.len() - 1) / 5;
    let floor = min_speed.max(max_base * 0.35);
    let cap = layer_speeds[q_index].max(floor);
    let highest = *layer_speeds.last().unwrap_or(&cap);
    if cap + 1e-6 < highest {
        Ok(Some(cap))
    } else {
        Ok(None)
    }
}

/// Apply the uniform outer-sheen speed cap to exposed outer-wall edges above layer 0.
pub fn apply_outer_sheen_cap(
    speed_mm_s: f64,
    kind: DepositionKind,
    exposed: bool,
    layer: u32,
    cap_mm_s: Option<f64>,
) -> f64 {
    if layer >= 1 && kind == DepositionKind::Perimeter && exposed {
        cap_mm_s.map_or(speed_mm_s, |cap| speed_mm_s.min(cap))
    } else {
        speed_mm_s
    }
}

/// The part-fan PWM queued for a path: bridge fan, first-layer fan, else the
/// linear short-layer blend between `fan_after_first_layers` and
/// `fan_short_layer_pwm`, smoothly ramped from `fan_first_layers` over
/// `fan_ramp_layers` layers above layer 0.
pub fn path_fan_pwm(
    policy: &ProcessPolicy,
    kind: DepositionKind,
    layer: u32,
    fan_blend: f64,
) -> u8 {
    if kind == DepositionKind::Bridge {
        return policy.bridge_fan_pwm;
    }
    if layer == 0 {
        return policy.fan_first_layers;
    }
    let min_pwm = f64::from(policy.fan_after_first_layers);
    let max_pwm = f64::from(policy.fan_short_layer_pwm);
    let blend = fan_blend.clamp(0.0, 1.0);
    let steady = min_pwm + (max_pwm - min_pwm) * blend;
    let ramped = if policy.fan_ramp_layers > 0 && layer < policy.fan_ramp_layers {
        let first = f64::from(policy.fan_first_layers);
        let t = f64::from(layer) / f64::from(policy.fan_ramp_layers);
        first + (steady - first) * t
    } else {
        steady
    };
    ramped.round().clamp(0.0, 255.0) as u8
}

/// The part-fan PWM queued for one edge, interpolating upward toward
/// `policy.bridge_fan_pwm` proportionally to `overhang_band` (`1..=4`)
/// above layer 0.
pub fn edge_fan_pwm(
    policy: &ProcessPolicy,
    kind: DepositionKind,
    layer: u32,
    fan_blend: f64,
    overhang_band: u8,
) -> u8 {
    let base = path_fan_pwm(policy, kind, layer, fan_blend);
    if overhang_band == 0 || layer == 0 || kind == DepositionKind::Bridge {
        return base;
    }
    let target = policy.bridge_fan_pwm.max(base);
    let t = (f64::from(overhang_band.min(4)) / 4.0).clamp(0.0, 1.0);
    let boosted = f64::from(base) + (f64::from(target) - f64::from(base)) * t;
    boosted.round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_policy() -> ProcessPolicy {
        ProcessPolicy {
            first_layer_speed_factor: 0.5,
            first_layer_flow_factor: 1.0,
            fan_first_layers: 0,
            fan_after_first_layers: 100,
            fan_ramp_layers: 4,
            avoid_crossing_walls: false,
            bridge_speed_factor: 0.5,
            bridge_flow_factor: 0.9,
            bridge_fan_pwm: 255,
            max_bridge_span_mm: 10.0,
            retraction: RetractionPolicy::Disabled,
            minimum_layer_time_s: 10.0,
            minimum_print_speed_mm_s: 10.0,
            fan_short_layer_time_s: 30.0,
            fan_short_layer_pwm: 200,
        }
    }

    #[test]
    fn path_fan_pwm_ramps_over_initial_layers_and_blends_short_layers_linearly() {
        let p = test_policy();
        // Layer 0 always uses first-layer fan; bridges always use bridge fan.
        assert_eq!(path_fan_pwm(&p, DepositionKind::Perimeter, 0, 0.0), 0);
        assert_eq!(path_fan_pwm(&p, DepositionKind::Bridge, 0, 0.0), 255);
        assert_eq!(path_fan_pwm(&p, DepositionKind::Bridge, 1, 0.0), 255);
        // Linear ramp across layers 1..=4 (0 -> 25 -> 50 -> 75 -> 100).
        assert_eq!(path_fan_pwm(&p, DepositionKind::Perimeter, 1, 0.0), 25);
        assert_eq!(path_fan_pwm(&p, DepositionKind::Perimeter, 2, 0.0), 50);
        assert_eq!(path_fan_pwm(&p, DepositionKind::Perimeter, 3, 0.0), 75);
        assert_eq!(path_fan_pwm(&p, DepositionKind::Perimeter, 4, 0.0), 100);
        assert_eq!(path_fan_pwm(&p, DepositionKind::Perimeter, 10, 0.0), 100);
        // Short-layer linear blend at steady state (100 -> 150 -> 200).
        assert_eq!(path_fan_pwm(&p, DepositionKind::Perimeter, 10, 0.5), 150);
        assert_eq!(path_fan_pwm(&p, DepositionKind::Perimeter, 10, 1.0), 200);
        // Ramp composes with short-layer blend on layer 2 (50% of 200 = 100).
        assert_eq!(path_fan_pwm(&p, DepositionKind::Perimeter, 2, 1.0), 100);
    }

    #[test]
    fn role_accelerations_derive_monotonically_across_priorities_and_kinematics() {
        for corexy in [true, false] {
            let max_a = if corexy { 10_000.0 } else { 4_000.0 };
            let surface = RoleAccelerations::derive(PrintPriority::Surface, corexy, max_a);
            let precision = RoleAccelerations::derive(PrintPriority::Precision, corexy, max_a);
            let balanced = RoleAccelerations::derive(PrintPriority::Balanced, corexy, max_a);
            let fast = RoleAccelerations::derive(PrintPriority::Fast, corexy, max_a);
            for a in [surface, precision, balanced, fast] {
                a.validate(max_a).unwrap();
                assert!(a.first_layer_mm_s2 <= a.outer_wall_mm_s2);
                assert!(a.outer_wall_mm_s2 <= a.travel_mm_s2);
            }
            assert!(surface.outer_wall_mm_s2 <= precision.outer_wall_mm_s2);
            assert!(precision.outer_wall_mm_s2 <= balanced.outer_wall_mm_s2);
            assert!(balanced.outer_wall_mm_s2 <= fast.outer_wall_mm_s2);
        }
    }

    #[test]
    fn overhang_speed_and_fan_scale_monotonically_and_survive_rotation_and_reversal() {
        let p = test_policy();
        assert_eq!(overhang_speed_factor(PrintPriority::Balanced, 0), 1.0);
        let f1 = overhang_speed_factor(PrintPriority::Balanced, 1);
        let f2 = overhang_speed_factor(PrintPriority::Balanced, 2);
        let f3 = overhang_speed_factor(PrintPriority::Balanced, 3);
        let f4 = overhang_speed_factor(PrintPriority::Balanced, 4);
        assert!(1.0 > f1 && f1 > f2 && f2 > f3 && f3 > f4 && f4 > 0.0);
        assert!(
            overhang_speed_factor(PrintPriority::Surface, 2)
                < overhang_speed_factor(PrintPriority::Balanced, 2)
        );
        assert!(
            overhang_speed_factor(PrintPriority::Fast, 2)
                > overhang_speed_factor(PrintPriority::Balanced, 2)
        );
        // On layer 10 with base fan 100 and bridge fan 255, overhang band 2 boosts halfway (~178) and band 4 hits 255.
        assert_eq!(edge_fan_pwm(&p, DepositionKind::Perimeter, 10, 0.0, 0), 100);
        assert_eq!(edge_fan_pwm(&p, DepositionKind::Perimeter, 10, 0.0, 2), 178);
        assert_eq!(edge_fan_pwm(&p, DepositionKind::Perimeter, 10, 0.0, 4), 255);
        // Layer 0 stays at first-layer fan regardless of overhang band.
        assert_eq!(edge_fan_pwm(&p, DepositionKind::Perimeter, 0, 0.0, 4), 0);

        // Rotate and reverse preserve per-edge overhang band mapping on a closed loop.
        let mut path = DepositionPath {
            material_domain: None,
            kind: DepositionKind::Perimeter,
            owner: Some(DepositionOwner::Wall),
            width: WidthProfile::Constant { width_mm: 0.45 },
            physical_z_mm: [0.2, 0.4],
            points_mm: vec![
                [0.0, 0.0, 0.4],
                [10.0, 0.0, 0.4],
                [10.0, 10.0, 0.4],
                [0.0, 10.0, 0.4],
                [0.0, 0.0, 0.4],
            ],
            arcs: Vec::new(),
            exposed: true,
            connectors: Vec::new(),
            overhangs: vec![OverhangRun {
                first: 1,
                last: 3,
                band: 3,
            }],
            ams_slot: None,
        };
        path.validate_overhangs().unwrap();
        path.rotate_closed(2).unwrap();
        path.validate_overhangs().unwrap();
        assert_eq!(path.overhang_band(0), 3);
        assert_eq!(path.overhang_band(1), 0);
        assert_eq!(path.overhang_band(2), 0);
        assert_eq!(path.overhang_band(3), 3);
        path.reverse();
        path.validate_overhangs().unwrap();
        assert_eq!(path.overhang_band(0), 3);
        assert_eq!(path.overhang_band(1), 0);
        assert_eq!(path.overhang_band(2), 0);
        assert_eq!(path.overhang_band(3), 3);
    }
}
