// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

//! Deterministic process resolution before native planning. Catalogs are inert.
use spiling_contracts::{geometry::OccurrenceId, manufacturing::*};
mod review;
pub use review::review_materials;

pub fn resolve_material_profile(
    current: &ManufacturingIntent,
    selection: MaterialProfileSelection,
) -> Result<ManufacturingIntent, ManufacturingError> {
    current.validate()?;
    selection.validate()?;
    let mut resolved = current.clone();
    let selection = fit_selection(selection, &resolved.printer)?;
    let profile = &selection.profile;
    resolved.recipe.material_id.clone_from(&profile.material.id);
    resolved
        .recipe
        .material_revision
        .clone_from(&profile.material.revision);
    resolved.recipe.filament_diameter_mm = profile.material.filament_diameter_mm;
    resolved.recipe.print_speed_mm_s = selection.print_speed_mm_s();
    resolved.recipe.flow_multiplier = selection.flow_multiplier();
    resolved.recipe.process = selection.process();
    let JobWorkflow::CompleteMarlin { job } = &mut resolved.printer.workflow else {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::InvalidSpecification,
            "material profiles currently require a complete single-extruder Marlin job",
        ));
    };
    apply_thermal(job, &selection);
    resolved.material_profile = Some(ResolvedMaterialProfile {
        resolver_version: MATERIAL_RESOLVER_VERSION,
        selection,
    });
    resolved.validate()?;
    Ok(resolved)
}

/// Explicit overrides a printer needs to accept a profile: the material
/// print speed within the printer's print feed, and an off bed on a machine
/// without a heated bed (refused when the material needs one).
fn fit_selection(
    mut selection: MaterialProfileSelection,
    printer: &PrinterSpecification,
) -> Result<MaterialProfileSelection, ManufacturingError> {
    if selection.print_speed_mm_s() > printer.max_print_feed_mm_s {
        selection.overrides.print_speed_mm_s = Some(printer.max_print_feed_mm_s);
    }
    // Temperatures beyond the machine's declared limits clamp to them.
    if let JobWorkflow::CompleteMarlin { job } = &printer.workflow {
        let nozzle = |t: f64| {
            t.clamp(
                job.minimum_extrusion_temperature_c,
                job.maximum_nozzle_temperature_c,
            )
        };
        let o = &mut selection.overrides;
        let (n, f) = (
            selection.profile.nozzle_temperature_c,
            selection.profile.first_layer_nozzle_temperature_c,
        );
        if o.nozzle_temperature_c.is_none() && nozzle(n) != n {
            o.nozzle_temperature_c = Some(nozzle(n));
        }
        if o.first_layer_nozzle_temperature_c.is_none() && nozzle(f) != f {
            o.first_layer_nozzle_temperature_c = Some(nozzle(f));
        }
        let max_bed = job.maximum_bed_temperature_c;
        let (b, fb) = (
            selection.profile.bed_temperature_c,
            selection.profile.first_layer_bed_temperature_c,
        );
        if max_bed > 0.0 && o.bed_temperature_c.is_none() && b > max_bed {
            o.bed_temperature_c = Some(max_bed);
        }
        if max_bed > 0.0 && o.first_layer_bed_temperature_c.is_none() && fb > max_bed {
            o.first_layer_bed_temperature_c = Some(max_bed);
        }
    }
    if let JobWorkflow::CompleteMarlin { job } = &printer.workflow
        && job.maximum_bed_temperature_c == 0.0
    {
        if selection.profile.requires_heated_bed {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::UnsupportedCapability,
                "the selected material requires a heated bed and the printer declares none",
            ));
        }
        selection.overrides.bed_temperature_c = Some(0.0);
        selection.overrides.first_layer_bed_temperature_c = Some(0.0);
    }
    selection.validate()?;
    Ok(selection)
}

/// Job temperatures and the lifecycle's standby nozzle from a selection.
fn apply_thermal(job: &mut SingleExtruderJob, selection: &MaterialProfileSelection) {
    job.nozzle_temperature_c = selection.nozzle_temperature_c();
    job.bed_temperature_c = selection.bed_temperature_c();
    job.first_layer_nozzle_temperature_c = selection.first_layer_nozzle_temperature_c();
    job.first_layer_bed_temperature_c = selection.first_layer_bed_temperature_c();
    let standby = selection.profile.standby_nozzle_temperature_c;
    for step in &mut job.lifecycle.start {
        if let LifecycleStep::NozzleTarget { standby_c } | LifecycleStep::NozzleWait { standby_c } =
            step
            && standby_c.is_some()
        {
            *standby_c = Some(standby);
        }
    }
}

/// Derive pressure advance, active chamber temperature, and auxiliary/exhaust
/// fan lifecycle steps from concrete hardware physics facts and polymer family.
fn apply_hardware_physics(
    job: &mut SingleExtruderJob,
    machine: &spiling_contracts::hardware::MachineDescription,
    selection: &MaterialProfileSelection,
) {
    let family = spiling_contracts::manufacturing::generic_polymer_family(
        &selection.profile.material.polymer_family,
    );
    let dialect = machine.dialect();
    let insert_pos = job
        .lifecycle
        .start
        .iter()
        .rposition(|s| matches!(s, LifecycleStep::Prime))
        .unwrap_or(job.lifecycle.start.len());
    let mut start_steps = Vec::new();
    let mut end_steps = Vec::new();

    // 1. Pressure / Linear Advance: omit when the printer's firmware owns
    // automatic flow dynamics calibration so slicer K values never fight it.
    if !machine.firmware_auto_pressure_advance {
        let base_k: f64 = match family {
            Some("PETG") => 0.06,
            Some("TPU") => 0.12,
            Some("PA" | "PA-CF" | "PETG-CF") => 0.03,
            _ => 0.04,
        };
        let k_s = match machine.extruder_drive {
            ExtruderDrive::DirectDrive => base_k,
            ExtruderDrive::Bowden => (base_k * 5.0).min(0.60),
        };
        let step = LifecycleStep::PressureAdvance { k_s };
        if dialect.admits(&step) {
            start_steps.push(step);
        }
    }

    // 2. Active heated chamber (e.g., X1E): preheat for high-shrinkage polymers.
    if machine.chamber_heater_max_c > 0.0 {
        let desired_c: f64 = match family {
            Some("PC") => 60.0,
            Some("ABS" | "ASA" | "PA" | "PA-CF" | "HIPS") => 55.0,
            _ => 0.0,
        };
        let target_c = desired_c.min(machine.chamber_heater_max_c).floor();
        if target_c > 0.0 {
            let start_step = LifecycleStep::ChamberTarget {
                celsius: target_c,
                wait: true,
            };
            let end_step = LifecycleStep::ChamberTarget {
                celsius: 0.0,
                wait: false,
            };
            if dialect.admits(&start_step) {
                start_steps.push(start_step);
                end_steps.push(end_step);
            }
        }
    }

    // 3. Auxiliary part cooling fan (P2) for PLA in enclosed chambers.
    if machine.auxiliary_part_fan && family == Some("PLA") {
        let on = LifecycleStep::AuxiliaryFan { index: 2, pwm: 179 };
        let off = LifecycleStep::AuxiliaryFan { index: 2, pwm: 0 };
        if dialect.admits(&on) {
            start_steps.push(on);
            end_steps.push(off);
        }
    }

    // 4. Chamber exhaust/filter fan (P3): high exhaust for low-temp polymers to
    // prevent heat creep; gentle filtered exhaust for high-temp styrene/nylon.
    if machine.chamber_exhaust_fan {
        let pwm = match family {
            Some("PLA" | "PETG" | "PETG-CF" | "PVA") => 204,
            Some("ABS" | "ASA" | "PC" | "PA" | "PA-CF" | "HIPS") => 102,
            _ => 0,
        };
        if pwm > 0 {
            let on = LifecycleStep::AuxiliaryFan { index: 3, pwm };
            let off = LifecycleStep::AuxiliaryFan { index: 3, pwm: 0 };
            if dialect.admits(&on) {
                start_steps.push(on);
                end_steps.push(off);
            }
        }
    }

    if !start_steps.is_empty() {
        job.lifecycle
            .start
            .splice(insert_pos..insert_pos, start_steps);
    }
    if !end_steps.is_empty() {
        let end_pos = job
            .lifecycle
            .end
            .iter()
            .rposition(|s| matches!(s, LifecycleStep::MotorsOff))
            .unwrap_or(job.lifecycle.end.len());
        job.lifecycle.end.splice(end_pos..end_pos, end_steps);
    }
}

