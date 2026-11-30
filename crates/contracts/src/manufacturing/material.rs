// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Captured single-tool process declarations, not physical material qualification.
use super::*;

pub const MATERIAL_RESOLVER_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MaterialDefinition {
    pub id: String,
    pub revision: String,
    pub manufacturer: String,
    pub product: String,
    pub polymer_family: String,
    pub filler: Option<MaterialFiller>,
    pub filament_diameter_mm: f64,
    pub requires_abrasion_resistant_nozzle: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MaterialFiller {
    pub kind: MaterialFillerKind,
    pub mass_fraction: Option<f64>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MaterialFillerKind {
    CarbonFiber,
    GlassFiber,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MaterialToolSetup {
    pub hotend_id: String,
    pub nozzle_material: String,
    pub abrasion_resistant_nozzle: bool,
    pub cooling_configuration_id: String,
    /// The installed extruder drive; it selects the profile's retraction.
    pub extruder_drive: ExtruderDrive,
}
/// How the extruder pushes filament to the hotend: direct drive at the
/// toolhead, or through a Bowden tube (longer retraction).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExtruderDrive {
    DirectDrive,
    Bowden,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, TS, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MaterialProfileSourceKind {
    SyntheticTest,
    ImportedRecommendation,
    OperatorDeclaration,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MaterialProfileSource {
    pub kind: MaterialProfileSourceKind,
    pub source_id: String,
    pub source_revision: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MaterialProcessProfile {
    pub id: String,
    pub revision: String,
    pub material: MaterialDefinition,
    /// Compatibility key: nozzle diameter class plus the hotend/nozzle
    /// material/cooling class below and the material's polymer family. A
    /// profile is never bound to one printer identity or revision, so editing
    /// a printer's other facts keeps its profiles.
    pub nozzle_diameter_mm: f64,
    pub hotend_id: String,
    pub nozzle_material: String,
    pub cooling_configuration_id: String,
    pub deposition_limits: DepositionLimits,
    pub nozzle_temperature_c: f64,
    /// Zero is an off bed (the material prints unheated).
    pub bed_temperature_c: f64,
    pub first_layer_nozzle_temperature_c: f64,
    pub first_layer_bed_temperature_c: f64,
    /// Non-oozing nozzle temperature while the bed heats, homes and probes.
    pub standby_nozzle_temperature_c: f64,
    /// The material cannot print on an unheated bed.
    pub requires_heated_bed: bool,
    /// The material's cap on every deposition speed.
    pub print_speed_mm_s: f64,
    pub flow_multiplier: f64,
    pub max_volumetric_flow_mm3_s: f64,
    /// Direct-drive process; `bowden_retraction` replaces its retraction on
    /// a Bowden setup.
    pub process: ProcessPolicy,
    pub bowden_retraction: RetractionPolicy,
    pub source: MaterialProfileSource,
}
/// Explicit overrides are captured; absence retains the selected profile value.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MaterialProfileOverrides {
    pub nozzle_temperature_c: Option<f64>,
    pub bed_temperature_c: Option<f64>,
    pub print_speed_mm_s: Option<f64>,
    pub flow_multiplier: Option<f64>,
    pub process: Option<ProcessPolicy>,
    pub first_layer_nozzle_temperature_c: Option<f64>,
    pub first_layer_bed_temperature_c: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MaterialProfileSelection {
    pub profile: MaterialProcessProfile,
    pub setup: MaterialToolSetup,
    pub overrides: MaterialProfileOverrides,
    /// Optional declared 8-bit sRGB filament swatch (carried from a project
    /// filament's explicit sRGB appearance for delivery metadata; never
    /// influences manufacturing geometry or optical calibration).
    pub display_srgb: Option<[u8; 3]>,
    /// Optional declared filament spool cost in USD per kilogram (metadata only;
    /// never influences manufacturing geometry or process settings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cost_per_kg_usd: Option<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResolvedMaterialProfile {
    pub resolver_version: u32,
    pub selection: MaterialProfileSelection,
}
impl MaterialProfileSelection {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        self.profile.validate()?;
        self.setup.validate()?;
        self.overrides.validate()?;
        if self
            .cost_per_kg_usd
            .is_some_and(|v| !v.is_finite() || !(0.0..=100_000.0).contains(&v))
        {
            return Err(invalid(
                "filament cost per kg must be finite and in 0..=100000 USD",
            ));
        }
        let p = &self.profile;
        let m = &p.material;
        if m.requires_abrasion_resistant_nozzle && !self.setup.abrasion_resistant_nozzle {
            return Err(invalid(
                "selected material requires a declared abrasion-resistant nozzle",
            ));
        }
        if p.cooling_configuration_id != self.setup.cooling_configuration_id
            || p.hotend_id != self.setup.hotend_id
            || p.nozzle_material != self.setup.nozzle_material
        {
            return Err(invalid(
                "material profile hotend/nozzle material/cooling does not match installed setup",
            ));
        }
        json_bytes(self, MAX_PROFILE_JSON_BYTES as usize)?;
        Ok(())
    }
    /// Profile versus explicit override is determined for each supported
    /// value. Without an explicit process, a Bowden setup takes the
    /// profile's Bowden retraction.
    pub fn process(&self) -> ProcessPolicy {
        if let Some(process) = &self.overrides.process {
            return process.clone();
        }
        let mut process = self.profile.process.clone();
        if self.setup.extruder_drive == ExtruderDrive::Bowden {
            process.retraction = self.profile.bowden_retraction.clone();
        }
        process
    }
    /// The explicit or profile process without the Bowden substitution: a
    /// fixed-dual tool's process (its hotends are direct-drive).
    pub fn declared_process(&self) -> &ProcessPolicy {
        self.overrides
            .process
            .as_ref()
            .unwrap_or(&self.profile.process)
    }
    pub fn first_layer_nozzle_temperature_c(&self) -> f64 {
        self.overrides
            .first_layer_nozzle_temperature_c
            .unwrap_or(self.profile.first_layer_nozzle_temperature_c)
    }
    pub fn first_layer_bed_temperature_c(&self) -> f64 {
        self.overrides
            .first_layer_bed_temperature_c
            .unwrap_or(self.profile.first_layer_bed_temperature_c)
    }
    pub fn print_speed_mm_s(&self) -> f64 {
        self.overrides
            .print_speed_mm_s
            .unwrap_or(self.profile.print_speed_mm_s)
    }
    pub fn flow_multiplier(&self) -> f64 {
        self.overrides
            .flow_multiplier
            .unwrap_or(self.profile.flow_multiplier)
    }
    pub fn nozzle_temperature_c(&self) -> f64 {
        self.overrides
            .nozzle_temperature_c
            .unwrap_or(self.profile.nozzle_temperature_c)
    }
    pub fn bed_temperature_c(&self) -> f64 {
        self.overrides
            .bed_temperature_c
            .unwrap_or(self.profile.bed_temperature_c)
    }
}
impl ResolvedMaterialProfile {
    pub fn validate_for(&self, intent: &ManufacturingIntent) -> Result<(), ManufacturingError> {
        self.selection.validate()?;
        let s = &self.selection;
        let p = &s.profile;
        let r = &intent.recipe;
        if self.resolver_version != MATERIAL_RESOLVER_VERSION {
            return Err(invalid("unsupported material resolver version"));
        }
        if p.nozzle_diameter_mm != intent.printer.nozzle_diameter_mm {
            return Err(invalid(
                "material profile nozzle diameter differs from the selected printer nozzle",
            ));
        }
        if r.material_id != p.material.id
            || r.material_revision != p.material.revision
            || r.filament_diameter_mm != p.material.filament_diameter_mm
            || r.print_speed_mm_s != s.print_speed_mm_s()
            || r.flow_multiplier != s.flow_multiplier()
            || r.process != s.process()
        {
            return Err(invalid(
                "recipe disagrees with captured material profile/explicit overrides",
            ));
        }
        let JobWorkflow::CompleteMarlin { job } = &intent.printer.workflow else {
            return Err(invalid(
                "material profile resolution currently requires a complete single-extruder Marlin job",
            ));
        };
        let standby_ok = job.lifecycle.start.iter().all(|step| match step {
            LifecycleStep::NozzleTarget { standby_c } | LifecycleStep::NozzleWait { standby_c } => {
                standby_c.is_none_or(|t| t == p.standby_nozzle_temperature_c)
            }
            _ => true,
        });
        if job.nozzle_temperature_c != s.nozzle_temperature_c()
            || job.bed_temperature_c != s.bed_temperature_c()
            || job.first_layer_nozzle_temperature_c != s.first_layer_nozzle_temperature_c()
            || job.first_layer_bed_temperature_c != s.first_layer_bed_temperature_c()
            || !standby_ok
        {
            return Err(invalid(
                "job thermal targets disagree with captured material profile/explicit overrides",
            ));
        }
        if p.requires_heated_bed && job.maximum_bed_temperature_c == 0.0 {
            return Err(invalid(
                "the material requires a heated bed and the printer declares none",
            ));
        }
        Ok(())
    }
}
pub(super) fn captured_material_profile<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<ResolvedMaterialProfile>, D::Error> {
    Option::<ResolvedMaterialProfile>::deserialize(d)
}

impl MaterialDefinition {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        for v in [
            &self.id,
            &self.revision,
            &self.manufacturer,
            &self.product,
            &self.polymer_family,
        ] {
            label(v)?;
        }
        positive(&[self.filament_diameter_mm])?;
        if let Some(filler) = &self.filler {
            filler.validate()?;
        }
        Ok(())
    }
}
impl MaterialFiller {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self
            .mass_fraction
            .is_some_and(|v| !v.is_finite() || v <= 0.0 || v >= 1.0)
        {
            return Err(invalid(
                "material filler mass fraction must be finite in (0,1)",
            ));
        }
        Ok(())
    }
}
impl MaterialToolSetup {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        label(&self.hotend_id)?;
        label(&self.nozzle_material)?;
        label(&self.cooling_configuration_id)
    }
}
impl MaterialProfileSource {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        label(&self.source_id)?;
        label(&self.source_revision)
    }
}
impl MaterialProcessProfile {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        for v in [
            &self.id,
            &self.revision,
            &self.cooling_configuration_id,
            &self.hotend_id,
            &self.nozzle_material,
        ] {
            label(v)?;
        }
        self.material.validate()?;
        self.source.validate()?;
        self.process.validate()?;
        self.deposition_limits.validate()?;
        self.bowden_retraction.validate()?;
        positive(&[
            self.nozzle_diameter_mm,
            self.nozzle_temperature_c,
            self.first_layer_nozzle_temperature_c,
            self.standby_nozzle_temperature_c,
            self.print_speed_mm_s,
            self.flow_multiplier,
            self.max_volumetric_flow_mm3_s,
        ])?;
        let nozzles = [
            self.nozzle_temperature_c,
            self.first_layer_nozzle_temperature_c,
            self.standby_nozzle_temperature_c,
        ];
        let beds = [self.bed_temperature_c, self.first_layer_bed_temperature_c];
        if nozzles.iter().any(|t| *t > 500.0 || t.fract() != 0.0)
            || beds
                .iter()
                .any(|t| !t.is_finite() || *t < 0.0 || *t > 200.0 || t.fract() != 0.0)
            || (self.requires_heated_bed && beds.contains(&0.0))
        {
            return Err(invalid(
                "material profile thermal targets require bounded integral Celsius",
            ));
        }
        Ok(())
    }
}
impl MaterialProfileOverrides {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        for v in [
            self.nozzle_temperature_c,
            self.first_layer_nozzle_temperature_c,
            self.print_speed_mm_s,
            self.flow_multiplier,
        ]
        .into_iter()
        .flatten()
        {
            positive(&[v])?;
        }
        // An explicit zero bed is off: an unheated machine or material choice.
        for v in [self.bed_temperature_c, self.first_layer_bed_temperature_c]
            .into_iter()
            .flatten()
        {
            if !v.is_finite() || v < 0.0 {
                return Err(invalid("bed temperature overrides are zero or positive"));
            }
        }
        for v in [
            self.nozzle_temperature_c,
            self.first_layer_nozzle_temperature_c,
            self.bed_temperature_c,
            self.first_layer_bed_temperature_c,
        ]
        .into_iter()
        .flatten()
        {
            if v.fract() != 0.0 {
                return Err(invalid(
                    "material thermal overrides require integral Celsius",
                ));
            }
        }
        if let Some(p) = &self.process {
            p.validate()?;
        }
        Ok(())
    }
}
impl ResolvedMaterialProfile {
    pub fn validate(&self) -> Result<(), ManufacturingError> {
        if self.resolver_version != MATERIAL_RESOLVER_VERSION {
            return Err(invalid("unsupported material resolver version"));
        }
        self.selection.validate()
    }
}

