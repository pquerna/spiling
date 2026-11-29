// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
use super::*;
use crate::hardware::builtin_catalog;

fn described() -> Vec<HardwareSetupDefinition> {
    builtin_catalog()
        .unwrap()
        .setups
        .into_iter()
        .filter(|s| s.machine.is_some())
        .collect()
}

#[test]
fn every_catalog_printer_reference_has_a_derived_setup() {
    let setups = described();
    for (vendor, model) in [
        ("Prusa Research", "Original Prusa MK4S"),
        ("Bambu Lab", "A1"),
        ("Bambu Lab", "A1 mini"),
        ("Creality", "Ender-3 V3 SE"),
        ("Generic", "Klipper Cartesian"),
        ("Generic", "Marlin bed-slinger"),
    ] {
        let s = setups
            .iter()
            .find(|s| s.model.vendor == vendor && s.model.model == model)
            .unwrap_or_else(|| panic!("{vendor} {model} has no setup"));
        let m = s.machine.as_ref().unwrap();
        assert_eq!(s.model.declared_volume_mm, Some(m.build_envelope()));
        assert_eq!(m.lineage.first().map(String::as_str), Some("generic.fff"));
    }
}

#[test]
fn derived_lifecycle_lies_inside_the_bed_and_parks_above_any_part() {
    for s in described() {
        let JobWorkflow::CompleteMarlin { job } = &s.printer.workflow else {
            panic!("derived setups are complete jobs");
        };
        let e = s.printer.build_envelope;
        let park = [job.park_xy_mm[0], job.park_xy_mm[1], e.max[2]];
        for p in [job.prime_start_mm, job.prime_end_mm, park] {
            assert!(
                (0..3).all(|a| p[a] >= e.min[a] && p[a] <= e.max[a]),
                "{}",
                s.id
            );
        }
        assert_eq!(job.park_clearance_mm, 10.0);
        assert!(job.prime_start_mm[1] < e.max[1]);
    }
}

#[test]
fn deposition_limits_scale_with_the_nozzle() {
    let s = described()
        .into_iter()
        .find(|s| s.id == "generic.marlin-bedslinger.04")
        .unwrap();
    let l = s.printer.deposition_limits;
    assert_eq!((l.min_bead_width_mm, l.max_bead_width_mm), (0.3, 0.75));
    assert_eq!(l.max_bead_height_mm, 0.3);
    let mut m = s.machine.clone().unwrap();
    m.declare(MachineLimit::NozzleDiameterMm, 0.8);
    assert_eq!(
        m.source(MachineLimit::NozzleDiameterMm),
        Some(&FactSource::OperatorDeclared)
    );
    let p = m.derive_printer(&s.id, &s.label).unwrap();
    assert_eq!(p.deposition_limits.min_bead_width_mm, 0.6);
    assert_eq!(p.deposition_limits.max_bead_width_mm, 1.5);
    assert_eq!(p.deposition_limits.max_bead_height_mm, 0.6);
}

#[test]
fn small_bed_edits_rederive_lifecycle_inside_the_new_bed() {
    let mut s = described()
        .into_iter()
        .find(|s| s.id == "generic.klipper-cartesian.04")
        .unwrap();
    let m = s.machine.as_mut().unwrap();
    m.declare(MachineLimit::BedXMm, 180.0);
    m.declare(MachineLimit::BedYMm, 180.0);
    m.declare(MachineLimit::MaxZMm, 180.0);
    // The stale printer no longer matches its facts.
    assert!(s.validate().is_err());
    s.rederive().unwrap();
    let JobWorkflow::CompleteMarlin { job } = &s.printer.workflow else {
        unreachable!()
    };
    assert_eq!(job.prime_start_mm, [9.0, 171.0, 0.2]);
    assert_eq!(job.park_xy_mm, [9.0, 171.0]);
}

#[test]
fn published_print_cap_is_separate_from_travel() {
    let s = described()
        .into_iter()
        .find(|s| s.id == "creality.ender-3-v3-se.04")
        .unwrap();
    // The Ender publishes a 250 mm/s print speed; travel inherits the family.
    assert_eq!(s.printer.max_print_feed_mm_s, 250.0);
    assert_eq!(s.printer.max_travel_feed_mm_s, 800.0);
}