/// Resolve one explicitly addressed loaded tool; preserve all other tool captures.
pub fn resolve_tool_material_profile(
    current: &ManufacturingIntent,
    tool_id: &str,
    selection: MaterialProfileSelection,
) -> Result<ManufacturingIntent, ManufacturingError> {
    current.validate()?;
    selection.validate()?;
    let mut resolved = current.clone();
    let JobWorkflow::FixedDualMarlin { job } = &mut resolved.printer.workflow else {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::InvalidSpecification,
            "an addressed tool profile requires a fixed-dual job",
        ));
    };
    let tool = job
        .tools
        .iter_mut()
        .find(|tool| tool.id == tool_id)
        .ok_or_else(|| {
            ManufacturingError::new(
                ManufacturingErrorCode::InvalidSpecification,
                "unknown loaded tool profile target",
            )
        })?;
    // A process profile is not permission to silently replace a loaded formulation
    // or installed nozzle. Contract validation binds both to the existing capture.
    tool.nozzle_temperature_c = selection.nozzle_temperature_c();
    tool.material_profile = Some(ResolvedMaterialProfile {
        resolver_version: MATERIAL_RESOLVER_VERSION,
        selection,
    });
    resolved.validate()?;
    Ok(resolved)
}

fn r6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

/// Create the first complete, explicit recipe from an operator-selected setup
/// and material at standard quality. This is creation, never a fallback for
/// omitted wire fields or an overwrite of an existing recipe.
pub fn create_material_intent(
    hardware: std::sync::Arc<spiling_contracts::hardware::ProjectHardwareCapture>,
    selection: MaterialProfileSelection,
) -> Result<ManufacturingIntent, ManufacturingError> {
    create_default_intent(
        hardware,
        selection,
        QualityPreset::Standard,
        SupportChoice::Automatic,
    )
}

/// The defaults: printer + material + quality. Role speeds come from the
/// machine description (a declared software setup inherits the generic FFF
/// family), each within the printer's print feed; the volumetric flow and
/// minimum layer time slow them where needed and the verifier reports it.
/// Two walls, 15 % sparse infill, top skin max(0.7 mm, 5 layers), bottom
/// max(0.5 mm, 3 layers) and, when requested, the printer's automatic
/// supports. The recipe identity names the quality preset. Captured values
/// survive saved return.
pub fn create_default_intent(
    hardware: std::sync::Arc<spiling_contracts::hardware::ProjectHardwareCapture>,
    selection: MaterialProfileSelection,
    quality: QualityPreset,
    supports: SupportChoice,
) -> Result<ManufacturingIntent, ManufacturingError> {
    create_default_intent_with_priority(
        hardware,
        selection,
        quality,
        supports,
        PrintPriority::Balanced,
    )
}