pub(super) fn captured_hardware<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<std::sync::Arc<crate::hardware::ProjectHardwareCapture>>, D::Error> {
    serde::Deserialize::deserialize(d)
}

/// Generic process profiles for the common polymer families, one per nozzle
/// class (authored in `data/material-profiles.ts`, cited sources inside).
pub fn generic_material_profiles() -> Result<Vec<MaterialProcessProfile>, String> {
    let profiles: Vec<MaterialProcessProfile> =
        serde_json::from_str(include_str!("../../data/material-profiles.json"))
            .map_err(|e| e.to_string())?;
    for profile in &profiles {
        profile.validate().map_err(|e| e.to_string())?;
    }
    Ok(profiles)
}

/// Generic polymer filament density in g/cm³ for recognized polymer families.
/// Single source of truth shared by delivery packaging, CLI reporting, and
/// workbench cost/weight estimates. Returns `None` for unrecognized polymers
/// rather than inventing a density.
pub fn polymer_density_g_cm3(family: &str) -> Option<f64> {
    let normalized = family.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "pla" => Some(1.24),
        "pla-cf" | "pla-gf" => Some(1.29),
        "petg" => Some(1.27),
        "petg-cf" => Some(1.29),
        "abs" => Some(1.04),
        "asa" => Some(1.04),
        "tpu" => Some(1.24),
        "pa" => Some(1.14),
        "pa-cf" => Some(1.20),
        "pc" => Some(1.20),
        "pva" => Some(1.23),
        "hips" => Some(1.04),
        _ => generic_polymer_family(&normalized).and_then(|canonical| match canonical {
            "PLA" => Some(1.24),
            "PETG" => Some(1.27),
            "PETG-CF" => Some(1.29),
            "ABS" => Some(1.04),
            "ASA" => Some(1.04),
            "TPU" => Some(1.24),
            "PA" => Some(1.14),
            "PA-CF" => Some(1.20),
            "PC" => Some(1.20),
            "PVA" => Some(1.23),
            "HIPS" => Some(1.04),
            _ => None,
        }),
    }
}

