// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

use super::{ManufacturingError, PrinterSpecification, invalid, positive};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessPolicy {
    pub first_layer_speed_factor: f64,
    pub first_layer_flow_factor: f64,
    pub fan_first_layers: u8,
    pub fan_after_first_layers: u8,
    pub bridge_speed_factor: f64,
    pub bridge_flow_factor: f64,
    pub bridge_fan_pwm: u8,
    pub max_bridge_span_mm: f64,
    pub retraction: RetractionPolicy,
    /// Cooling slowdown: a layer whose deposition would take less than this
    /// is slowed uniformly until it takes this long, never below
    /// `minimum_print_speed_mm_s` (nor above its unslowed speed). Zero
    /// disables the slowdown. Single-tool workflows only.
    pub minimum_layer_time_s: f64,
    pub minimum_print_speed_mm_s: f64,
    /// Layers whose unslowed deposition takes less than this run the part
    /// fan at `fan_short_layer_pwm` (the maximum fan) instead of
    /// `fan_after_first_layers` (the minimum). Zero disables.
    pub fan_short_layer_time_s: f64,
    pub fan_short_layer_pwm: u8,
    /// Number of layers above layer 0 over which ordinary part cooling ramps
    /// linearly from `fan_first_layers` to target PWM (preventing layer-1
    /// thermal shock and warping). Zero steps directly on layer 1.
    pub fan_ramp_layers: u32,
    /// Route same-layer travels through interior corridors when a direct move
    /// would cross an exposed outer wall (bounded detour).
    pub avoid_crossing_walls: bool,
}
/// Trajectory used when lifting the nozzle for a retraction Z-hop.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ZHopStyle {
    /// Straight vertical lift before horizontal travel.
    #[default]
    Vertical,
    /// 45° sloped lift along the travel vector to break stringing wisps.
    Sloped,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RetractionPolicy {
    Disabled,
    Enabled {
        distance_mm: f64,
        speed_mm_s: f64,
        minimum_travel_mm: f64,
        z_hop_mm: f64,
        /// Distance to wipe backward along the finished bead while retracting
        /// (0.0 disables wipe and emits a stationary retract).
        wipe_distance_mm: f64,
        /// Vertical vs sloped Z-hop trajectory when `z_hop_mm > 0`.
        z_hop_style: ZHopStyle,
    },
}
/// Default overhang angle from vertical (degrees) above which surfaces demand support.
pub const DEFAULT_OVERHANG_THRESHOLD_DEG: f64 = 45.0;