/// Priority-aware intent resolver: derives wall count, infill policy/density,
/// role speeds, per-role accelerations and wall printing order from
/// `(priority, quality, hardware, material)`.
pub fn create_default_intent_with_priority(
    hardware: std::sync::Arc<spiling_contracts::hardware::ProjectHardwareCapture>,
    selection: MaterialProfileSelection,
    quality: QualityPreset,
    supports: SupportChoice,
    priority: PrintPriority,
) -> Result<ManufacturingIntent, ManufacturingError> {
    let invalid =
        |e: String| ManufacturingError::new(ManufacturingErrorCode::InvalidSpecification, e);
    hardware.validate().map_err(invalid)?;
    selection.validate()?;
    let mut printer = hardware.setup.printer.clone();
    let selection = fit_selection(selection, &printer)?;
    let JobWorkflow::CompleteMarlin { job } = &mut printer.workflow else {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::UnsupportedCapability,
            "standard material settings require an explicitly selected complete single-tool Marlin setup",
        ));
    };
    apply_thermal(job, &selection);
    if let Some(machine) = &hardware.setup.machine {
        apply_hardware_physics(job, machine, &selection);
    }
    let max_accel_mm_s2 = job.timing_model.as_ref().map(|m| m.acceleration_mm_s2);
    let corexy =
        hardware.setup.machine.as_ref().is_some_and(|m| {
            m.kinematics == spiling_contracts::hardware::MachineKinematics::CoreXy
        });
    let limits = printer.deposition_limits;
    let profile_limits = selection.profile.deposition_limits;
    let min_width = limits
        .min_bead_width_mm
        .max(profile_limits.min_bead_width_mm);
    let max_width = limits
        .max_bead_width_mm
        .min(profile_limits.max_bead_width_mm);
    let min_height = limits
        .min_bead_height_mm
        .max(profile_limits.min_bead_height_mm);
    let max_height = limits
        .max_bead_height_mm
        .min(profile_limits.max_bead_height_mm);
    if min_width > max_width || min_height > max_height || min_height > max_width {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::InvalidSpecification,
            "selected setup and material have no common bead envelope",
        ));
    }
    let nozzle = printer.nozzle_diameter_mm;
    let width = quality
        .bead_width_mm(nozzle)
        .max(min_height)
        .clamp(min_width, max_width);
    let height = quality
        .layer_height_mm(nozzle)
        .clamp(min_height, max_height.min(width));
    let first = quality
        .first_layer_height_mm(nozzle)
        .clamp(min_height, max_height.min(width));
    let mut speeds = match &hardware.setup.machine {
        Some(machine) => machine.role_speeds(),
        None => spiling_contracts::hardware::generic_role_speeds().map_err(invalid)?,
    };
    match priority {
        PrintPriority::Balanced => {}
        PrintPriority::Fast => {
            speeds.outer_wall_mm_s *= 1.15;
            speeds.inner_wall_mm_s *= 1.15;
            speeds.sparse_infill_mm_s *= 1.20;
            speeds.solid_infill_mm_s *= 1.15;
        }
        PrintPriority::Surface => {
            speeds.outer_wall_mm_s *= 0.70;
            speeds.top_skin_mm_s *= 0.75;
        }
        PrintPriority::Precision => {
            speeds.outer_wall_mm_s *= 0.75;
            speeds.top_skin_mm_s *= 0.85;
        }
        PrintPriority::Strength => {
            speeds.outer_wall_mm_s *= 0.85;
            speeds.inner_wall_mm_s *= 0.90;
        }
    }
    let speeds = speeds.capped(printer.max_print_feed_mm_s);
    let role_accelerations =
        max_accel_mm_s2.map(|max_a| RoleAccelerations::derive(priority, corexy, max_a));
    let perimeter_count = match priority {
        PrintPriority::Balanced | PrintPriority::Fast => 2,
        PrintPriority::Surface | PrintPriority::Precision => 3,
        PrintPriority::Strength => 4,
    };
    let infill_fraction = match priority {
        PrintPriority::Fast => 0.10,
        PrintPriority::Strength => 0.25,
        PrintPriority::Balanced | PrintPriority::Surface | PrintPriority::Precision => 0.15,
    };
    let sparse_infill = match priority {
        PrintPriority::Strength => SparseInfillPolicy::Gyroid,
        PrintPriority::Fast => SparseInfillPolicy::Lightning,
        PrintPriority::Balanced | PrintPriority::Surface | PrintPriority::Precision => {
            SparseInfillPolicy::CrossHatch
        }
    };
    let material = &selection.profile.material;
    let mut intent = ManufacturingIntent {
        hardware: Some(hardware),
        material_profile: Some(ResolvedMaterialProfile {
            resolver_version: MATERIAL_RESOLVER_VERSION,
            selection: selection.clone(),
        }),
        recipe: PlanarPrintRecipe {
            id: quality.recipe_id(),
            revision: "1".into(),
            material_id: material.id.clone(),
            material_revision: material.revision.clone(),
            filament_diameter_mm: material.filament_diameter_mm,
            layer_height_mm: height,
            layer_height_policy: LayerHeightPolicy::Preferred,
            bead_width_mm: width,
            sparse_infill,
            perimeter_count,
            infill_fraction,
            top_skin_thickness_mm: r6(0.7_f64.max(5.0 * height)),
            bottom_skin_thickness_mm: r6(0.5_f64.max(3.0 * height)),
            print_speed_mm_s: selection.print_speed_mm_s(),
            travel_speed_mm_s: printer.max_travel_feed_mm_s,
            flow_multiplier: selection.flow_multiplier(),
            process: selection.process(),
            supports: SupportPolicy::Disabled,
            seam_policy: match priority {
                PrintPriority::Fast => SeamPolicy::Nearest,
                _ => SeamPolicy::AlignedCorner,
            },
            rectilinear_axis: RectilinearAxisPolicy::AlternatingXY,
            top_skin_axis: RectilinearAxisPolicy::AlternatingXY,
            role_speeds: Some(speeds),
            first_layer_height_mm: Some(first),
            skirt: Some(SkirtPolicy {
                loops: DEFAULT_SKIRT_LOOPS,
                distance_mm: DEFAULT_SKIRT_DISTANCE_MM,
                minimum_length_mm: DEFAULT_SKIRT_MINIMUM_LENGTH_MM,
            }),
            brim: Some(BrimPolicy {
                width_mm: DEFAULT_BRIM_WIDTH_MM.max(width),
                separation_mm: 0.0,
                placement: default_brim_placement(&material.polymer_family),
            }),
            road_tolerances: quality.road_tolerances(),
            priority,
            wall_order: WallOrderPolicy::Auto,
            role_accelerations,
            top_surface: TopSurfacePolicy {
                monotonic: priority != PrintPriority::Fast,
                one_wall_top: matches!(priority, PrintPriority::Balanced | PrintPriority::Surface),
                ironing: (priority == PrintPriority::Surface
                    && !material.polymer_family.eq_ignore_ascii_case("TPU"))
                .then_some(IroningPolicy {
                    flow_fraction: 0.10,
                    speed_mm_s: 30.0_f64.min(printer.max_print_feed_mm_s),
                    spacing_mm: 0.15,
                }),
                uniform_outer_sheen: priority == PrintPriority::Surface,
            },
            scarf_seam: if matches!(priority, PrintPriority::Surface | PrintPriority::Precision)
                && !material.polymer_family.eq_ignore_ascii_case("TPU")
            {
                ScarfSeamPolicy::SmoothContours {
                    length_mm: 8.0,
                    start_height_fraction: 0.15,
                }
            } else {
                ScarfSeamPolicy::Disabled
            },
            compensation: default_compensation(priority, &material.polymer_family),
            face_rules: Vec::new(),
            layer_pauses: Vec::new(),
        },
        printer,
    };
    if supports == SupportChoice::Automatic {
        intent.recipe.supports = intent.automatic_support_policy()?;
    }
    intent.validate()?;
    Ok(intent)
}

/// The one-step defaults: the material choice resolved against the captured
/// printer, then [`create_default_intent`], and when requested an optional
/// Bambu AMS support-interface material placed clear of `occupied_xy`.
/// `filament` returns the project's captured filament revision for a reference.
pub fn create_requested_intent(
    hardware: std::sync::Arc<spiling_contracts::hardware::ProjectHardwareCapture>,
    request: &DefaultIntentRequest,
    filament: impl Fn(
        &spiling_contracts::library::FilamentRef,
    ) -> Result<spiling_contracts::library::FilamentDefinition, ManufacturingError>,
) -> Result<ManufacturingIntent, ManufacturingError> {
    create_requested_intent_for_plate(hardware, request, &[], filament)
}

/// Plate-aware variant of [`create_requested_intent`]: places any Bambu AMS
/// prime tower clear of already-placed `occupied_xy` part footprints.
pub fn create_requested_intent_for_plate(
    hardware: std::sync::Arc<spiling_contracts::hardware::ProjectHardwareCapture>,
    request: &DefaultIntentRequest,
    occupied_xy: &[([f64; 2], [f64; 2])],
    filament: impl Fn(
        &spiling_contracts::library::FilamentRef,
    ) -> Result<spiling_contracts::library::FilamentDefinition, ManufacturingError>,
) -> Result<ManufacturingIntent, ManufacturingError> {
    request.validate()?;
    if !matches!(
        hardware.setup.printer.workflow,
        JobWorkflow::CompleteMarlin { .. }
    ) {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::UnsupportedCapability,
            "one-step default intent requires a single-extruder CompleteMarlin hardware setup",
        ));
    }
    let resolve_choice = |choice: &DefaultMaterialChoice| match choice {
        DefaultMaterialChoice::Generic { polymer_family } => {
            generic_selection(&hardware.setup, polymer_family)
        }
        DefaultMaterialChoice::ProjectFilament {
            reference,
            profile_id,
        } => filament_selection(
            &hardware.setup,
            &filament(reference)?,
            profile_id.as_deref(),
        ),
        DefaultMaterialChoice::Profile { selection } => Ok((**selection).clone()),
    };
    let selection = resolve_choice(&request.material)?;
    let intent = create_default_intent_with_priority(
        hardware.clone(),
        selection,
        request.quality,
        request.supports,
        request.priority,
    )?;
    if let Some(interface_choice) = &request.support_interface_material {
        let interface_selection = resolve_choice(interface_choice)?;
        configure_bambu_ams_support_interface(&intent, interface_selection, occupied_xy)
    } else {
        Ok(intent)
    }
}