/// Convert linear filament length (mm) to mass (grams) for a cylindrical
/// filament of `diameter_mm` and `density_g_cm3`.
pub fn filament_mass_g(length_mm: f64, diameter_mm: f64, density_g_cm3: f64) -> f64 {
    let area_mm2 = std::f64::consts::PI * (diameter_mm * 0.5).powi(2);
    length_mm * area_mm2 * density_g_cm3 / 1000.0
}

impl MaterialDefinition {
    /// Generic density (g/cm³) for this material's polymer family and filler,
    /// or `None` if unrecognized.
    pub fn density_g_cm3(&self) -> Option<f64> {
        if let Some(filler) = &self.filler {
            let fam = self.polymer_family.trim().to_ascii_lowercase();
            match (fam.as_str(), filler.kind) {
                ("petg", MaterialFillerKind::CarbonFiber) => return Some(1.29),
                ("pa", MaterialFillerKind::CarbonFiber) => return Some(1.20),
                ("pla", MaterialFillerKind::CarbonFiber | MaterialFillerKind::GlassFiber) => {
                    return Some(1.29);
                }
                _ => {}
            }
        }
        polymer_density_g_cm3(&self.polymer_family)
    }
}

/// Per-slot or per-tool filament mass and optional cost estimate.
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FilamentSlotMassEstimate {
    pub slot: u8,
    pub polymer_family: String,
    pub length_mm: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub density_g_cm3: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub weight_g: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cost_per_kg_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cost_usd: Option<f64>,
}