#[test]
fn generic_defaults_are_sized_for_modern_printers_and_sourced() {
    let s = described()
        .into_iter()
        .find(|s| s.id == "generic.klipper-cartesian.04")
        .unwrap();
    let m = s.machine.as_ref().unwrap();
    assert!(s.printer.max_print_feed_mm_s >= 500.0);
    assert!(m.limit(MachineLimit::MaxAccelerationMmS2) >= 20_000.0);
    assert!(s.printer.max_volumetric_flow_mm3_s >= 25.0);
    assert!(m.limits.iter().all(|l| matches!(
        &l.source,
        FactSource::FamilyDefault { family } if family == "generic.fff"
    )));
    let mk4s = described()
        .into_iter()
        .find(|s| s.id == "prusa.mk4s.04")
        .unwrap();
    let m = mk4s.machine.unwrap();
    assert!(matches!(
        m.source(MachineLimit::BedXMm),
        Some(FactSource::Published { .. })
    ));
    assert!(matches!(
        m.source(MachineLimit::MaxVolumetricFlowMm3S),
        Some(FactSource::FamilyDefault { .. })
    ));
}

#[test]
fn inheritance_refuses_cycles_missing_facts_and_foreign_defaults() {
    let base = |id: &str, parent: Option<&str>| MachineLayer {
        id: id.into(),
        parent: parent.map(Into::into),
        firmware: None,
        kinematics: None,
        levelling: None,
        heated_bed: None,
        arc_moves: None,
        printer_model: None,
        delivery: None,
        bed_exclusions: None,
        enclosed_chamber: None,
        chamber_heater_max_c: None,
        auxiliary_part_fan: None,
        chamber_exhaust_fan: None,
        firmware_auto_pressure_advance: None,
        limits: vec![],
        extruder_drive: None,
    };
    let cycle = [base("a", Some("b")), base("b", Some("a"))];
    assert!(
        MachineDescription::resolve(&cycle, "a")
            .unwrap_err()
            .contains("cycle")
    );
    assert!(MachineDescription::resolve(&[base("a", None)], "a").is_err());
    let mut foreign = base("a", None);
    foreign.limits.push(SourcedLimit {
        key: MachineLimit::BedXMm,
        value: 100.0,
        source: FactSource::FamilyDefault {
            family: "other".into(),
        },
    });
    assert!(
        MachineDescription::resolve(&[foreign], "a")
            .unwrap_err()
            .contains("family default")
    );
}

#[test]
fn machine_description_has_checked_wire_roundtrip() {
    for s in described() {
        let wire: crate::rpc::HardwareSetupDefinition = s.clone().try_into().unwrap();
        let back: HardwareSetupDefinition = wire.try_into().unwrap();
        assert_eq!(s, back);
    }
}