/// The profile of a captured filament for a setup's nozzle (exactly one, or
/// the named one), with the tool setup the profile is keyed to and the
/// machine's extruder drive, as [`generic_selection`] does for generics.
pub fn filament_selection(
    setup: &spiling_contracts::hardware::HardwareSetupDefinition,
    filament: &spiling_contracts::library::FilamentDefinition,
    profile_id: Option<&str>,
) -> Result<MaterialProfileSelection, ManufacturingError> {
    let invalid =
        |e: String| ManufacturingError::new(ManufacturingErrorCode::InvalidSpecification, e);
    let nozzle = setup.printer.nozzle_diameter_mm;
    let candidates: Vec<&MaterialProcessProfile> = filament
        .profiles
        .iter()
        .filter(|p| profile_id.is_none_or(|id| p.id == id))
        .filter(|p| p.nozzle_diameter_mm == nozzle)
        .collect();
    let profile = match candidates.as_slice() {
        [one] => (*one).clone(),
        [] => {
            return Err(invalid(format!(
                "filament {:?} has no profile{} for a {nozzle} mm nozzle (profiles: {})",
                filament.name,
                profile_id.map_or(String::new(), |id| format!(" {id}")),
                if filament.profiles.is_empty() {
                    "none".into()
                } else {
                    filament
                        .profiles
                        .iter()
                        .map(|p| format!("{} @ {} mm", p.id, p.nozzle_diameter_mm))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            )));
        }
        many => {
            return Err(invalid(format!(
                "filament {:?} has several {nozzle} mm profiles; choose one of {}",
                filament.name,
                many.iter()
                    .map(|p| p.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    };
    tool_selection(
        setup,
        profile,
        filament.declared_display_srgb(),
        filament.declaration.cost_per_kg_usd,
    )
}

fn tool_selection(
    setup: &spiling_contracts::hardware::HardwareSetupDefinition,
    profile: MaterialProcessProfile,
    display_srgb: Option<[u8; 3]>,
    cost_per_kg_usd: Option<f64>,
) -> Result<MaterialProfileSelection, ManufacturingError> {
    let selection = MaterialProfileSelection {
        setup: MaterialToolSetup {
            hotend_id: profile.hotend_id.clone(),
            nozzle_material: profile.nozzle_material.clone(),
            // X1C and X1E ship with factory hardened steel nozzles.
            abrasion_resistant_nozzle: setup.id.starts_with("bambulab.x1"),
            cooling_configuration_id: profile.cooling_configuration_id.clone(),
            extruder_drive: setup
                .machine
                .as_ref()
                .map_or(ExtruderDrive::DirectDrive, |m| m.extruder_drive),
        },
        profile,
        overrides: MaterialProfileOverrides {
            nozzle_temperature_c: None,
            bed_temperature_c: None,
            print_speed_mm_s: None,
            flow_multiplier: None,
            process: None,
            first_layer_nozzle_temperature_c: None,
            first_layer_bed_temperature_c: None,
        },
        display_srgb,
        cost_per_kg_usd,
    };
    selection.validate()?;
    Ok(selection)
}

/// Default skirt: one loop 2 mm clear of the first layer (PrusaSlicer's and
/// OrcaSlicer's distance), with loops added until 100 mm of bead primes the
/// nozzle.
pub const DEFAULT_SKIRT_LOOPS: u32 = 1;
pub const DEFAULT_SKIRT_DISTANCE_MM: f64 = 2.0;
pub const DEFAULT_SKIRT_MINIMUM_LENGTH_MM: f64 = 100.0;
/// Default brim width from the part outline.
pub const DEFAULT_BRIM_WIDTH_MM: f64 = 5.0;

/// Warp-prone engineering polymers (ABS, ASA, PC, PA) get automatic corner
/// mouse ears (and full brim on narrow/tall islands); flexible TPU gets a full
/// brim; PLA and PETG wait for a narrow, tall first-layer island.
pub fn default_brim_placement(polymer_family: &str) -> BrimPlacement {
    match spiling_contracts::manufacturing::generic_polymer_family(polymer_family) {
        Some("ABS" | "ASA" | "PC" | "PA" | "PA-CF") => BrimPlacement::AutoCorners,
        Some("TPU") => BrimPlacement::Always,
        _ => BrimPlacement::NarrowTall,
    }
}

/// Physics-derived dimensional fit & thermal shrinkage compensation.
pub fn default_compensation(
    priority: PrintPriority,
    polymer_family: &str,
) -> DimensionalCompensation {
    let family = spiling_contracts::manufacturing::generic_polymer_family(polymer_family);
    let is_tpu = family == Some("TPU");
    let elephant_foot_mm = if is_tpu || priority == PrintPriority::Fast {
        0.0
    } else if priority == PrintPriority::Precision {
        0.15
    } else {
        0.10
    };
    let hole_compensation_mm = match priority {
        PrintPriority::Precision => 0.10,
        PrintPriority::Balanced | PrintPriority::Strength => 0.05,
        PrintPriority::Fast | PrintPriority::Surface => 0.0,
    };
    let (xy_scale_factor, z_scale_factor) = match family {
        Some("ABS" | "ASA") => (1.006, 1.002),
        Some("PA" | "PC") => (1.008, 1.003),
        Some("PA-CF" | "PETG-CF") => (1.002, 1.001),
        _ => (1.0, 1.0),
    };
    DimensionalCompensation {
        elephant_foot_mm,
        hole_compensation_mm,
        small_hole_max_diameter_mm: 12.0,
        xy_scale_factor,
        z_scale_factor,
    }
}

/// The generic profile of a polymer family for a setup's nozzle, with the
/// setup's installed tool: the generic brass hotend and part fan the generic
/// profiles are keyed to, and the machine's extruder drive (direct drive for a
/// declared software setup without machine facts).
pub fn generic_selection(
    setup: &spiling_contracts::hardware::HardwareSetupDefinition,
    polymer_family: &str,
) -> Result<MaterialProfileSelection, ManufacturingError> {
    let invalid =
        |e: String| ManufacturingError::new(ManufacturingErrorCode::InvalidSpecification, e);
    let family = generic_polymer_family(polymer_family).ok_or_else(|| {
        invalid(format!(
            "no generic profile covers material {polymer_family:?}"
        ))
    })?;
    let nozzle = setup.printer.nozzle_diameter_mm;
    let profile = generic_material_profiles()
        .map_err(invalid)?
        .into_iter()
        .find(|p| p.material.polymer_family == family && p.nozzle_diameter_mm == nozzle)
        .ok_or_else(|| {
            invalid(format!(
                "no generic {family} profile for a {nozzle} mm nozzle"
            ))
        })?;
    tool_selection(setup, profile, None, None)
}

/// Derive a single-nozzle Bambu AMS filament slot from a material selection,
/// clamped to the printer's declared thermal and volumetric limits.
pub fn ams_slot_from_selection(
    selection: MaterialProfileSelection,
    printer: &PrinterSpecification,
) -> Result<AmsSlot, ManufacturingError> {
    let selection = fit_selection(selection, printer)?;
    let nozzle = selection.nozzle_temperature_c().round();
    let first = selection.first_layer_nozzle_temperature_c().round();
    let flush_temp = nozzle.max(first);
    let flush_flow = selection
        .profile
        .max_volumetric_flow_mm3_s
        .min(printer.max_volumetric_flow_mm3_s)
        .clamp(0.5, 12.0);
    let slot = AmsSlot {
        polymer_family: selection.profile.material.polymer_family.clone(),
        display_srgb: selection.display_srgb,
        filament_diameter_mm: selection.profile.material.filament_diameter_mm,
        nozzle_temperature_c: nozzle,
        first_layer_nozzle_temperature_c: first,
        flush_temperature_c: flush_temp,
        flush_volumetric_speed_mm3_s: flush_flow,
        cost_per_kg_usd: selection.cost_per_kg_usd,
    };
    slot.validate_declaration()?;
    Ok(slot)
}

/// Enable single-nozzle Bambu Lab AMS with a dedicated support-interface
/// material in slot 1 (primary job material stays in slot 0) and place a
/// bed-rooted prime tower clear of `occupied_xy`, the prime line and printer
/// bed exclusions.
pub fn configure_bambu_ams_support_interface(
    current: &ManufacturingIntent,
    interface_selection: MaterialProfileSelection,
    occupied_xy: &[([f64; 2], [f64; 2])],
) -> Result<ManufacturingIntent, ManufacturingError> {
    current.validate()?;
    let mut resolved = current.clone();
    if matches!(resolved.recipe.supports, SupportPolicy::Disabled) {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::InvalidSpecification,
            "AMS support-interface material requires supports to be enabled",
        ));
    }
    let JobWorkflow::CompleteMarlin { job } = &resolved.printer.workflow else {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::UnsupportedCapability,
            "single-nozzle Bambu AMS requires a complete Bambu single-extruder job",
        ));
    };
    if job.bambu_series().is_none() {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::UnsupportedCapability,
            "single-nozzle Bambu AMS requires a Bambu Lab .gcode.3mf delivery setup",
        ));
    }
    let primary_family = resolved.material_profile.as_ref().map_or_else(
        || "pla".to_string(),
        |p| p.selection.profile.material.polymer_family.clone(),
    );
    let primary_colour = resolved
        .material_profile
        .as_ref()
        .and_then(|p| p.selection.display_srgb);
    let primary_cost_per_kg = resolved
        .material_profile
        .as_ref()
        .and_then(|p| p.selection.cost_per_kg_usd);
    let primary_flush_flow = resolved
        .effective_max_volumetric_flow_mm3_s()
        .clamp(0.5, 12.0);
    let slot0 = AmsSlot {
        polymer_family: primary_family,
        display_srgb: primary_colour,
        filament_diameter_mm: resolved.recipe.filament_diameter_mm,
        nozzle_temperature_c: job.nozzle_temperature_c,
        first_layer_nozzle_temperature_c: job.first_layer_nozzle_temperature_c,
        flush_temperature_c: job
            .nozzle_temperature_c
            .max(job.first_layer_nozzle_temperature_c),
        flush_volumetric_speed_mm3_s: primary_flush_flow,
        cost_per_kg_usd: primary_cost_per_kg,
    };
    let slot1 = ams_slot_from_selection(interface_selection, &resolved.printer)?;
    let slots = vec![slot0, slot1];
    let flush_volumes_mm3 = BambuAms::default_flush_matrix(&slots);
    let mut obstacles = occupied_xy.to_vec();
    obstacles.push((
        [
            job.prime_start_mm[0].min(job.prime_end_mm[0]),
            job.prime_start_mm[1].min(job.prime_end_mm[1]),
        ],
        [
            job.prime_start_mm[0].max(job.prime_end_mm[0]),
            job.prime_start_mm[1].max(job.prime_end_mm[1]),
        ],
    ));
    let tower_speed = resolved
        .recipe
        .print_speed_mm_s
        .min(resolved.printer.max_print_feed_mm_s);
    let prime_tower = BambuAms::place_prime_tower(
        &resolved.printer,
        &obstacles,
        [35.0, 35.0],
        resolved.recipe.bead_width_mm,
        20.0,
        tower_speed,
        5.0,
    )
    .ok_or_else(|| {
        ManufacturingError::new(
            ManufacturingErrorCode::InvalidSpecification,
            "no free build-plate corner fits the AMS prime tower clear of parts and bed exclusions",
        )
    })?;
    let dissimilar_release =
        BambuAms::is_dissimilar_release_pair(&slots[0].polymer_family, &slots[1].polymer_family);
    let ams = BambuAms {
        slots,
        support_slot: None,
        support_interface_slot: Some(1),
        occurrence_slots: Vec::new(),
        flush_volumes_mm3,
        prime_tower: Some(prime_tower),
        // Auto-enable flush-into-infill on multi-perimeter opaque parts (>= 2 walls)
        // and flush-into-support body to reduce AMS purge waste without touching outer walls.
        flush_into_infill: resolved.recipe.perimeter_count >= 2,
        flush_into_support: true,
    };
    if dissimilar_release
        && let SupportPolicy::Breakaway { z_gap_mm, .. } = &mut resolved.recipe.supports
    {
        *z_gap_mm = 0.0;
    }
    let JobWorkflow::CompleteMarlin { job } = &mut resolved.printer.workflow else {
        unreachable!()
    };
    job.enable_bambu_ams(ams)?;
    resolved.validate()?;
    Ok(resolved)
}