/// Authoritative filament length, mass (g), and optional cost ($) summary
/// derived from a verified [`VerificationReport`] and its [`ManufacturingIntent`].
#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FilamentMassEstimate {
    pub total_length_mm: f64,
    pub part_length_mm: f64,
    pub support_length_mm: f64,
    pub adhesion_length_mm: f64,
    pub priming_length_mm: f64,
    pub ams_extra_length_mm: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub density_g_cm3: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub total_weight_g: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub part_weight_g: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub support_weight_g: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub adhesion_weight_g: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub priming_weight_g: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub ams_extra_weight_g: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cost_per_kg_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub estimated_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slots: Vec<FilamentSlotMassEstimate>,
}

/// Compute filament weight (g) and optional cost ($) from a verified report
/// and its intent using the shared polymer density table.
pub fn estimate_filament_mass(
    intent: &ManufacturingIntent,
    report: &VerificationReport,
) -> FilamentMassEstimate {
    let ams_extra_length_mm = report.ams.as_ref().map_or(0.0, |ams| {
        ams.total_flush_filament_length_mm + ams.total_tower_filament_length_mm
    });
    let total_length_mm = report.filament_length_mm
        + report.support_filament_length_mm
        + report.adhesion_filament_length_mm
        + report.priming_filament_length_mm
        + ams_extra_length_mm;

    let primary_density = intent
        .material_profile
        .as_ref()
        .and_then(|p| p.selection.profile.material.density_g_cm3())
        .or_else(|| polymer_density_g_cm3(&intent.recipe.material_id));
    let primary_cost_per_kg = intent
        .material_profile
        .as_ref()
        .and_then(|p| p.selection.cost_per_kg_usd);

    // Bambu AMS multi-slot exact accounting (per-slot diameter, density & price).
    if let (JobWorkflow::CompleteMarlin { job }, Some(ams_report)) =
        (&intent.printer.workflow, &report.ams)
        && let Some(ams) = job.bambu_ams()
    {
        let mut slots = Vec::new();
        let mut all_weights_known = true;
        let mut any_cost_known = false;
        let mut all_costs_known = true;
        let mut total_weight = 0.0;
        let mut part_weight = 0.0;
        let mut support_weight = 0.0;
        let mut adhesion_weight = 0.0;
        let mut priming_weight = 0.0;
        let mut ams_extra_weight = 0.0;
        let mut total_cost = 0.0;

        for (idx, slot) in ams.slots.iter().enumerate() {
            let Some(acct) = ams_report.slots.get(idx) else {
                continue;
            };
            let length_mm = acct.total_filament_length_mm();
            if idx != 0 && length_mm <= 0.0 {
                continue;
            }
            let density = polymer_density_g_cm3(&slot.polymer_family);
            let slot_cost_per_kg = slot
                .cost_per_kg_usd
                .or_else(|| (idx == 0).then_some(primary_cost_per_kg).flatten());
            let weight_g =
                density.map(|d| filament_mass_g(length_mm, slot.filament_diameter_mm, d));
            if let Some(d) = density {
                let d_mm = slot.filament_diameter_mm;
                total_weight += filament_mass_g(length_mm, d_mm, d);
                part_weight += filament_mass_g(acct.model_filament_length_mm, d_mm, d);
                support_weight += filament_mass_g(acct.support_filament_length_mm, d_mm, d);
                adhesion_weight += filament_mass_g(acct.adhesion_filament_length_mm, d_mm, d);
                priming_weight += filament_mass_g(acct.priming_filament_length_mm, d_mm, d);
                ams_extra_weight += filament_mass_g(
                    acct.flush_filament_length_mm + acct.tower_filament_length_mm,
                    d_mm,
                    d,
                );
            } else {
                all_weights_known = false;
            }
            let cost_usd = match (weight_g, slot_cost_per_kg) {
                (Some(g), Some(rate)) => {
                    any_cost_known = true;
                    let c = g * rate / 1000.0;
                    total_cost += c;
                    Some(c)
                }
                _ => {
                    all_costs_known = false;
                    None
                }
            };
            slots.push(FilamentSlotMassEstimate {
                slot: idx as u8,
                polymer_family: slot.polymer_family.clone(),
                length_mm,
                density_g_cm3: density,
                weight_g,
                cost_per_kg_usd: slot_cost_per_kg,
                cost_usd,
            });
        }
        return FilamentMassEstimate {
            total_length_mm,
            part_length_mm: report.filament_length_mm,
            support_length_mm: report.support_filament_length_mm,
            adhesion_length_mm: report.adhesion_filament_length_mm,
            priming_length_mm: report.priming_filament_length_mm,
            ams_extra_length_mm,
            density_g_cm3: primary_density,
            total_weight_g: all_weights_known.then_some(total_weight),
            part_weight_g: all_weights_known.then_some(part_weight),
            support_weight_g: all_weights_known.then_some(support_weight),
            adhesion_weight_g: all_weights_known.then_some(adhesion_weight),
            priming_weight_g: all_weights_known.then_some(priming_weight),
            ams_extra_weight_g: all_weights_known.then_some(ams_extra_weight),
            cost_per_kg_usd: primary_cost_per_kg,
            estimated_cost_usd: (all_weights_known && any_cost_known && all_costs_known)
                .then_some(total_cost),
            slots,
        };
    }

    // Single-extruder / diagnostic / fixed-dual fallback using recipe diameter & primary polymer.
    let d_mm = intent.recipe.filament_diameter_mm;
    let total_weight_g = primary_density.map(|d| filament_mass_g(total_length_mm, d_mm, d));
    let estimated_cost_usd = match (total_weight_g, primary_cost_per_kg) {
        (Some(g), Some(rate)) => Some(g * rate / 1000.0),
        _ => None,
    };
    FilamentMassEstimate {
        total_length_mm,
        part_length_mm: report.filament_length_mm,
        support_length_mm: report.support_filament_length_mm,
        adhesion_length_mm: report.adhesion_filament_length_mm,
        priming_length_mm: report.priming_filament_length_mm,
        ams_extra_length_mm,
        density_g_cm3: primary_density,
        total_weight_g,
        part_weight_g: primary_density.map(|d| filament_mass_g(report.filament_length_mm, d_mm, d)),
        support_weight_g: primary_density
            .map(|d| filament_mass_g(report.support_filament_length_mm, d_mm, d)),
        adhesion_weight_g: primary_density
            .map(|d| filament_mass_g(report.adhesion_filament_length_mm, d_mm, d)),
        priming_weight_g: primary_density
            .map(|d| filament_mass_g(report.priming_filament_length_mm, d_mm, d)),
        ams_extra_weight_g: primary_density.map(|d| filament_mass_g(ams_extra_length_mm, d_mm, d)),
        cost_per_kg_usd: primary_cost_per_kg,
        estimated_cost_usd,
        slots: Vec::new(),
    }
}