#[test]
fn firmware_family_selects_dialect_and_lifecycle_table() {
    use crate::manufacturing::{LifecycleBlock, LifecycleStep as S, OutputDialect as D};
    let setups = described();
    let get = |id: &str| setups.iter().find(|s| s.id == id).unwrap();
    let lifecycle = |s: &HardwareSetupDefinition| match &s.printer.workflow {
        JobWorkflow::CompleteMarlin { job } => job.lifecycle.clone(),
        _ => unreachable!(),
    };
    let expect = [
        ("creality.ender-3-v3-se.04", D::Marlin2SingleExtruderGcodeV1),
        (
            "generic.marlin-bedslinger.04",
            D::Marlin2SingleExtruderGcodeV1,
        ),
        ("prusa.mk4s.04", D::PrusaMarlinSingleExtruderGcodeV1),
        (
            "generic.klipper-cartesian.04",
            D::KlipperSingleExtruderGcodeV1,
        ),
        ("bambulab.a1.04", D::BambuLabGcode3mfV1),
        ("bambulab.a1-mini.04", D::BambuLabGcode3mfV1),
    ];
    for (id, dialect) in expect {
        let s = get(id);
        assert_eq!(s.printer.capabilities.output_dialect, dialect, "{id}");
        let l = lifecycle(s);
        // Probe-mesh printers level every print, after homing and bed wait.
        let home = l.start.iter().position(|x| *x == S::Home).unwrap();
        let probe = l.start.iter().position(|x| *x == S::ProbeMesh).unwrap();
        assert!(home < probe, "{id}");
        assert!(!l.start.contains(&S::LevellingOff) && !l.start.contains(&S::CelsiusUnits));
        assert_eq!(
            l.start.contains(&S::VolumetricOff),
            dialect == D::Marlin2SingleExtruderGcodeV1,
            "{id}"
        );
        // Bambu packages its program; no other dialect declares a package.
        let job = match &s.printer.workflow {
            JobWorkflow::CompleteMarlin { job } => job,
            _ => unreachable!(),
        };
        assert_eq!(
            job.delivery.is_some(),
            dialect == D::BambuLabGcode3mfV1,
            "{id}"
        );
    }
    // Bambu homes and probes at a waited 140 °C standby and enables its
    // printer services first.
    let a1 = lifecycle(get("bambulab.a1.04"));
    let standby = Some(140.0);
    let at = |step: &S| a1.start.iter().position(|x| x == step).unwrap();
    assert!(at(&S::NozzleWait { standby_c: standby }) < at(&S::Home));
    assert!(matches!(&a1.start[3], S::Block { block } if block.lines == ["M975 S1", "M412 S1"]));
    let mk4s = lifecycle(get("prusa.mk4s.04"));
    assert_eq!(
        mk4s.start[..2],
        [
            S::NozzleCheck,
            S::ModelCheck {
                model: "MK4S".into()
            }
        ]
    );
    // Stored-mesh Marlin restores the mesh; Klipper macros replace the table.
    let mut marlin = get("generic.marlin-bedslinger.04").clone();
    let m = marlin.machine.as_mut().unwrap();
    m.levelling = BedLevelling::StoredMesh;
    marlin.rederive().unwrap();
    assert!(lifecycle(&marlin).start.contains(&S::RestoreMesh));
    let mut klipper = get("generic.klipper-cartesian.04").clone();
    let m = klipper.machine.as_mut().unwrap();
    m.start_block = Some(LifecycleBlock::klipper_start_print());
    m.end_block = Some(LifecycleBlock::klipper_end_print());
    klipper.rederive().unwrap();
    let l = lifecycle(&klipper);
    assert!(!l.start.contains(&S::Home) && !l.start.contains(&S::ProbeMesh));
    assert!(l.start.contains(&S::RestoreModes) && l.start.contains(&S::ResetExtrusion));
    assert_eq!(l.end.len(), 4, "{:?}", l.end);
    // A block line too long for Marlin's command buffer refuses derivation.
    let mut long = get("generic.marlin-bedslinger.04").clone();
    let m = long.machine.as_mut().unwrap();
    let mut block = LifecycleBlock::klipper_end_print();
    block.lines = vec![format!("M117 {}", "x".repeat(96))];
    m.end_block = Some(block);
    assert!(long.rederive().is_err());
}