const DEFAULT_AMS_PALETTE_SRGB: [[u8; 3]; 4] = [
    [224, 224, 224],
    [45, 125, 210],
    [217, 83, 79],
    [76, 175, 80],
];

fn primary_ams_slot(resolved: &ManufacturingIntent, job: &SingleExtruderJob) -> AmsSlot {
    let primary_family = resolved.material_profile.as_ref().map_or_else(
        || "pla".to_string(),
        |p| p.selection.profile.material.polymer_family.clone(),
    );
    let primary_colour = resolved
        .material_profile
        .as_ref()
        .and_then(|p| p.selection.display_srgb);
    let primary_cost_per_kg = resolved
        .material_profile
        .as_ref()
        .and_then(|p| p.selection.cost_per_kg_usd);
    let primary_flush_flow = resolved
        .effective_max_volumetric_flow_mm3_s()
        .clamp(0.5, 12.0);
    AmsSlot {
        polymer_family: primary_family,
        display_srgb: primary_colour,
        filament_diameter_mm: resolved.recipe.filament_diameter_mm,
        nozzle_temperature_c: job.nozzle_temperature_c,
        first_layer_nozzle_temperature_c: job.first_layer_nozzle_temperature_c,
        flush_temperature_c: job
            .nozzle_temperature_c
            .max(job.first_layer_nozzle_temperature_c),
        flush_volumetric_speed_mm3_s: primary_flush_flow,
        cost_per_kg_usd: primary_cost_per_kg,
    }
}

fn place_default_prime_tower(
    resolved: &ManufacturingIntent,
    job: &SingleExtruderJob,
    occupied_xy: &[([f64; 2], [f64; 2])],
) -> Result<AmsPrimeTower, ManufacturingError> {
    let mut obstacles = occupied_xy.to_vec();
    obstacles.push((
        [
            job.prime_start_mm[0].min(job.prime_end_mm[0]),
            job.prime_start_mm[1].min(job.prime_end_mm[1]),
        ],
        [
            job.prime_start_mm[0].max(job.prime_end_mm[0]),
            job.prime_start_mm[1].max(job.prime_end_mm[1]),
        ],
    ));
    let tower_speed = resolved
        .recipe
        .print_speed_mm_s
        .min(resolved.printer.max_print_feed_mm_s);
    BambuAms::place_prime_tower(
        &resolved.printer,
        &obstacles,
        [35.0, 35.0],
        resolved.recipe.bead_width_mm,
        20.0,
        tower_speed,
        5.0,
    )
    .ok_or_else(|| {
        ManufacturingError::new(
            ManufacturingErrorCode::InvalidSpecification,
            "no free build-plate corner fits the AMS prime tower clear of parts and bed exclusions",
        )
    })
}