/// The polymer family a free-text material label names, when a generic
/// profile covers it (`PLA+`, `Silk PLA` are PLA; `PCTG` prints as PETG).
pub fn generic_polymer_family(label: &str) -> Option<&'static str> {
    let label = label.to_ascii_uppercase();
    [
        ("PA-CF", "PA-CF"),
        ("PA6-CF", "PA-CF"),
        ("PA12-CF", "PA-CF"),
        ("NYLON-CF", "PA-CF"),
        ("PETG-CF", "PETG-CF"),
        ("PETG", "PETG"),
        ("PCTG", "PETG"),
        ("PET", "PETG"),
        ("HIPS", "HIPS"),
        ("ASA", "ASA"),
        ("ABS", "ABS"),
        ("TPU", "TPU"),
        ("TPE", "TPU"),
        ("FLEX", "TPU"),
        ("PVA", "PVA"),
        ("POLYCARBONATE", "PC"),
        ("PC", "PC"),
        ("NYLON", "PA"),
        ("PA12", "PA"),
        ("PA6", "PA"),
        ("PLA", "PLA"),
        ("PA", "PA"),
    ]
    .into_iter()
    .find(|(token, _)| label.contains(token))
    .map(|(_, family)| family)
}

/// The generic profiles of `material`'s polymer family, carrying its identity.
pub fn generic_profiles_for(
    material: &MaterialDefinition,
) -> Result<Vec<MaterialProcessProfile>, String> {
    let Some(family) = generic_polymer_family(&material.polymer_family) else {
        return Ok(Vec::new());
    };
    generic_material_profiles()?
        .into_iter()
        .filter(|p| p.material.polymer_family == family)
        .map(|mut p| {
            p.id = format!("{}.{}", p.id, material.id);
            p.material = material.clone();
            p.material.polymer_family = family.into();
            p.validate().map_err(|e| e.to_string())?;
            Ok(p)
        })
        .collect()
}