#[test]
fn bambu_p1_x1_setups_carry_the_cutter_corner_and_their_series_start() {
    use crate::manufacturing::{BambuSeries, DeliveryPackage, LifecycleStep, ThermalEffect};
    for (id, model_id) in [
        ("bambulab.p1s.04", "C12"),
        ("bambulab.p1p.04", "C11"),
        ("bambulab.x1c.04", "BL-P001"),
        ("bambulab.x1e.04", "C13"),
    ] {
        let setup = described().into_iter().find(|s| s.id == id).unwrap();
        let p = &setup.printer;
        assert_eq!(p.build_envelope.max, [256.0, 256.0, 250.0], "{id}");
        assert_eq!(p.bed_exclusions.len(), 1);
        assert_eq!(p.bed_exclusions[0].max_xy_mm, [18.0, 28.0]);
        let JobWorkflow::CompleteMarlin { job } = &p.workflow else {
            panic!()
        };
        let Some(DeliveryPackage::BambuGcode3mf {
            printer_model_id,
            series,
            ..
        }) = &job.delivery
        else {
            panic!()
        };
        assert_eq!(
            (printer_model_id.as_str(), *series),
            (model_id, BambuSeries::P1X1)
        );
        let blocks: Vec<_> = job.lifecycle.blocks().map(|(_, b)| b).collect();
        let purge = blocks
            .iter()
            .find(|b| b.label.contains("purge"))
            .expect("P1/X1 purge and wipe");
        assert_eq!(purge.effects.nozzle, ThermalEffect::Standby);
        assert!(blocks.iter().any(|b| b.lines == ["G29.1 Z-0.04"]));
        // The purge follows homing; levelling and the print wait follow it.
        let at =
            |f: &dyn Fn(&LifecycleStep) -> bool| job.lifecycle.start.iter().position(f).unwrap();
        let home = at(&|s| *s == LifecycleStep::Home);
        let wipe =
            at(&|s| matches!(s, LifecycleStep::Block { block } if block.label.contains("purge")));
        let probe = at(&|s| *s == LifecycleStep::ProbeMesh);
        assert!(home < wipe && wipe < probe);
    }
    // A1 and A1 mini carry their own textured-plate trim and model-specific wiper purge.
    for (id, wiper) in [
        ("bambulab.a1.04", "G1 X-48.2 Y0 F18000"),
        ("bambulab.a1-mini.04", "G1 X-13.5 Y0 F18000"),
    ] {
        let a1 = described().into_iter().find(|s| s.id == id).unwrap();
        let JobWorkflow::CompleteMarlin { job } = &a1.printer.workflow else {
            panic!()
        };
        assert!(
            job.lifecycle
                .blocks()
                .any(|(_, b)| b.lines == ["G29.1 Z-0.02"]),
            "{id}"
        );
        let purge = job
            .lifecycle
            .blocks()
            .map(|(_, b)| b)
            .find(|b| b.label.contains("purge"))
            .expect("A1 series purge and wipe");
        assert_eq!(purge.effects.nozzle, ThermalEffect::Standby, "{id}");
        assert!(purge.lines.iter().any(|l| l == wiper), "{id}");
        let at =
            |f: &dyn Fn(&LifecycleStep) -> bool| job.lifecycle.start.iter().position(f).unwrap();
        let home = at(&|s| *s == LifecycleStep::Home);
        let wipe =
            at(&|s| matches!(s, LifecycleStep::Block { block } if block.label.contains("purge")));
        let probe = at(&|s| *s == LifecycleStep::ProbeMesh);
        assert!(home < wipe && wipe < probe, "{id}");
    }
}

#[test]
fn bed_exclusions_admit_touching_beads_and_refuse_the_prime_inside() {
    use crate::manufacturing::BedExclusion;
    let x = BedExclusion {
        id: "corner".into(),
        min_xy_mm: [0.0, 0.0],
        max_xy_mm: [18.0, 28.0],
        max_material_z_mm: 0.0,
    };
    // Touching from outside, at the bead's half-width, is admitted.
    assert!(x.admits_bead([18.25, 0.0], [18.25, 40.0], 0.25, 0.2));
    assert!(!x.admits_bead([18.125, 0.0], [18.125, 40.0], 0.25, 0.2));
    // A segment crossing the region with both ends outside.
    assert!(!x.admits_bead([-5.0, 10.0], [30.0, 10.0], 0.2, 0.2));
    // Diagonal clearance past the corner.
    assert!(x.admits_bead([19.0, 29.0], [30.0, 40.0], 1.0, 0.2));
    assert!(!x.admits_bead([18.5, 28.5], [30.0, 40.0], 1.0, 0.2));
    // Below a raised ceiling everything is admitted.
    let mut low = x.clone();
    low.max_material_z_mm = 5.0;
    assert!(low.admits_bead([1.0, 1.0], [2.0, 2.0], 0.2, 4.0));
    assert!(!low.admits_bounds([1.0, 1.0], [2.0, 2.0], 6.0));
    // A machine whose prime crosses an exclusion does not derive.
    let mut setup = described()
        .into_iter()
        .find(|s| s.id == "bambulab.p1s.04")
        .unwrap();
    let machine = setup.machine.as_mut().unwrap();
    machine.bed_exclusions[0].exclusion.min_xy_mm = [0.0, 200.0];
    machine.bed_exclusions[0].exclusion.max_xy_mm = [40.0, 256.0];
    assert!(
        machine
            .derive_printer("p", "P")
            .unwrap_err()
            .contains("prime line")
    );
}