/// Configure per-occurrence multi-color Bambu Lab AMS model filament slots.
///
/// `extra_slots` supplies explicit material definitions for slots `1..=K` when
/// provided; any slot index referenced by `assignments` beyond `extra_slots`
/// inherits the primary job's polymer and thermal bounds with a distinct display
/// colour. Preserves any existing `support_slot` / `support_interface_slot` and
/// automatically places a prime tower clear of `occupied_xy`.
pub fn configure_bambu_ams_occurrence_slots(
    current: &ManufacturingIntent,
    extra_slots: &[MaterialProfileSelection],
    assignments: &[AmsOccurrenceSlot],
    occupied_xy: &[([f64; 2], [f64; 2])],
) -> Result<ManufacturingIntent, ManufacturingError> {
    current.validate()?;
    let mut resolved = current.clone();
    let JobWorkflow::CompleteMarlin { job } = &resolved.printer.workflow else {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::UnsupportedCapability,
            "single-nozzle Bambu AMS requires a complete Bambu single-extruder job",
        ));
    };
    if job.bambu_series().is_none() {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::UnsupportedCapability,
            "single-nozzle Bambu AMS requires a Bambu Lab .gcode.3mf delivery setup",
        ));
    }
    let existing = job.bambu_ams().cloned();
    let max_assigned_slot = assignments
        .iter()
        .map(|entry| usize::from(entry.slot))
        .max()
        .unwrap_or(0);
    let max_support_slot = existing
        .as_ref()
        .and_then(|ams| {
            [ams.support_slot, ams.support_interface_slot]
                .into_iter()
                .flatten()
                .map(usize::from)
                .max()
        })
        .unwrap_or(0);
    let required_slots = (max_assigned_slot.max(max_support_slot) + 1)
        .max(1 + extra_slots.len())
        .max(existing.as_ref().map_or(0, |ams| ams.slots.len()));
    let has_non_primary_occurrence = assignments.iter().any(|entry| entry.slot > 0);
    let has_support_ams = existing
        .as_ref()
        .is_some_and(|ams| ams.support_slot.is_some() || ams.support_interface_slot.is_some());

    if !has_non_primary_occurrence && !has_support_ams && extra_slots.is_empty() {
        let JobWorkflow::CompleteMarlin { job } = &mut resolved.printer.workflow else {
            unreachable!()
        };
        job.disable_bambu_ams();
        resolved.validate()?;
        return Ok(resolved);
    }

    let slot_count = required_slots.max(2);
    if slot_count > MAX_AMS_SLOTS {
        return Err(ManufacturingError::new(
            ManufacturingErrorCode::InvalidSpecification,
            format!("Bambu AMS supports at most {MAX_AMS_SLOTS} slots"),
        ));
    }
    let slot0 = primary_ams_slot(&resolved, job);
    let mut slots = Vec::with_capacity(slot_count);
    slots.push(slot0.clone());
    for idx in 1..slot_count {
        if let Some(sel) = extra_slots.get(idx - 1) {
            slots.push(ams_slot_from_selection(sel.clone(), &resolved.printer)?);
        } else if let Some(prev) = existing.as_ref().and_then(|ams| ams.slots.get(idx)) {
            slots.push(prev.clone());
        } else {
            let mut copy = slot0.clone();
            copy.display_srgb =
                Some(DEFAULT_AMS_PALETTE_SRGB[idx % DEFAULT_AMS_PALETTE_SRGB.len()]);
            slots.push(copy);
        }
    }
    let prime_tower = match existing.as_ref().and_then(|ams| ams.prime_tower) {
        Some(tower) if tower.validate(&resolved.printer).is_ok() => tower,
        _ => place_default_prime_tower(&resolved, job, occupied_xy)?,
    };
    let mut cleaned: Vec<AmsOccurrenceSlot> = assignments
        .iter()
        .copied()
        .filter(|entry| entry.slot > 0)
        .collect();
    cleaned.sort_by_key(|entry| entry.occurrence_id.get());
    cleaned.dedup_by_key(|entry| entry.occurrence_id);

    let flush_volumes_mm3 = BambuAms::default_flush_matrix(&slots);
    let ams = BambuAms {
        slots,
        support_slot: existing.as_ref().and_then(|a| a.support_slot),
        support_interface_slot: existing.as_ref().and_then(|a| a.support_interface_slot),
        occurrence_slots: cleaned,
        flush_volumes_mm3,
        prime_tower: Some(prime_tower),
        flush_into_infill: existing
            .as_ref()
            .map_or(resolved.recipe.perimeter_count >= 2, |a| {
                a.flush_into_infill
            }),
        flush_into_support: existing.as_ref().is_none_or(|a| a.flush_into_support),
    };
    let JobWorkflow::CompleteMarlin { job } = &mut resolved.printer.workflow else {
        unreachable!()
    };
    job.enable_bambu_ams(ams)?;
    resolved.validate()?;
    Ok(resolved)
}