fn default_overhang_threshold_deg() -> f64 {
    DEFAULT_OVERHANG_THRESHOLD_DEG
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SupportPolicy {
    Disabled,
    Breakaway {
        density: f64,
        xy_clearance_mm: f64,
        z_gap_mm: f64,
        interface_thickness_mm: f64,
        /// Restrict support roots strictly to the build plate (never root on lower part faces).
        #[serde(default)]
        build_plate_only: bool,
        /// Overhang threshold angle measured from vertical in degrees (`15.0..=80.0`, default `45.0`).
        #[serde(default = "default_overhang_threshold_deg")]
        overhang_threshold_deg: f64,
    },
}
impl ProcessPolicy {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        positive(&[
            self.first_layer_speed_factor,
            self.first_layer_flow_factor,
            self.bridge_speed_factor,
            self.bridge_flow_factor,
            self.max_bridge_span_mm,
            self.minimum_print_speed_mm_s,
        ])?;
        if self.first_layer_speed_factor > 1.0 || self.bridge_speed_factor > 1.0 {
            return Err(invalid("process speed factors must be in (0,1]"));
        }
        for time in [self.minimum_layer_time_s, self.fan_short_layer_time_s] {
            if !time.is_finite() || !(0.0..=3600.0).contains(&time) {
                return Err(invalid(
                    "cooling layer times must be finite seconds in [0,3600]",
                ));
            }
        }
        if !(self.minimum_print_speed_mm_s * 60.0).is_finite()
            || self.minimum_print_speed_mm_s * 60.0 < 0.000001
        {
            return Err(invalid(
                "minimum print speed cannot be represented at declared precision",
            ));
        }
        if self.fan_ramp_layers > 64 {
            return Err(invalid("fan_ramp_layers must be at most 64"));
        }
        self.retraction.validate()?;
        Ok(())
    }
    pub fn validate_printer(
        &self,
        printer: &PrinterSpecification,
    ) -> Result<(), ManufacturingError> {
        self.validate()?;
        if let RetractionPolicy::Enabled {
            speed_mm_s,
            z_hop_mm,
            ..
        } = self.retraction
            && (speed_mm_s > printer.max_travel_feed_mm_s
                || !(speed_mm_s * 60.0).is_finite()
                || (speed_mm_s * 60_000_000.0).round() / 1_000_000.0 / 60.0
                    > printer.max_travel_feed_mm_s
                || z_hop_mm > printer.build_envelope.max[2] - printer.build_envelope.min[2])
        {
            return Err(invalid("retraction exceeds printer feed or Z envelope"));
        }
        Ok(())
    }
}
impl RetractionPolicy {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if let Self::Enabled {
            distance_mm,
            speed_mm_s,
            minimum_travel_mm,
            z_hop_mm,
            wipe_distance_mm,
            ..
        } = *self
        {
            positive(&[distance_mm, speed_mm_s, minimum_travel_mm])?;
            if !z_hop_mm.is_finite()
                || z_hop_mm < 0.0
                || !wipe_distance_mm.is_finite()
                || !(0.0..=10.0).contains(&wipe_distance_mm)
                || distance_mm < 0.00000001
                || !(speed_mm_s * 60.0).is_finite()
                || speed_mm_s * 60.0 < 0.000001
                || minimum_travel_mm < 0.000001
                || (z_hop_mm > 0.0 && z_hop_mm < 0.000001)
            {
                return Err(invalid(
                    "retraction policy exceeds serialized precision or numeric range",
                ));
            }
        }
        Ok(())
    }
}
impl SupportPolicy {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if let Self::Breakaway {
            density,
            xy_clearance_mm,
            z_gap_mm,
            interface_thickness_mm,
            build_plate_only: _,
            overhang_threshold_deg,
        } = *self
        {
            positive(&[density, xy_clearance_mm, interface_thickness_mm])?;
            if density > 1.0 || !z_gap_mm.is_finite() || z_gap_mm < 0.0 {
                return Err(invalid("invalid breakaway support density or Z gap"));
            }
            if !overhang_threshold_deg.is_finite()
                || !(15.0..=80.0).contains(&overhang_threshold_deg)
            {
                return Err(invalid(
                    "breakaway support overhang_threshold_deg must lie in 15..=80 degrees",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreflightSeverity {
    Error,
    Warning,
    Info,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreflightDisposition {
    Admitted,
    Refused,
    Unresolved,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreflightEvidence {
    NotEvaluated,
    Certified,
    Unsupported,
    Indeterminate,
    Failed,
    /// ADR012: admitted within the recorded tolerance policy, not exactly certified.
    Tolerant,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PreflightCheck {
    pub code: String,
    pub severity: PreflightSeverity,
    pub evidence: PreflightEvidence,
    pub required: bool,
    pub message: String,
    pub occurrence_id: Option<crate::geometry::OccurrenceId>,
    pub face_id: Option<crate::geometry::FaceId>,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PreflightReport {
    pub input_revision: crate::project::ProjectRevision,
    pub disposition: PreflightDisposition,
    pub software_only: bool,
    #[serde(deserialize_with = "checks")]
    pub checks: Vec<PreflightCheck>,
}
fn checks<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<PreflightCheck>, D::Error> {
    super::bounded_vec::<D, _, 256>(d)
}
impl PreflightReport {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.checks.len() > 256 {
            return Err(super::resource("preflight check budget exceeded"));
        }
        if !self.software_only || self.checks.is_empty() {
            return Err(invalid(
                "invalid preflight software qualification or empty checks",
            ));
        }
        let mut expected = PreflightDisposition::Admitted;
        for check in self.checks.iter().filter(|check| check.required) {
            match check.evidence {
                PreflightEvidence::Unsupported | PreflightEvidence::Failed => {
                    expected = PreflightDisposition::Refused;
                    break;
                }
                PreflightEvidence::NotEvaluated | PreflightEvidence::Indeterminate => {
                    expected = PreflightDisposition::Unresolved;
                }
                PreflightEvidence::Certified | PreflightEvidence::Tolerant => {}
            }
        }
        if self.disposition != expected {
            return Err(invalid(
                "preflight disposition does not match required evidence",
            ));
        }
        for check in &self.checks {
            super::label(&check.code)?;
            if check.message.is_empty()
                || check.message.len() > super::MAX_MANUFACTURING_ERROR_BYTES
                || check.message.chars().any(char::is_control)
            {
                return Err(invalid("invalid preflight message"));
            }
        }
        Ok(())
    }
}

impl super::ManufacturingIntent {
    /// Resolve the same-material automatic-support starting construction into
    /// explicit captured fields. Existing authored/saved policies are unchanged.
    /// These process defaults are not a physical material calibration.
    pub fn automatic_support_policy(&self) -> Result<SupportPolicy, ManufacturingError> {
        if !self.printer.capabilities.generated_supports {
            return Err(invalid(
                "the selected printer does not declare generated supports",
            ));
        }
        let height = self.select_layer_height()?.height_mm;
        let policy = SupportPolicy::Breakaway {
            density: 0.3,
            xy_clearance_mm: self.recipe.bead_width_mm * (2.0 / 3.0),
            z_gap_mm: height,
            interface_thickness_mm: 2.0 * height,
            build_plate_only: false,
            overhang_threshold_deg: DEFAULT_OVERHANG_THRESHOLD_DEG,
        };
        policy.validate()?;
        Ok(policy)
    }
}