/// Assign or clear the Bambu AMS model filament slot for a single occurrence.
pub fn set_bambu_ams_occurrence_slot(
    current: &ManufacturingIntent,
    occurrence_id: OccurrenceId,
    slot: u8,
    slot_selection: Option<MaterialProfileSelection>,
    occupied_xy: &[([f64; 2], [f64; 2])],
) -> Result<ManufacturingIntent, ManufacturingError> {
    let mut assignments: Vec<AmsOccurrenceSlot> = match &current.printer.workflow {
        JobWorkflow::CompleteMarlin { job } => job
            .bambu_ams()
            .map(|ams| ams.occurrence_slots.clone())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    assignments.retain(|entry| entry.occurrence_id != occurrence_id);
    if slot > 0 {
        assignments.push(AmsOccurrenceSlot {
            occurrence_id,
            slot,
        });
    }
    let mut updated =
        configure_bambu_ams_occurrence_slots(current, &[], &assignments, occupied_xy)?;
    if let Some(selection) = slot_selection
        && slot > 0
    {
        let ams_slot = ams_slot_from_selection(selection, &updated.printer)?;
        let JobWorkflow::CompleteMarlin { job } = &mut updated.printer.workflow else {
            unreachable!()
        };
        if let Some(ams) = job.bambu_ams_mut()
            && usize::from(slot) < ams.slots.len()
        {
            ams.slots[usize::from(slot)] = ams_slot;
            ams.flush_volumes_mm3 = BambuAms::default_flush_matrix(&ams.slots);
        }
        updated.validate()?;
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn intent() -> ManufacturingIntent {
        decode_intent(include_bytes!(
            "../../../fixtures/manufacturing/complete-sparse.intent.json"
        ))
        .unwrap()
    }
    fn selection() -> MaterialProfileSelection {
        serde_json::from_slice(include_bytes!(
            "../../../fixtures/manufacturing/material-profile-a.json"
        ))
        .unwrap()
    }
    #[test]
    fn resolution_preserves_hardware_and_captures_overrides_and_identity() {
        let original = intent();
        let mut selected = selection();
        selected.overrides.nozzle_temperature_c = Some(210.0);
        selected.overrides.print_speed_mm_s = Some(25.0);
        let resolved = resolve_material_profile(&original, selected.clone()).unwrap();
        assert_eq!(
            resolved.printer.max_volumetric_flow_mm3_s,
            original.printer.max_volumetric_flow_mm3_s
        );
        assert_eq!(resolved.effective_max_volumetric_flow_mm3_s(), 6.0);
        assert_eq!(resolved.recipe.print_speed_mm_s, 25.0);
        assert_eq!(
            resolved.material_profile.as_ref().unwrap().selection,
            selected
        );
        let JobWorkflow::CompleteMarlin { job } = &resolved.printer.workflow else {
            panic!("complete job")
        };
        assert_eq!(job.nozzle_temperature_c, 210.0);
        assert_eq!(
            decode_intent(&serde_json::to_vec(&resolved).unwrap()).unwrap(),
            resolved
        );
        let mut disagreement = resolved.clone();
        disagreement.recipe.print_speed_mm_s = 26.0;
        assert!(
            disagreement
                .validate()
                .unwrap_err()
                .message
                .contains("disagrees")
        );
        disagreement = resolved.clone();
        disagreement
            .material_profile
            .as_mut()
            .unwrap()
            .resolver_version += 1;
        assert!(disagreement.validate().is_err());
        assert_eq!(
            resolve_material_profile(&resolved, selected).unwrap(),
            resolved
        );
        assert_eq!(original.material_profile, None);
    }
    #[test]
    fn per_tool_resolution_keeps_other_capture_and_rejects_shared_conflicts() {
        let current = decode_intent(include_bytes!(
            "../../../fixtures/manufacturing/fixed-dual-profiles.intent.json"
        ))
        .unwrap();
        let JobWorkflow::FixedDualMarlin { job } = &current.printer.workflow else {
            unreachable!()
        };
        let mut selected = job.tools[0]
            .material_profile
            .as_ref()
            .unwrap()
            .selection
            .clone();
        selected.overrides.print_speed_mm_s = Some(27.0);
        let result =
            resolve_tool_material_profile(&current, &job.tools[0].id, selected.clone()).unwrap();
        let JobWorkflow::FixedDualMarlin { job: changed } = &result.printer.workflow else {
            unreachable!()
        };
        assert_eq!(job.tools[1], changed.tools[1]);
        assert_eq!(changed.tools[0].print_speed_mm_s(&result.recipe), 27.0);
        for case in 0..6 {
            let mut invalid = selected.clone();
            match case {
                0 => invalid.overrides.bed_temperature_c = Some(70.0),
                1 => invalid.profile.material.id = "different-product".into(),
                2 => invalid.profile.nozzle_diameter_mm = 0.6,
                3 => {
                    invalid.profile.cooling_configuration_id = "other-fan".into();
                    invalid.setup.cooling_configuration_id = "other-fan".into();
                }
                4 => invalid.overrides.nozzle_temperature_c = Some(300.0),
                _ => invalid.profile.process.max_bridge_span_mm += 1.0,
            }
            assert!(
                resolve_tool_material_profile(&current, &job.tools[0].id, invalid).is_err(),
                "case{case}"
            );
        }
        assert!(resolve_tool_material_profile(&current, "missing-tool", selected).is_err());
        assert!(current.validate().is_ok());
    }
    #[test]
    fn incompatible_profiles_and_unallowed_limits_refuse_without_clamping() {
        let original = intent();
        for index in 0..10 {
            let mut selected = selection();
            match index {
                0 => selected.profile.nozzle_diameter_mm = 0.8,
                1 => selected.profile.nozzle_diameter_mm = 0.6,
                2 => selected.setup.cooling_configuration_id = "wrong".into(),
                3 => selected.profile.material.requires_abrasion_resistant_nozzle = true,
                4 => selected.profile.max_volumetric_flow_mm3_s = 0.01,
                5 => selected.overrides.nozzle_temperature_c = Some(260.0),
                6 => selected.profile.deposition_limits.max_bead_width_mm = 0.4,
                7 => selected.overrides.flow_multiplier = Some(f64::NAN),
                8 => selected.setup.hotend_id = "changed-hotend".into(),
                _ => selected.setup.nozzle_material = "changed-nozzle-material".into(),
            }
            assert!(
                resolve_material_profile(&original, selected).is_err(),
                "case {index}"
            );
        }
        assert!(original.validate().is_ok());
        assert_eq!(original.material_profile, None);
    }
}

#[cfg(test)]
mod creation_tests {
    use super::*;
    use spiling_contracts::hardware::*;
    use std::sync::Arc;

    #[test]
    fn first_material_creates_portable_defaults_and_keeps_installed_limits_authoritative() {
        let catalog = builtin_catalog().unwrap();
        let hardware = Arc::new(ProjectHardwareCapture {
            setup: catalog
                .setups
                .into_iter()
                .find(|s| matches!(s.printer.workflow, JobWorkflow::CompleteMarlin { .. }))
                .unwrap(),
            plate: catalog.plates[0].clone(),
            face: "textured".into(),
            accessories: Vec::new(),
        });
        let mut selection: MaterialProfileSelection = serde_json::from_slice(include_bytes!(
            "../../../fixtures/manufacturing/material-profile-a.json"
        ))
        .unwrap();
        selection.overrides.nozzle_temperature_c = Some(215.0);
        let intent = create_material_intent(hardware.clone(), selection.clone()).unwrap();
        assert!(matches!(
            intent.recipe.supports,
            SupportPolicy::Breakaway { .. }
        ));
        assert_eq!(intent.hardware, Some(hardware.clone()));
        intent.validate().unwrap();
        let restored = decode_intent(&serde_json::to_vec(&intent).unwrap()).unwrap();
        assert_eq!(restored, intent);
        let mut forged = intent.clone();
        forged.printer.max_print_feed_mm_s *= 0.9;
        assert!(
            forged.validate().is_err(),
            "profile thermal resolution cannot change installed capabilities"
        );
        let mut forged = intent.clone();
        if let JobWorkflow::CompleteMarlin { job } = &mut forged.printer.workflow {
            job.nozzle_temperature_c += 1.0;
        }
        assert!(
            forged.validate().is_err(),
            "thermal target requires captured material authority"
        );
        let mut explicit_off = intent.clone();
        explicit_off.recipe.supports = SupportPolicy::Disabled;
        let resolved = resolve_material_profile(&explicit_off, selection).unwrap();
        assert_eq!(
            resolved.recipe.supports,
            SupportPolicy::Disabled,
            "profile changes cannot re-enable authored Off"
        );
        // Profiles are keyed by compatibility, not printer identity: another
        // printer with the same nozzle keeps the profile; another nozzle refuses it.
        let selection = intent.material_profile.unwrap().selection;
        let mut renamed = hardware.as_ref().clone();
        renamed.setup.printer.id.push_str("-other");
        create_material_intent(Arc::new(renamed), selection.clone()).unwrap();
        let mut wrong = hardware.as_ref().clone();
        wrong.setup.printer.nozzle_diameter_mm = 0.6;
        assert!(create_material_intent(Arc::new(wrong), selection).is_err());
    }

    #[test]
    fn one_step_defaults_cover_every_shipped_single_tool_setup_and_record_the_choice() {
        let catalog = builtin_catalog().unwrap();
        let mut created = 0;
        for setup in &catalog.setups {
            let hardware = Arc::new(catalog.stock_capture(setup).unwrap());
            for family in spiling_contracts::manufacturing::GENERIC_FAMILIES {
                for quality in QualityPreset::ALL {
                    for supports in [SupportChoice::Automatic, SupportChoice::Off] {
                        let request = DefaultIntentRequest {
                            material: DefaultMaterialChoice::Generic {
                                polymer_family: family.to_lowercase(),
                            },
                            quality,
                            priority: PrintPriority::Balanced,
                            supports,
                            support_interface_material: None,
                        };
                        let result = create_requested_intent(hardware.clone(), &request, |_| {
                            unreachable!("generic choices need no project filament")
                        });
                        if !matches!(setup.printer.workflow, JobWorkflow::CompleteMarlin { .. }) {
                            assert_eq!(
                                result.unwrap_err().code,
                                ManufacturingErrorCode::UnsupportedCapability
                            );
                            continue;
                        }
                        if matches!(family, "PA-CF" | "PETG-CF")
                            && !setup.id.starts_with("bambulab.x1")
                        {
                            let err = result.unwrap_err();
                            assert!(
                                err.message.contains("abrasion-resistant nozzle"),
                                "expected abrasion-resistant nozzle refusal for {family} on {}, got {err:?}",
                                setup.id
                            );
                            continue;
                        }
                        let intent = result.unwrap();
                        intent.validate().unwrap();
                        created += 1;
                        assert_eq!(intent.hardware.as_deref(), Some(hardware.as_ref()));
                        assert_eq!(
                            QualityPreset::from_recipe_id(&intent.recipe.id),
                            Some(quality)
                        );
                        let profile = &intent.material_profile.as_ref().unwrap().selection.profile;
                        assert_eq!(profile.material.polymer_family, family);
                        assert_eq!(
                            matches!(intent.recipe.supports, SupportPolicy::Disabled),
                            supports == SupportChoice::Off
                        );
                        assert_eq!(
                            intent.recipe.layer_height_mm,
                            quality.layer_height_mm(setup.printer.nozzle_diameter_mm)
                        );
                    }
                }
            }
        }
        // 11 single-tool setups: 9 brass-nozzle (9 non-abrasive families) + 2 hardened X1C/X1E (all 11 families).
        assert_eq!(created, (9 * 9 + 2 * 11) * 3 * 2);
    }
    #[test]
    fn project_filaments_choose_their_nozzle_profile_or_explain_why_not() {
        let catalog = builtin_catalog().unwrap();
        let setup = catalog.find_setup("prusa.mk4s.04").unwrap();
        let material = MaterialDefinition {
            id: "catalog.example".into(),
            revision: "1".into(),
            manufacturer: "Example".into(),
            product: "Example PETG".into(),
            polymer_family: "PETG".into(),
            filler: None,
            filament_diameter_mm: 1.75,
            requires_abrasion_resistant_nozzle: false,
        };
        let profiles = generic_profiles_for(&material).unwrap();
        use spiling_contracts::library::*;
        let mut filament = FilamentDefinition {
            declaration: FilamentDeclaration {
                brand: Some("Example".into()),
                material_label: Some("PETG".into()),
                diameter_mm: Some(1.75),
                hueforge_td_mm: None,
                cost_per_kg_usd: None,
            },
            catalog_origin: None,
            name: "Example PETG".into(),
            material: Some(material),
            color_name: None,
            appearance: None,
            profiles: Vec::new(),
            source: DefinitionSource::Operator,
        };
        filament.profiles = profiles.clone();
        let selection = filament_selection(setup, &filament, None).unwrap();
        assert_eq!(selection.profile.nozzle_diameter_mm, 0.4);
        assert_eq!(selection.profile.material.id, "catalog.example");
        let mut doubled = filament.clone();
        let mut twin = profiles[1].clone();
        twin.id.push_str(".twin");
        doubled.profiles.push(twin.clone());
        let error = filament_selection(setup, &doubled, None).unwrap_err();
        assert!(error.message.contains("choose one of"), "{}", error.message);
        assert_eq!(
            filament_selection(setup, &doubled, Some(&twin.id))
                .unwrap()
                .profile
                .id,
            twin.id
        );
        filament.profiles.retain(|p| p.nozzle_diameter_mm != 0.4);
        let error = filament_selection(setup, &filament, None).unwrap_err();
        assert!(error.message.contains("0.4 mm nozzle"), "{}", error.message);
    }

    #[test]
    fn requested_intent_wires_bambu_ams_support_interface_clear_of_plate_parts_and_refuses_non_bambu()
     {
        let catalog = builtin_catalog().unwrap();
        let a1 = catalog.find_setup("bambulab.a1.04").unwrap();
        let a1_hw = Arc::new(catalog.stock_capture(a1).unwrap());
        let request = DefaultIntentRequest {
            material: DefaultMaterialChoice::Generic {
                polymer_family: "pla".into(),
            },
            quality: QualityPreset::Draft,
            priority: PrintPriority::Balanced,
            supports: SupportChoice::Automatic,
            support_interface_material: Some(DefaultMaterialChoice::Generic {
                polymer_family: "petg".into(),
            }),
        };
        // Occupy the rear-left corner so placement must pick another free corner.
        let occupied = [([0.0, 200.0], [60.0, 256.0])];
        let intent = create_requested_intent_for_plate(a1_hw, &request, &occupied, |_| {
            unreachable!("generic choices need no project filament")
        })
        .unwrap();
        intent.validate().unwrap();
        let JobWorkflow::CompleteMarlin { job } = &intent.printer.workflow else {
            panic!("complete job");
        };
        let ams = job.bambu_ams().expect("AMS attached");
        assert_eq!(ams.slots.len(), 2);
        assert_eq!(ams.support_interface_slot, Some(1));
        assert_eq!(ams.flush_volume_mm3(0, 1), 500.0);
        let tower = ams.prime_tower.expect("prime tower placed");
        assert!(
            tower.min_xy_mm()[0] > 60.0,
            "tower must avoid occupied rear-left corner: {tower:?}"
        );

        // Non-Bambu setups refuse AMS support-interface material explicitly.
        let mk4s = catalog.find_setup("prusa.mk4s.04").unwrap();
        let mk4s_hw = Arc::new(catalog.stock_capture(mk4s).unwrap());
        let err = create_requested_intent_for_plate(mk4s_hw, &request, &[], |_| unreachable!())
            .unwrap_err();
        assert_eq!(err.code, ManufacturingErrorCode::UnsupportedCapability);
    }

    #[test]
    fn priority_shapes_derived_walls_infill_speeds_and_accelerations() {
        let catalog = builtin_catalog().unwrap();
        for setup_id in ["bambulab.x1c.04", "prusa.mk4s.04"] {
            let setup = catalog.find_setup(setup_id).unwrap();
            let hw = Arc::new(catalog.stock_capture(setup).unwrap());
            let build = |priority| {
                let req = DefaultIntentRequest {
                    material: DefaultMaterialChoice::Generic {
                        polymer_family: "PLA".into(),
                    },
                    quality: QualityPreset::Standard,
                    priority,
                    supports: SupportChoice::Off,
                    support_interface_material: None,
                };
                let intent = create_requested_intent(hw.clone(), &req, |_| unreachable!()).unwrap();
                intent.validate().unwrap();
                intent
            };
            let balanced = build(PrintPriority::Balanced);
            let fast = build(PrintPriority::Fast);
            let surface = build(PrintPriority::Surface);
            let precision = build(PrintPriority::Precision);
            let strength = build(PrintPriority::Strength);

            assert_eq!(balanced.recipe.perimeter_count, 2);
            assert_eq!(surface.recipe.perimeter_count, 3);
            assert_eq!(precision.recipe.perimeter_count, 3);
            assert_eq!(strength.recipe.perimeter_count, 4);
            assert_eq!(
                balanced.recipe.sparse_infill,
                SparseInfillPolicy::CrossHatch
            );
            assert_eq!(surface.recipe.sparse_infill, SparseInfillPolicy::CrossHatch);
            assert_eq!(
                precision.recipe.sparse_infill,
                SparseInfillPolicy::CrossHatch
            );
            assert_eq!(fast.recipe.sparse_infill, SparseInfillPolicy::Lightning);
            assert_eq!(strength.recipe.sparse_infill, SparseInfillPolicy::Gyroid);
            assert!(surface.recipe.top_surface.uniform_outer_sheen);
            assert!(!balanced.recipe.top_surface.uniform_outer_sheen);
            assert!(!fast.recipe.top_surface.uniform_outer_sheen);
            assert!(fast.recipe.infill_fraction < balanced.recipe.infill_fraction);
            assert!(strength.recipe.infill_fraction > balanced.recipe.infill_fraction);
            assert!(
                surface.recipe.role_speeds.unwrap().outer_wall_mm_s
                    < balanced.recipe.role_speeds.unwrap().outer_wall_mm_s
            );
            let sa = surface.recipe.role_accelerations.unwrap();
            let ba = balanced.recipe.role_accelerations.unwrap();
            let fa = fast.recipe.role_accelerations.unwrap();
            assert!(sa.outer_wall_mm_s2 < ba.outer_wall_mm_s2);
            assert!(ba.outer_wall_mm_s2 < fa.outer_wall_mm_s2);
            assert_eq!(balanced.recipe.process.fan_ramp_layers, 3);
            assert!((balanced.recipe.process.bridge_flow_factor - 0.90).abs() < 1e-9);
        }
    }
}
