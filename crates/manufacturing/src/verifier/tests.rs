// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

use super::*;
use spiling_contracts::geometry::AabbMm;
use spiling_contracts::manufacturing::{
    DepositionKind, DepositionPath, MotionSpace, OutputDialect, PlanarPrintRecipe, PrintLayer,
    PrinterCapabilities, PrinterCoordinateFrame, PrinterSpecification,
};

/// Programs in these tests are edited as text; the verifier reads chunked bytes.
fn chunks(program: &str) -> ChunkSource {
    ChunkSource::from_slice(program.as_bytes(), u64::MAX).unwrap()
}
fn verify(
    program: &str,
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
) -> Result<VerificationReport, ManufacturingError> {
    super::verify(&chunks(program), plan, intent, cancel)
}
fn verify_actual(
    program: &str,
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
    replay: Option<&mut ReplaySink>,
) -> Result<VerificationReport, ManufacturingError> {
    super::verify_actual(
        &chunks(program),
        plan,
        intent,
        cancel,
        replay.map(ReplayTarget::Existing),
    )
}
fn emit_text(
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
) -> Result<String, ManufacturingError> {
    let program = crate::backend::emit(plan, intent, cancel)?;
    Ok(String::from_utf8(program.to_vec().unwrap()).unwrap())
}

// This independent numeric golden is not emitter output. A circular bead of
// diameter 1 and filament of diameter 2 gives E = path length / 4 exactly.
const GOLDEN: &str = "\
; Independent software-only numeric fixture
G21
G90
M82
G92 E0
M106 S0
G0 X1 Y1 Z1 F1200
G1 X5 Y1 Z1 E1 F600
G1 X5 Y5 Z1 E2 F600
G1 X1 Y5 Z1 E3 F600
G1 X1 Y1 Z1 E4 F600
G0 X2 Y2 Z1 F1200
G1 X6 Y2 Z1 E5 F600
G0 X2 Y2 Z2 F1200
G1 X2 Y6 Z2 E6 F600
";

fn coverage() -> PlanarRegionCoverage {
    PlanarRegionCoverage {
        web_roof_domains: Vec::new(),
        skin_bridge_domains: Vec::new(),
        process_diaphragms: Vec::new(),
        diaphragm_area_mm2: 0.0,
        section_area_mm2: 16.0,
        source_section_area_mm2: 16.0,
        surface_added_area_mm2: 0.0,
        separator_area_mm2: 0.0,
        process_interfaces: Vec::new(),
        wall_area_mm2: 16.0,
        bottom_skin_area_mm2: 0.0,
        top_skin_area_mm2: 0.0,
        solid_interior_area_mm2: 0.0,
        sparse_interior_area_mm2: 0.0,
        intentional_void_area_mm2: 0.0,
        protected_hole_area_mm2: 0.0,
        nominal_deposition_volume_mm3: 0.0,
        support_area_mm2: 0.0,
        support_nominal_deposition_volume_mm3: 0.0,
        unsupported_overhang_mm: 0.0,
        unsupported_overhang_bounds_mm: None,
        support_omitted_wall_mm: 0.0,
        thin_widened_mm: 0.0,
        thin_omitted_area_mm2: 0.0,
        process_regions: vec![],
    }
}
pub(super) fn refresh_volumes(intent: &ManufacturingIntent, plan: &mut NormalizedPrintPlan) {
    plan.native_geometry.certified_layer_count = plan.layers.len() as u32;
    plan.native_geometry.slab_count = plan.layers.len() as u32;
    plan.native_geometry
        .source_feature_coverage
        .disjoint_source_layer_count = plan.layers.len() as u32;
    for layer in &mut plan.layers {
        let mut object = 0.0;
        let mut support = 0.0;
        for path in &layer.paths {
            let process = intent.process_for_path(path).unwrap();
            let height = path.height_mm();
            let flow = process.flow_multiplier
                * if layer.index == 0 {
                    process.policy.first_layer_flow_factor
                } else {
                    1.0
                };
            let volume: f64 = path
                .checked_edges()
                .unwrap()
                .map(|edge| {
                    let area = ((edge.width_mm - height) * height
                        + std::f64::consts::PI * (height / 2.0).powi(2))
                        * flow;
                    distance(edge.points_mm[0], edge.points_mm[1])
                        * area
                        * if path.kind == DepositionKind::Bridge {
                            process.policy.bridge_flow_factor
                        } else {
                            1.0
                        }
                })
                .sum();
            if path.kind.is_support() {
                support += volume;
            } else if path.kind.is_model() {
                object += volume;
            }
        }
        layer.region_coverage.nominal_deposition_volume_mm3 = object;
        layer.region_coverage.support_nominal_deposition_volume_mm3 = support;
    }
}
pub(super) fn fixture() -> (ManufacturingIntent, NormalizedPrintPlan) {
    let intent = ManufacturingIntent {
        hardware: None,
        material_profile: None,
        printer: PrinterSpecification {
            schema_version: MANUFACTURING_SCHEMA_VERSION,
            id: "software-fixture".into(),
            revision: "1".into(),
            name: "Not a physical printer".into(),
            coordinate_frame: PrinterCoordinateFrame::RightHandedMillimetres,
            build_envelope: AabbMm {
                min: [0.0; 3],
                max: [100.0; 3],
            },
            components: vec![],
            capabilities: PrinterCapabilities {
                motion_space: MotionSpace::CartesianXyz,
                extruders: 1,
                output_dialect: OutputDialect::CartesianAbsoluteGcodeV1,
                generated_supports: false,
                arc_moves: false,
            },
            workflow: JobWorkflow::DiagnosticBodyOnly,
            nozzle_diameter_mm: 1.0,
            motion_resolution: spiling_contracts::manufacturing::MotionResolution {
                xy_mm: 0.0125,
                z_mm: 0.0025,
            },
            deposition_limits: DepositionLimits {
                min_bead_width_mm: 0.000001,
                max_bead_width_mm: 1.01,
                min_bead_height_mm: 0.0025,
                max_bead_height_mm: 1.0,
            },
            max_print_feed_mm_s: 100.0,
            max_travel_feed_mm_s: 100.0,
            max_volumetric_flow_mm3_s: 100.0,
            bed_exclusions: vec![],
        },
        recipe: PlanarPrintRecipe {
            id: "recipe".into(),
            revision: "1".into(),
            material_id: "nominal-only".into(),
            material_revision: "1".into(),
            filament_diameter_mm: 2.0,
            layer_height_mm: 1.0,
            layer_height_policy: LayerHeightPolicy::ProtectedMaximum,
            bead_width_mm: 1.0,
            sparse_infill: SparseInfillPolicy::Fine,
            perimeter_count: 1,
            seam_policy: SeamPolicy::Nearest,
            rectilinear_axis: RectilinearAxisPolicy::AlternatingXY,
            top_skin_axis: RectilinearAxisPolicy::AlternatingXY,
            infill_fraction: 1.0,
            top_skin_thickness_mm: 1.0,
            bottom_skin_thickness_mm: 1.0,
            print_speed_mm_s: 10.0,
            travel_speed_mm_s: 20.0,
            flow_multiplier: 1.0,
            process: ProcessPolicy {
                first_layer_speed_factor: 1.0,
                first_layer_flow_factor: 1.0,
                fan_first_layers: 0,
                fan_after_first_layers: 0,
                fan_ramp_layers: 0,
                avoid_crossing_walls: false,
                bridge_speed_factor: 0.5,
                bridge_flow_factor: 1.0,
                bridge_fan_pwm: 255,
                max_bridge_span_mm: 5.0,
                retraction: RetractionPolicy::Disabled,
                minimum_layer_time_s: 0.0,
                minimum_print_speed_mm_s: 10.0,
                fan_short_layer_time_s: 0.0,
                fan_short_layer_pwm: 255,
            },
            supports: SupportPolicy::Disabled,
            priority: PrintPriority::Balanced,
            wall_order: WallOrderPolicy::Auto,
            role_speeds: None,
            role_accelerations: None,
            top_surface: TopSurfacePolicy::default(),
            scarf_seam: ScarfSeamPolicy::Disabled,
            compensation: DimensionalCompensation::default(),
            face_rules: Vec::new(),
            layer_pauses: Vec::new(),
            first_layer_height_mm: None,
            skirt: None,
            brim: None,
            road_tolerances: spiling_contracts::manufacturing::RoadTolerances::FDM,
        },
    };
    let mut plan = NormalizedPrintPlan {
        routing_tool_orders: Vec::new(),
        interior_selection: None,
        functional_material_frame: None,
        material_frames: Vec::new(),
        material_domains: Vec::new(),
        schema_version: MANUFACTURING_SCHEMA_VERSION,
        sparse_bands: vec![],
        adhesion: Default::default(),
        resolved_seam_avoid_zones: Vec::new(),
        arena: CachedPlanArena::none(),
        process_resolution: Vec::new(),
        native_geometry: NativeGeometryCoverageSummary {
            requested_shape_error_mm: intent.recipe.native_shape_error_mm(),
            achieved_shape_error_mm: 0.0,
            height_merge_mm: 0.0025,
            height_analysis_count: 1,
            slab_count: 1,
            certified_layer_count: 2,
            event_count: 2,
            geometry_work: 1,
            evidence: PreflightEvidence::Certified,
            skin_coverage: SkinCoverageScope::ScheduledMaterialDistance,
            support_clearance: SupportClearanceScope::ContinuousTargetOuterOccupancy,
            source_feature_coverage: NativeFeatureCoverageSummary {
                disjoint_source_layer_count: 2,
                invariant_source_union_layer_count: 0,
                native_interface_complex_layer_count: 0,
                owned_critical_slab_count: 0,
            },
        },
        surface_resolution: Vec::new(),
        sampling_tolerance_mm: 0.005,
        offset_tolerance_mm: 0.001,
        surface_tolerance_mm: 0.001,
        layer_quantization_mm: 0.000_001,
        support_grid_cell_xyz6: spiling_contracts::manufacturing::SUPPORT_GRID_CELL_XYZ6,
        layers: vec![
            PrintLayer {
                skin_command_fits: Vec::new(),
                index: 0,
                hatch_course: 0,
                z_mm: 1.0,
                lower_z_mm: 0.0,
                height_mm: 1.0,
                section_z_mm: 0.5,
                region_coverage: coverage(),
                paths: vec![
                    DepositionPath {
                        material_domain: None,
                        kind: DepositionKind::Perimeter,
                        owner: Some(DepositionOwner::Wall),
                        width: WidthProfile::Constant { width_mm: 1.0 },
                        physical_z_mm: [0.0, 1.0],
                        points_mm: vec![
                            [1.0, 1.0, 1.0],
                            [5.0, 1.0, 1.0],
                            [5.0, 5.0, 1.0],
                            [1.0, 5.0, 1.0],
                            [1.0, 1.0, 1.0],
                        ],
                        arcs: Vec::new(),
                        exposed: false,
                        connectors: Vec::new(),
                        overhangs: Vec::new(),
                        ams_slot: None,
                    },
                    DepositionPath {
                        material_domain: None,
                        kind: DepositionKind::SolidFill,
                        owner: None,
                        width: WidthProfile::Constant { width_mm: 1.0 },
                        physical_z_mm: [0.0, 1.0],
                        points_mm: vec![[2.0, 2.0, 1.0], [6.0, 2.0, 1.0]],
                        arcs: Vec::new(),
                        exposed: false,
                        connectors: Vec::new(),
                        overhangs: Vec::new(),
                        ams_slot: None,
                    },
                ],
            },
            PrintLayer {
                skin_command_fits: Vec::new(),
                index: 1,
                hatch_course: 1,
                z_mm: 2.0,
                lower_z_mm: 1.0,
                height_mm: 1.0,
                section_z_mm: 1.5,
                region_coverage: coverage(),
                paths: vec![DepositionPath {
                    material_domain: None,
                    kind: DepositionKind::SolidFill,
                    owner: None,
                    width: WidthProfile::Constant { width_mm: 1.0 },
                    physical_z_mm: [1.0, 2.0],
                    points_mm: vec![[2.0, 2.0, 2.0], [2.0, 6.0, 2.0]],
                    arcs: Vec::new(),
                    exposed: false,
                    connectors: Vec::new(),
                    overhangs: Vec::new(),
                    ams_slot: None,
                }],
            },
        ],
    };
    refresh_volumes(&intent, &mut plan);
    (intent, plan)
}

fn replay(program: &str) -> Result<VerificationReport, ManufacturingError> {
    let (intent, plan) = fixture();
    verify(program, &plan, &intent, &AtomicBool::new(false))
}

#[test]
fn road_connection_preserves_orthogonal_sparse_bridge_anchors_and_role() {
    let cancel = AtomicBool::new(false);
    for (policy, refined) in [
        (RectilinearAxisPolicy::AlternatingXY, false),
        (RectilinearAxisPolicy::AlternatingYX, false),
        (RectilinearAxisPolicy::AlternatingXY, true),
        (RectilinearAxisPolicy::AlternatingYX, true),
    ] {
        let (mut intent, mut plan) = fixture();
        intent.recipe.infill_fraction = 0.15;
        intent.recipe.rectilinear_axis = policy;
        // Axes follow printed layer order, so splitting a course into
        // thinner layers leaves layer 0's axis unchanged.
        let transpose = policy == RectilinearAxisPolicy::AlternatingYX;
        for layer in &mut plan.layers {
            if refined {
                layer.hatch_course = 0;
                layer.z_mm *= 0.5;
                layer.lower_z_mm *= 0.5;
                layer.height_mm *= 0.5;
                layer.section_z_mm *= 0.5;
            }
            layer.region_coverage.wall_area_mm2 = 15.0;
            layer.region_coverage.sparse_interior_area_mm2 = 1.0;
            layer.region_coverage.intentional_void_area_mm2 = 0.85;
            layer.region_coverage.process_regions = vec![ProcessRegionCoverage {
                material_domain: None,
                functional_solid_zone: None,
                area_mm2: 1.0,
                fraction: 0.15,
                contributions: Vec::new(),
            }];
        }
        let row = |kind, points: &[[f64; 2]], layer: &PrintLayer| DepositionPath {
            material_domain: None,
            kind,
            owner: Some(if kind == DepositionKind::Perimeter {
                DepositionOwner::Wall
            } else {
                DepositionOwner::Regional { region_index: 0 }
            }),
            width: WidthProfile::Constant { width_mm: 1.0 },
            physical_z_mm: [layer.lower_z_mm, layer.z_mm],
            points_mm: points
                .iter()
                .map(|point| {
                    let point = if transpose {
                        [point[1], point[0]]
                    } else {
                        *point
                    };
                    [point[0], point[1], layer.z_mm]
                })
                .collect(),
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        plan.layers[0].paths = vec![
            row(
                DepositionKind::Perimeter,
                &[[1.0, 1.0], [3.8, 1.0], [3.8, 5.0], [1.0, 5.0], [1.0, 1.0]],
                &plan.layers[0],
            ),
            row(
                DepositionKind::SparseFill,
                &[[2.0, 2.0], [2.8, 2.0]],
                &plan.layers[0],
            ),
            row(
                DepositionKind::SparseFill,
                &[[2.0, 3.8], [2.8, 3.8]],
                &plan.layers[0],
            ),
        ];
        plan.layers[1].paths = vec![row(
            DepositionKind::Bridge,
            &[[1.8, 2.9], [3.0, 2.9]],
            &plan.layers[1],
        )];
        refresh_volumes(&intent, &mut plan);
        plan.validate(&intent).unwrap();
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
        plan.validate(&intent).unwrap();
        assert!(
            plan.layers[0]
                .paths
                .iter()
                .all(|path| path.connectors.is_empty())
        );
        assert_eq!(plan.layers[1].paths[0].kind, DepositionKind::Bridge);
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
    }
}

#[test]
fn open_immutable_wall_survives_normalization_emission_and_fresh_replay() {
    let cancel = AtomicBool::new(false);
    for varying in [false, true] {
        let (intent, mut plan) = fixture();
        let wall = &mut plan.layers[0].paths[0];
        wall.points_mm.pop();
        if varying {
            wall.width = WidthProfile::PerEdge {
                widths_mm: vec![1.0, 1.005, 1.01],
            };
        }
        refresh_volumes(&intent, &mut plan);
        plan.validate(&intent).unwrap();
        let mut unowned = plan.clone();
        unowned.layers[0].paths[0].owner = None;
        assert!(
            unowned.validate(&intent).is_err(),
            "Open strokes cannot acquire wall authority from a Perimeter label"
        );
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
        let wall = plan.layers[0]
            .paths
            .iter()
            .find(|path| path.owner == Some(DepositionOwner::Wall))
            .unwrap();
        assert_eq!(wall.kind, DepositionKind::Perimeter);
        assert_ne!(
            wall.points_mm.first(),
            wall.points_mm.last(),
            "Realization must not invent a closing edge or relabel an open wall Bridge"
        );
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
        let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
        assert!(report.verified);
        assert_eq!(report.deposition_segments, 5);
        let (bytes, bounds) = sink.finish().unwrap();
        let bytes = bytes.to_vec().unwrap();
        validate_replay_display(
            &bytes,
            &packed_process_descriptor(&bytes, bounds, &intent, &plan, &report),
        )
        .unwrap();
    }
}

#[test]
fn independent_numeric_golden_measures_actual_extrusion_and_paths() {
    let report = replay(GOLDEN).unwrap();
    assert!(report.verified);
    assert_eq!(report.deposition_segments, 6);
    assert_eq!(report.travel_segments, 3);
    assert_eq!(report.filament_length_mm, 6.0);
    assert!((report.deposited_volume_mm3 - 6.0 * std::f64::consts::PI).abs() < 1e-12);
    assert_eq!(report.max_position_error_mm, 0.0);
    assert_eq!(report.max_extrusion_error_mm, 0.0);
    report.validate().unwrap();
}

#[test]
fn replay_rejects_omitted_intermediate_and_final_fixed_height_layers() {
    let (intent, plan) = fixture();
    let cancel = AtomicBool::new(false);
    let baseline = verify(GOLDEN, &plan, &intent, &cancel).unwrap();
    assert_eq!(baseline.deposition_segments, 6);
    assert_eq!(baseline.travel_segments, 3);
    for empty_index in [1, 2] {
        let mut omitted = plan.clone();
        omitted.layers.insert(
            empty_index,
            PrintLayer {
                skin_command_fits: Vec::new(),
                index: empty_index as u32,
                hatch_course: empty_index as u32,
                z_mm: (empty_index + 1) as f64,
                lower_z_mm: empty_index as f64,
                height_mm: 1.0,
                section_z_mm: empty_index as f64 + 0.5,
                region_coverage: coverage(),
                paths: vec![],
            },
        );
        for (index, layer) in omitted.layers.iter_mut().enumerate() {
            layer.index = index as u32;
            layer.hatch_course = index as u32;
            layer.z_mm = (index + 1) as f64;
            layer.lower_z_mm = index as f64;
            layer.section_z_mm = index as f64 + 0.5;
            for path in &mut layer.paths {
                path.physical_z_mm = [layer.lower_z_mm, layer.z_mm];
                for point in &mut path.points_mm {
                    point[2] = layer.z_mm;
                }
            }
        }
        refresh_volumes(&intent, &mut omitted);
        // The remaining deposited paths are realized exactly by the numeric
        // golden; absence of moves for an empty layer cannot imply coverage.
        let program = if empty_index == 1 {
            GOLDEN.replace("Z2", "Z3")
        } else {
            GOLDEN.to_owned()
        };
        assert_eq!(
            verify(&program, &omitted, &intent, &cancel)
                .unwrap_err()
                .code,
            ManufacturingErrorCode::InvalidSpecification
        );
    }
}

#[test]
fn actual_backend_program_is_independently_replayed() {
    let (mut intent, mut plan) = fixture();
    intent.recipe.layer_height_mm = 0.2;
    intent.recipe.bead_width_mm = 0.45;
    intent.recipe.filament_diameter_mm = 1.75;
    intent.recipe.print_speed_mm_s = 10.123_456_789;
    intent.recipe.travel_speed_mm_s = 20.987_654_321;
    for layer in &mut plan.layers {
        layer.z_mm = f64::from(layer.index + 1) * 0.2;
        layer.lower_z_mm = f64::from(layer.index) * 0.2;
        layer.height_mm = 0.2;
        layer.section_z_mm = (f64::from(layer.index) + 0.5) * 0.2;
        for path in &mut layer.paths {
            path.width = WidthProfile::Constant { width_mm: 0.45 };
            path.physical_z_mm = [layer.lower_z_mm, layer.z_mm];
            for point in &mut path.points_mm {
                point[0] += 0.123_456_789;
                point[2] = layer.z_mm;
            }
        }
    }
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert_eq!(report.deposition_segments, 6);
    assert_eq!(report.travel_segments, 3);
    // Independent numerical value for 24 mm of rounded 0.45 x 0.2 bead.
    // Micrometre coordinates and five-decimal E: compare to 0.01%.
    assert!((report.deposited_volume_mm3 - 1.953_982_236_861_550_5).abs() < 1.953_982 * 1e-4);
    assert!(report.max_position_error_mm > 0.0);
    assert!(report.max_position_error_mm <= 3.0_f64.sqrt() * XYZ_HALF_STEP + 1e-12);
    assert!(report.max_extrusion_error_mm <= 2.0 * E_HALF_STEP + 1e-12);
    report.validate().unwrap();
    let second_program = emit_text(&plan, &intent, &cancel).unwrap();
    assert_eq!(program, second_program);
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        serde_json::to_value(verify(&second_program, &plan, &intent, &cancel).unwrap()).unwrap()
    );
}

#[test]
fn actual_half_step_xyz_cannot_choose_the_other_lattice_neighbor() {
    let cancel = AtomicBool::new(false);
    // Exactly half a lattice step: the encoder picks one neighbour.
    for offset in [0.0005, -0.0005] {
        let (mut intent, mut plan) = fixture();
        intent.printer.build_envelope.min[0] = -10.0;
        for layer in &mut plan.layers {
            for path in &mut layer.paths {
                for point in &mut path.points_mm {
                    point[0] = (point[0] - 1.0) + offset;
                }
            }
        }
        refresh_volumes(&intent, &mut plan);
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
        let actual = if offset > 0.0 {
            "G0 X0.001 "
        } else {
            "G0 X-0.001 "
        };
        let alternate = program.replacen(actual, "G0 X0.000 ", 1);
        assert_ne!(alternate, program);
        assert_eq!(
            verify(&alternate, &plan, &intent, &cancel)
                .unwrap_err()
                .code,
            ManufacturingErrorCode::VerificationFailed,
            "the alternate physical endpoint is raw-half-step-close but not the encoded coordinate"
        );
    }
}

#[test]
fn actual_output_refuses_coordinates_without_unique_xyz6_numeric_correspondence() {
    let (mut intent, mut plan) = fixture();
    let shift = program_coordinates::MAX_XYZ6_COORDINATE_MM + 32.0;
    intent.printer.build_envelope.max[0] = shift + 100.0;
    for layer in &mut plan.layers {
        for path in &mut layer.paths {
            for point in &mut path.points_mm {
                point[0] += shift;
            }
        }
    }
    refresh_volumes(&intent, &mut plan);
    assert_eq!(
        emit_text(&plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::ProgramCoordinateConditioningFailure
    );
}

#[test]
fn actual_emitted_motion_rejects_independent_tampering() {
    let (intent, plan) = fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let first_move = program
        .lines()
        .find(|line| line.starts_with("G1 "))
        .unwrap();
    let e = first_move
        .split_ascii_whitespace()
        .find(|word| word.starts_with('E'))
        .unwrap();
    let x = first_move
        .split_ascii_whitespace()
        .find(|word| word.starts_with('X'))
        .unwrap();
    let f = first_move
        .split_ascii_whitespace()
        .find(|word| word.starts_with('F'))
        .unwrap();
    for tampered in [
        program.replacen(first_move, &first_move.replace(e, "E99999.000000"), 1),
        program.replacen(first_move, &first_move.replace(x, "X99.000"), 1),
        program.replacen(first_move, &first_move.replace(f, "F0.0"), 1),
        program.replacen(&format!("{first_move}\n"), "", 1),
        program.replacen("G90", "G91", 1),
        format!("{program}{first_move}\n"),
        format!("{program}M104 S200\n"),
    ] {
        assert_eq!(
            verify(&tampered, &plan, &intent, &cancel).unwrap_err().code,
            ManufacturingErrorCode::VerificationFailed
        );
    }
}

#[test]
fn diagonal_numeric_golden_measures_euclidean_length() {
    let (intent, mut plan) = fixture();
    plan.layers.truncate(1);
    plan.layers[0].paths = vec![DepositionPath {
        material_domain: None,
        kind: DepositionKind::Perimeter,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![
            [1.0, 1.0, 1.0],
            [4.0, 5.0, 1.0],
            [4.0, 1.0, 1.0],
            [1.0, 1.0, 1.0],
        ],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    }];
    refresh_volumes(&intent, &mut plan);
    let program = "G21\nG90\nM82\nG92 E0\nM106 S0\nG0 X1 Y1 Z1 F1200\nG1 X4 Y5 Z1 E1.25 F600\nG1 X4 Y1 Z1 E2.25 F600\nG1 X1 Y1 Z1 E3 F600\n";
    let report = verify(program, &plan, &intent, &AtomicBool::new(false)).unwrap();
    assert_eq!(report.filament_length_mm, 3.0);
    assert_eq!(report.deposition_segments, 3);
    assert_eq!(report.travel_segments, 1);
}

#[test]
fn command_mutations_cannot_hide_behind_a_preview_or_verified_flag() {
    let cases = [
        ("underextrusion", GOLDEN.replacen("E1 F600", "E0.9 F600", 1)),
        ("overextrusion", GOLDEN.replacen("E1 F600", "E1.1 F600", 1)),
        (
            "small E tampering",
            GOLDEN.replacen("E1 F600", "E1.000010 F600", 1),
        ),
        ("retraction", GOLDEN.replacen("E2 F600", "E0.5 F600", 1)),
        ("zero extrusion", GOLDEN.replacen("E2 F600", "E1 F600", 1)),
        ("coordinate", GOLDEN.replacen("G1 X5 Y1", "G1 X5.001 Y1", 1)),
        ("Z", GOLDEN.replacen("G1 X5 Y1 Z1", "G1 X5 Y1 Z1.001", 1)),
        ("feed", GOLDEN.replacen("F600", "F601", 1)),
        ("small feed tampering", GOLDEN.replacen("F600", "F600.1", 1)),
        ("travel feed", GOLDEN.replacen("F1200", "F1201", 1)),
        ("zero feed", GOLDEN.replacen("F600", "F0", 1)),
        ("negative feed", GOLDEN.replacen("F600", "F-600", 1)),
        ("speed overflow", GOLDEN.replacen("F600", "F600000", 1)),
        ("relative XYZ", GOLDEN.replacen("G90", "G91", 1)),
        ("relative E", GOLDEN.replacen("M82", "M83", 1)),
        ("inch units", GOLDEN.replacen("G21", "G20", 1)),
        ("setup order", GOLDEN.replacen("G21\nG90", "G90\nG21", 1)),
        ("missing setup", GOLDEN.replacen("M82\n", "", 1)),
        ("nonzero reset", GOLDEN.replacen("G92 E0", "G92 E1", 1)),
        ("repeat setup", GOLDEN.replacen("G92 E0", "G92 E0\nG90", 1)),
        (
            "late reset",
            GOLDEN.replacen("G1 X5 Y5", "G92 E0\nG1 X5 Y5", 1),
        ),
        (
            "extrusion during travel",
            GOLDEN.replacen("G0 X1 Y1 Z1 F1200", "G0 X1 Y1 Z1 E0 F1200", 1),
        ),
        (
            "travel replacing deposit",
            GOLDEN.replacen("G1 X5 Y1 Z1 E1 F600", "G0 X5 Y1 Z1 F600", 1),
        ),
        (
            "missing move",
            GOLDEN.replacen("G1 X5 Y5 Z1 E2 F600\n", "", 1),
        ),
        ("extra final move", format!("{GOLDEN}G0 X2 Y6 Z2 F1200\n")),
        (
            "missing last move",
            GOLDEN.replacen("G1 X2 Y6 Z2 E6 F600\n", "", 1),
        ),
        ("unsupported startup", GOLDEN.replacen("G21", "G28\nG21", 1)),
        ("unsupported heat", format!("{GOLDEN}M104 S200\n")),
        ("arc", GOLDEN.replacen("G1 X5 Y1", "G2 X5 Y1", 1)),
        (
            "duplicate axis",
            GOLDEN.replacen("G1 X5 Y1", "G1 X5 X5 Y1", 1),
        ),
        ("duplicate E", GOLDEN.replacen("E1 F600", "E1 E1 F600", 1)),
        (
            "duplicate feed",
            GOLDEN.replacen("E1 F600", "E1 F600 F600", 1),
        ),
        ("missing axis", GOLDEN.replacen("G1 X5 Y1", "G1 Y1", 1)),
        ("missing E", GOLDEN.replacen("E1 F600", "F600", 1)),
        ("missing feed", GOLDEN.replacen("E1 F600", "E1", 1)),
        ("nonfinite", GOLDEN.replacen("G1 X5 Y1", "G1 XNaN Y1", 1)),
        ("infinity", GOLDEN.replacen("E1 F600", "Einf F600", 1)),
        (
            "numeric overflow",
            GOLDEN.replacen("E1 F600", &format!("E{} F600", "9".repeat(310)), 1),
        ),
        ("exponent", GOLDEN.replacen("E1 F600", "E1e0 F600", 1)),
        (
            "unbounded precision",
            GOLDEN.replacen("G1 X5 Y1", "G1 X5.0000000 Y1", 1),
        ),
        (
            "empty fractional",
            GOLDEN.replacen("E1 F600", "E1. F600", 1),
        ),
        (
            "malformed fractional",
            GOLDEN.replacen("E1 F600", "E1.0.0 F600", 1),
        ),
        ("checksums", GOLDEN.replacen("E1 F600", "E1 F600*42", 1)),
        ("line numbers", GOLDEN.replacen("G21", "N1 G21", 1)),
        (
            "unsupported field",
            GOLDEN.replacen("E1 F600", "E1 S1 F600", 1),
        ),
        (
            "parenthesis comment",
            GOLDEN.replacen("G21", "G21 (units)", 1),
        ),
        ("control byte", GOLDEN.replacen("G21", "\u{000b}G21", 1)),
    ];
    for (label, program) in cases {
        let error = replay(&program).expect_err(label);
        assert_eq!(
            error.code,
            ManufacturingErrorCode::VerificationFailed,
            "{label}: {error}"
        );
    }
}

#[test]
fn permitted_comments_whitespace_and_numeric_forms_do_not_change_semantics() {
    let program = GOLDEN
        .replace("G21", "\tG21 ; inert units comment")
        .replace("G92 E0", "G92 E+0.00000")
        .replace("\n", "\r\n");
    let report = replay(&program).unwrap();
    assert_eq!(report.filament_length_mm, 6.0);
}

#[test]
fn replay_thresholds_do_not_expand_to_plan_approximation_budget() {
    let (intent, mut plan) = fixture();
    let cancel = AtomicBool::new(false);
    for layer in &mut plan.layers {
        for path in &mut layer.paths {
            for point in &mut path.points_mm {
                point[0] += 0.000_4;
            }
        }
    }
    let report = verify(GOLDEN, &plan, &intent, &cancel).unwrap();
    assert!((report.max_position_error_mm - 0.000_4).abs() < 1e-12);
    // The 5 um native sampling error does not authorize a 0.6 um replay error,
    // beyond the half lattice step.
    for layer in &mut plan.layers {
        for path in &mut layer.paths {
            for point in &mut path.points_mm {
                point[0] += 0.000_2;
            }
        }
    }
    assert_eq!(
        verify(GOLDEN, &plan, &intent, &cancel).unwrap_err().code,
        ManufacturingErrorCode::VerificationFailed
    );
}

#[test]
fn decoded_coordinates_must_fit_even_when_quantization_matches_expected_point() {
    let (mut intent, mut plan) = fixture();
    intent.printer.build_envelope.min[0] = 1.000_000_4;
    for layer in &mut plan.layers {
        for path in &mut layer.paths {
            for point in &mut path.points_mm {
                point[0] += 0.000_000_4;
            }
        }
    }
    assert_eq!(
        verify(GOLDEN, &plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::VerificationFailed
    );
}

#[test]
fn zero_length_after_serialization_is_not_positive_deposition() {
    let (intent, mut plan) = fixture();
    plan.layers.truncate(1);
    plan.native_geometry.certified_layer_count = 1;
    plan.layers[0].paths = vec![DepositionPath {
        material_domain: None,
        kind: DepositionKind::SolidFill,
        owner: None,
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![[2.0, 2.0, 1.0], [2.000_000_1, 2.0, 1.0]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    }];
    refresh_volumes(&intent, &mut plan);
    let program =
        "G21\nG90\nM82\nG92 E0\nM106 S0\nG0 X2 Y2 Z1 F1200\nG1 X2 Y2 Z1 E0.00000003 F600\n";
    assert_eq!(
        verify(program, &plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::VerificationFailed
    );
}

fn wall_command_fixture(path: DepositionPath) -> (ManufacturingIntent, NormalizedPrintPlan) {
    let (mut intent, mut plan) = fixture();
    // Command-arithmetic fixtures build layers down to the command lattice; the
    // declared printer resolves it so they remain admissible.
    intent.printer.motion_resolution.z_mm = 0.001;
    intent.printer.deposition_limits.min_bead_height_mm = 0.001;
    intent.recipe.layer_height_mm = path.height_mm();
    intent.recipe.bead_width_mm = 0.45;
    plan.layers.truncate(1);
    let layer = &mut plan.layers[0];
    layer.lower_z_mm = path.physical_z_mm[0];
    layer.z_mm = path.physical_z_mm[1];
    layer.height_mm = path.height_mm();
    layer.section_z_mm = (layer.lower_z_mm + layer.z_mm) * 0.5;
    layer.paths = vec![path];
    refresh_volumes(&intent, &mut plan);
    (intent, plan)
}

#[test]
fn variable_width_wall_bridge_keeps_rotated_edge_associations_and_bridge_process() {
    let (mut intent, mut plan) = wall_command_fixture(DepositionPath {
        material_domain: None,
        kind: DepositionKind::Bridge,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::PerEdge {
            widths_mm: vec![0.45, 0.46, 0.47, 0.48],
        },
        physical_z_mm: [0.0, 0.2],
        points_mm: vec![
            [1.0, 1.0, 0.2],
            [5.0, 1.0, 0.2],
            [5.0, 5.0, 0.2],
            [1.0, 5.0, 0.2],
            [1.0, 1.0, 0.2],
        ],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    intent.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [1.0, 0.0] };
    intent.recipe.process.first_layer_flow_factor = 1.1;
    intent.recipe.process.bridge_flow_factor = 0.8;
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    let path = &plan.layers[0].paths[0];
    assert_eq!(path.points_mm[0], [5.0, 1.0, 0.2]);
    assert_eq!(
        path.checked_edges()
            .unwrap()
            .map(|edge| edge.width_mm)
            .collect::<Vec<_>>(),
        vec![0.46, 0.47, 0.48, 0.45]
    );
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    let expected_volume =
        4.0 * (0.265 * 0.2 + std::f64::consts::PI * 0.1_f64.powi(2)) * 4.0 * 1.1 * 0.8;
    assert_eq!(report.deposition_segments, 4);
    // Micrometre coordinates and five-decimal E: compare to 0.01%.
    assert!((report.deposited_volume_mm3 - expected_volume).abs() < expected_volume * 1e-4);
    assert!(program.contains("M106 S255\n"));
    assert!(
        program
            .lines()
            .filter(|line| line.starts_with("G1 "))
            .all(|line| line.ends_with("F300.0"))
    );

    // Actual bytes retain their original edge-local widths, not whichever
    // width association a later in-memory consumer happens to attach.
    if let WidthProfile::PerEdge { widths_mm } = &mut plan.layers[0].paths[0].width {
        widths_mm.rotate_left(1);
    }
    refresh_volumes(&intent, &mut plan);
    assert_eq!(
        verify(&program, &plan, &intent, &cancel).unwrap_err().code,
        ManufacturingErrorCode::VerificationFailed
    );
}

#[test]
fn minimum_deposition_length_is_the_decoded_xyz6_segment_not_the_raw_edge() {
    let (intent, plan) = wall_command_fixture(DepositionPath {
        material_domain: None,
        kind: DepositionKind::Bridge,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 0.45 },
        physical_z_mm: [0.0, 0.2],
        points_mm: vec![[1.0, 1.0, 0.2], [1.011_499_9, 1.016_499_9, 0.2]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    let length = distance(
        plan.layers[0].paths[0].points_mm[0],
        plan.layers[0].paths[0].points_mm[1],
    );
    assert!(length > program_coordinates::MIN_DEPOSITION_COMMAND_MM);
    assert!(
        distance([1.0, 1.0, 0.2], [1.011, 1.016, 0.2])
            < program_coordinates::MIN_DEPOSITION_COMMAND_MM
    );
    let e = length * (0.25 * 0.2 + std::f64::consts::PI * 0.1_f64.powi(2)) / std::f64::consts::PI;
    let program = format!(
        "G21\nG90\nM82\nG92 E0\nM106 S255\nG0 X1 Y1 Z0.2 F1200\nG1 X1.011 Y1.016 Z0.2 E{e:.6} F300\n"
    );
    assert_eq!(
        verify(&program, &plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::VerificationFailed
    );
}

#[test]
fn decoded_width_cannot_borrow_the_nominal_width_association() {
    let (intent, plan) = wall_command_fixture(DepositionPath {
        material_domain: None,
        kind: DepositionKind::Bridge,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 0.45 },
        physical_z_mm: [0.0, 0.2],
        points_mm: vec![[1.0, 1.0, 0.2], [1.3, 1.0, 0.2]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    // The nominal 0.45 mm stroke needs E0.007770; E0.008160 inverts to about
    // 0.47 mm, far beyond what E rounding could represent.
    let program =
        "G21\nG90\nM82\nG92 E0\nM106 S255\nG0 X1 Y1 Z0.2 F1200\nG1 X1.3 Y1 Z0.2 E0.008160 F300\n";
    let error = verify(program, &plan, &intent, &AtomicBool::new(false)).unwrap_err();
    assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);
}

#[test]
fn wall_gradient_checks_widths_across_the_closed_seam() {
    let cancel = AtomicBool::new(false);
    // A width the E words can represent is never a gradient violation, so
    // the check is on widths that really jump. On 0.3 mm edges E rounding
    // leaves under 1 um of width ambiguity.
    let (intent, plan) = wall_command_fixture(DepositionPath {
        material_domain: None,
        kind: DepositionKind::Bridge,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::PerEdge {
            widths_mm: vec![0.45, 0.485, 0.52],
        },
        physical_z_mm: [0.0, 0.2],
        points_mm: vec![
            [1.0, 1.0, 0.2],
            [1.3, 1.0, 0.2],
            [1.15, 1.259_808, 0.2],
            [1.0, 1.0, 0.2],
        ],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    // Both stored interior transitions are below 0.20/mm; only last→first
    // violates it. Emission matching the same bad plan is not independent proof.
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert_eq!(
        verify(&program, &plan, &intent, &cancel).unwrap_err().code,
        ManufacturingErrorCode::VerificationFailed
    );
}

#[test]
fn printer_limits_and_explicit_flow_multiplier_are_authoritative() {
    let (mut intent, plan) = fixture();
    intent.recipe.flow_multiplier = 2.0;
    assert_eq!(
        verify(GOLDEN, &plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::VerificationFailed
    );
    intent.recipe.flow_multiplier = 1.0;
    intent.printer.max_volumetric_flow_mm3_s = 7.86;
    assert!(verify(GOLDEN, &plan, &intent, &AtomicBool::new(false)).is_ok());
    // Below the golden's flow, the declared rule slows deposition, so the
    // unslowed golden feed is refused by replay.
    intent.printer.max_volumetric_flow_mm3_s = 7.0;
    assert_eq!(
        verify(GOLDEN, &plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::VerificationFailed
    );
    intent.printer.max_volumetric_flow_mm3_s = 100.0;
    // Travel (20 mm/s) is bounded by the travel limit, deposition (10 mm/s)
    // by the separate print limit.
    intent.printer.max_travel_feed_mm_s = 19.0;
    assert_eq!(
        verify(GOLDEN, &plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::InvalidSpecification
    );
    intent.printer.max_travel_feed_mm_s = 100.0;
    intent.printer.max_print_feed_mm_s = 15.0;
    assert!(verify(GOLDEN, &plan, &intent, &AtomicBool::new(false)).is_ok());
    intent.printer.max_print_feed_mm_s = 9.0;
    assert_eq!(
        verify(GOLDEN, &plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::InvalidSpecification
    );
}

#[test]
fn cancellation_and_parser_resources_are_bounded() {
    let (intent, plan) = fixture();
    assert_eq!(
        verify(GOLDEN, &plan, &intent, &AtomicBool::new(true))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::Cancelled
    );
    let long_line = format!(";{}", "x".repeat(MAX_LINE_BYTES));
    assert_eq!(
        verify(&long_line, &plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::ResourceLimit
    );
    let oversized = ";".repeat(MAX_MANUFACTURING_PROGRAM_BYTES as usize + 1);
    assert_eq!(
        verify(&oversized, &plan, &intent, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::ResourceLimit
    );
}

#[test]
fn packed_sink_retains_all_motion_beyond_the_retired_preview_ceiling() {
    let (intent, mut plan) = fixture();
    plan.layers.truncate(1);
    plan.layers[0].paths = vec![
        spiling_contracts::manufacturing::DepositionPath {
            material_domain: None,
            kind: spiling_contracts::manufacturing::DepositionKind::SolidFill,
            owner: None,
            width: WidthProfile::Constant { width_mm: 1.0 },
            physical_z_mm: [0.0, 1.0],
            points_mm: vec![[1.0, 1.0, 1.0], [5.0, 1.0, 1.0]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        330_000
    ];
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    assert_eq!(report.deposition_segments, 330_000);
    assert_eq!(report.travel_segments, 330_000);
    let (bytes, bounds) = sink.finish().unwrap();
    assert!(bytes.len() > 32 * 1024 * 1024);
    let bytes = bytes.to_vec().unwrap();
    let descriptor = packed_process_descriptor(&bytes, bounds, &intent, &plan, &report);
    validate_replay_display(&bytes, &descriptor).unwrap();
    assert_eq!(
        bytes.len(),
        REPLAY_HEADER_BYTES + REPLAY_RECORD_BYTES * 660_000
    );
    assert_eq!(bounds.min, [1.0, 1.0, 1.0]);
    assert_eq!(bounds.max, [5.0, 1.0, 1.0]);
}

#[test]
fn hop_expansion_over_one_hundred_thousand_travels_keeps_exact_replay() {
    let (mut intent, mut plan) = fixture();
    intent.recipe.process.retraction = RetractionPolicy::Enabled {
        distance_mm: 0.5,
        speed_mm_s: 10.0,
        minimum_travel_mm: 1.0,
        z_hop_mm: 1.0,
        wipe_distance_mm: 0.0,
        z_hop_style: ZHopStyle::Vertical,
    };
    plan.layers.truncate(1);
    plan.layers[0].paths = vec![
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::SolidFill,
            owner: None,
            width: WidthProfile::Constant { width_mm: 1.0 },
            physical_z_mm: [0.0, 1.0],
            points_mm: vec![[1.0, 1.0, 1.0], [5.0, 1.0, 1.0]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        40_000
    ];
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report_only = verify(&program, &plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    assert_eq!(report, report_only);
    assert_eq!(report.deposition_segments, 40_000);
    assert_eq!(report.travel_segments, 119_998);
    assert_eq!(report.retraction_count, 39_999);
    report.validate().unwrap();
    let (bytes, bounds) = sink.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    assert_eq!(
        bytes.len(),
        REPLAY_HEADER_BYTES + REPLAY_RECORD_BYTES * 239_996
    );
    validate_replay_display(
        &bytes,
        &packed_process_descriptor(&bytes, bounds, &intent, &plan, &report),
    )
    .unwrap();
}

#[test]
fn worst_case_hop_estimate_does_not_refuse_a_small_actual_stream() {
    let (mut intent, mut plan) = fixture();
    intent.recipe.process.retraction = RetractionPolicy::Enabled {
        distance_mm: 0.5,
        speed_mm_s: 10.0,
        // Actual entries are four millimetres, so no retraction is needed.
        minimum_travel_mm: 10.0,
        z_hop_mm: 1.0,
        wipe_distance_mm: 0.0,
        z_hop_style: ZHopStyle::Vertical,
    };
    plan.layers.truncate(1);
    plan.layers[0].paths = vec![
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::SolidFill,
            owner: None,
            width: WidthProfile::Constant { width_mm: 1.0 },
            physical_z_mm: [0.0, 1.0],
            points_mm: vec![[1.0, 1.0, 1.0], [5.0, 1.0, 1.0]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        };
        100_000
    ];
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    assert_eq!(report.travel_segments, 100_000);
    assert_eq!(report.retraction_count, 0);
    let (bytes, bounds) = sink.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    validate_replay_display(
        &bytes,
        &packed_process_descriptor(&bytes, bounds, &intent, &plan, &report),
    )
    .unwrap();
}

pub(super) fn complete_fixture() -> (ManufacturingIntent, NormalizedPrintPlan) {
    let (mut intent, mut plan) = fixture();
    intent.printer.capabilities.output_dialect = OutputDialect::Marlin2SingleExtruderGcodeV1;
    intent.printer.workflow = JobWorkflow::CompleteMarlin {
        job: SingleExtruderJob {
            machine_id: "unqualified-software-test-machine".into(),
            firmware_version: "2.1.2.5".into(),
            homing_contract: HomingCoordinateContract::MarlinNativeCartesian,
            home_position_mm: [0.0; 3],
            nozzle_temperature_c: 200.0,
            bed_temperature_c: 60.0,
            minimum_extrusion_temperature_c: 170.0,
            maximum_nozzle_temperature_c: 250.0,
            maximum_bed_temperature_c: 100.0,
            prime_start_mm: [10.0, 10.0, 1.0],
            prime_end_mm: [20.0, 10.0, 1.0],
            prime_filament_length_mm: 1.0,
            prime_speed_mm_s: 5.0,
            park_xy_mm: [0.0, 0.0],
            park_clearance_mm: 10.0,
            lifecycle: FirmwareLifecycle::software_reference(),
            first_layer_nozzle_temperature_c: 200.0,
            first_layer_bed_temperature_c: 60.0,
            timing_model: None,
            delivery: None,
        },
    };
    crate::realization::canonicalize(&mut plan, &intent, &AtomicBool::new(false)).unwrap();
    (intent, plan)
}

/// Role speeds, the flow ceiling and the minimum layer time slow deposition;
/// the verifier recomputes the declared rule and refuses any other feed or fan.
#[test]
fn role_speeds_flow_ceiling_and_cooling_slowdown_replay_independently() {
    let (mut intent, plan) = complete_fixture();
    intent.recipe.role_speeds = Some(RoleSpeeds {
        first_layer_mm_s: 20.0,
        first_layer_infill_mm_s: 30.0,
        outer_wall_mm_s: 40.0,
        inner_wall_mm_s: 45.0,
        sparse_infill_mm_s: 50.0,
        solid_infill_mm_s: 45.0,
        top_skin_mm_s: 35.0,
        support_mm_s: 40.0,
        bridge_mm_s: 25.0,
    });
    intent.printer.max_volumetric_flow_mm3_s = 2.0;
    intent.recipe.process.minimum_layer_time_s = 60.0;
    intent.recipe.process.minimum_print_speed_mm_s = 0.5;
    intent.recipe.process.fan_short_layer_time_s = 120.0;
    intent.recipe.process.fan_short_layer_pwm = 200;
    intent.validate().unwrap();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert!(report.flow_limited_segments > 0, "{report:?}");
    assert!(report.cooling_slowed_layers > 0 && report.minimum_cooling_scale < 1.0);
    assert!(
        report
            .limitations
            .iter()
            .any(|l| l.starts_with("Speeds lowered"))
    );
    // Later layers are short: maximum fan, never the ordinary one.
    assert!(program.contains("M106 S200"), "{program}");
    // Every deposition is within the 2 mm3/s ceiling at its decoded feed.
    let line = program
        .lines()
        .filter(|l| l.starts_with("G1 X"))
        .nth(4)
        .unwrap()
        .to_string();
    let feed = line.split_ascii_whitespace().last().unwrap().to_string();
    let value: f64 = feed[1..].parse().unwrap();
    for wrong in [value * 1.01, value * 0.99] {
        let mutated = program.replacen(&line, &line.replacen(&feed, &format!("F{wrong:.1}"), 1), 1);
        assert!(
            verify(&mutated, &plan, &intent, &cancel).is_err(),
            "{wrong}"
        );
    }
    assert!(
        verify(
            &program.replacen("M106 S200", "M106 S128", 1),
            &plan,
            &intent,
            &cancel
        )
        .is_err()
    );
    // Without the slowdown the same plan replays at the unslowed rule.
    let mut fast = intent.clone();
    fast.recipe.process.minimum_layer_time_s = 0.0;
    let unslowed = emit_text(&plan, &fast, &cancel).unwrap();
    assert_ne!(unslowed, program);
    let report = verify(&unslowed, &plan, &fast, &cancel).unwrap();
    assert_eq!(report.cooling_slowed_layers, 0);
    assert_eq!(report.minimum_cooling_scale, 1.0);
    assert!(verify(&program, &plan, &fast, &cancel).is_err());
}

/// Only top skin with nothing above it takes the top-skin speed; covered top
/// skin is internal solid. The verifier recomputes the rule from the plan's
/// declared exposure and refuses the other speed.
#[test]
fn exposed_top_skin_takes_top_speed_and_covered_top_skin_solid_speed() {
    let (mut intent, mut plan) = complete_fixture();
    intent.printer.max_volumetric_flow_mm3_s = 1000.0;
    intent.printer.max_print_feed_mm_s = intent.printer.max_print_feed_mm_s.max(100.0);
    intent.recipe.print_speed_mm_s = 100.0;
    intent.recipe.process.minimum_layer_time_s = 0.0;
    intent.recipe.process.fan_short_layer_time_s = 0.0;
    intent.recipe.top_skin_axis = intent.recipe.rectilinear_axis;
    intent.recipe.role_speeds = Some(RoleSpeeds {
        first_layer_mm_s: 20.0,
        first_layer_infill_mm_s: 30.0,
        outer_wall_mm_s: 40.0,
        inner_wall_mm_s: 45.0,
        sparse_infill_mm_s: 50.0,
        solid_infill_mm_s: 60.0,
        top_skin_mm_s: 25.0,
        support_mm_s: 40.0,
        bridge_mm_s: 25.0,
    });
    intent.validate().unwrap();
    let top = &mut plan.layers[1].paths[0];
    top.kind = DepositionKind::TopSkin;
    top.owner = Some(DepositionOwner::MandatorySkin {
        skin: ProcessSkinKind::TopSkin,
    });
    refresh_volumes(&intent, &mut plan);
    plan.validate(&intent).unwrap();
    let cancel = AtomicBool::new(false);
    let covered = emit_text(&plan, &intent, &cancel).unwrap();
    verify(&covered, &plan, &intent, &cancel).unwrap();
    let mut surface = plan.clone();
    surface.layers[1].paths[0].exposed = true;
    surface.validate(&intent).unwrap();
    let exposed = emit_text(&surface, &intent, &cancel).unwrap();
    verify(&exposed, &surface, &intent, &cancel).unwrap();
    assert!(covered.contains(" F3600.0\n"), "{covered}");
    assert!(exposed.contains(" F1500.0\n"), "{exposed}");
    assert!(verify(&covered, &surface, &intent, &cancel).is_err());
    assert!(verify(&exposed, &plan, &intent, &cancel).is_err());
    // Exposure is a wall or mandatory top-skin declaration only.
    let mut solid = plan.clone();
    solid.layers[0].paths[1].exposed = true;
    assert!(solid.validate(&intent).is_err());
}

#[test]
fn first_layer_targets_then_later_targets_and_unheated_beds() {
    let (mut intent, plan) = complete_fixture();
    if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
        job.first_layer_nozzle_temperature_c = 215.0;
        job.first_layer_bed_temperature_c = 65.0;
    }
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    verify(&program, &plan, &intent, &cancel).unwrap();
    assert!(program.contains("M140 S65\n") && program.contains("M109 R215\n"));
    assert!(program.contains("\nM104 S200\nM140 S60\n"), "{program}");
    for (from, to) in [
        ("\nM104 S200\nM140 S60\n", "\nM140 S60\n"),
        ("\nM104 S200\nM140 S60\n", "\nM104 S200\n"),
        ("\nM104 S200\nM140 S60\n", "\nM104 S205\nM140 S60\n"),
        ("M109 R215", "M109 R200"),
    ] {
        let mutated = program.replacen(from, to, 1);
        assert_ne!(mutated, program, "{from}");
        assert!(verify(&mutated, &plan, &intent, &cancel).is_err(), "{from}");
    }
    // A machine without a heated bed: off bed, no bed steps, still verified.
    let (mut unheated, _) = complete_fixture();
    if let JobWorkflow::CompleteMarlin { job } = &mut unheated.printer.workflow {
        job.maximum_bed_temperature_c = 0.0;
        job.bed_temperature_c = 0.0;
        job.first_layer_bed_temperature_c = 0.0;
        job.lifecycle
            .start
            .retain(|s| !matches!(s, LifecycleStep::BedTarget | LifecycleStep::BedWait));
        job.lifecycle
            .end
            .retain(|s| !matches!(s, LifecycleStep::BedOff));
    }
    unheated.validate().unwrap();
    let program = emit_text(&plan, &unheated, &cancel).unwrap();
    verify(&program, &plan, &unheated, &cancel).unwrap();
    assert!(
        !program.contains("M140") && !program.contains("M190"),
        "{program}"
    );
    let mut waits = unheated.clone();
    if let JobWorkflow::CompleteMarlin { job } = &mut waits.printer.workflow {
        job.lifecycle.start.insert(0, LifecycleStep::BedWait);
    }
    assert!(waits.validate().is_err(), "an off bed has no bed wait");
    let mut heated = unheated;
    if let JobWorkflow::CompleteMarlin { job } = &mut heated.printer.workflow {
        job.bed_temperature_c = 60.0;
    }
    assert!(
        heated.validate().is_err(),
        "no bed target without a heated bed"
    );
}

#[test]
fn print_time_estimate_follows_the_declared_motion_model() {
    let (mut intent, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let report = verify(
        &emit_text(&plan, &intent, &cancel).unwrap(),
        &plan,
        &intent,
        &cancel,
    )
    .unwrap();
    assert_eq!(report.estimated_seconds, None, "no model, no estimate");
    let mut seconds = Vec::new();
    for acceleration in [500.0, 5000.0] {
        if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
            job.timing_model = Some(PrintTimeModel {
                acceleration_mm_s2: acceleration,
                junction_deviation_mm: 0.013,
            });
        }
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        let report = verify(&program, &plan, &intent, &cancel).unwrap();
        seconds.push(report.estimated_seconds.unwrap());
    }
    assert!(seconds[0] > seconds[1] && seconds[1] > 0.0, "{seconds:?}");
}

#[test]
fn complete_job_accounts_priming_separately_and_streams_lifecycle() {
    let (intent, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    assert_eq!(report.filament_length_mm, 6.0);
    assert_eq!(report.priming_filament_length_mm, 1.0);
    assert_eq!(report.lifecycle_motion_count, 4);
    let (bytes, bounds) = sink.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    assert_eq!(bytes.len(), REPLAY_HEADER_BYTES + REPLAY_RECORD_BYTES * 13);
    // The park lifts 10 mm above the highest emitted Z (2 mm), not to a fixed height.
    assert_eq!(bounds.max, [20.0, 10.0, 12.0]);
    assert_eq!(&bytes[28..32], &4u32.to_le_bytes());
    assert_eq!(bytes[96 + REPLAY_KIND_OFFSET], 6);
    assert_eq!(bytes[96 + REPLAY_RECORD_BYTES + REPLAY_KIND_OFFSET], 7);
    report.validate().unwrap();
    let hash = spiling_contracts::geometry::SourceHash::from_bytes(&bytes);
    let mut descriptor = ReplayDisplayDescriptor {
        pages: vec![],
        info: ReplayDisplayInfo {
            schema_version: REPLAY_SCHEMA_VERSION,
            bundle_hash: spiling_contracts::geometry::SourceHash::from_bytes(b"test bundle"),
            verifier_version: "test".into(),
            frame: intent.printer.coordinate_frame,
            event_count: 13,
            deposition_count: 6,
            travel_count: 3,
            lifecycle_count: 4,
            process_count: 0,
            tool_epoch_count: 0,
            waste_count: 0,
            layer_count: 2,
            bounds_mm: bounds,
        },
        resource: spiling_contracts::ArtifactView {
            name: format!("artifacts/{}", hash.as_str()),
            sha256: hash.as_str().into(),
            size_bytes: bytes.len().to_string(),
            media_type: REPLAY_MEDIA_TYPE.into(),
        },
    };
    descriptor.pages = index_replay(std::io::Cursor::new(&bytes), &descriptor.info).unwrap();
    validate_replay_display(&bytes, &descriptor).unwrap();
    for offset in [
        96 + REPLAY_LAYER_OFFSET,
        96 + REPLAY_KIND_OFFSET,
        96 + REPLAY_RECORD_BYTES + REPLAY_KIND_OFFSET,
        96 + 11 * REPLAY_RECORD_BYTES + 8,
    ] {
        let mut corrupt = bytes.clone();
        corrupt[offset] ^= 1;
        let mut rebound = descriptor.clone();
        let hash = spiling_contracts::geometry::SourceHash::from_bytes(&corrupt);
        rebound.resource.name = format!("artifacts/{}", hash.as_str());
        rebound.resource.sha256 = hash.as_str().into();
        assert!(validate_replay_display(&corrupt, &rebound).is_err());
    }
}

#[test]
fn complete_job_rejects_lifecycle_modal_thermal_barrier_and_extrusion_mutations() {
    let (intent, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    for (from, to) in [
        ("M200 D0", "M200 D1.75"),
        ("M220 S100", "M220 S90"),
        ("M221 S100", "M221 S110"),
        ("G28\n", ""),
        ("G28\n", "G28\nM420 S1\n"),
        ("M190 R60", "M190 S60"),
        ("M109 R200", "M109 R190"),
        ("M109 R200\n", ""),
        ("M104 S150\n", ""),
        ("M400\n", ""),
        ("M104 S0", "M104 S200"),
        ("M84 X Y E\n", ""),
        ("M83\n", "M82\n"),
        ("M83\n", ""),
        ("G90\n", "G91\n"),
        ("E1.000000", "E2.000000"),
        ("G28", "START_PRINT"),
        ("M107", "M106 S255"),
    ] {
        let mutated = program.replacen(from, to, 1);
        assert_ne!(mutated, program, "{from}");
        assert!(
            verify(&mutated, &plan, &intent, &cancel).is_err(),
            "{from} -> {to}"
        );
    }
    assert!(verify(&(program + "G0 X0 Y0 Z0 F1200\n"), &plan, &intent, &cancel).is_err());
}

#[test]
fn complete_jobs_command_exact_relative_extrusion() {
    let (intent, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(program.contains("\nG21\nG90\nM83\nG92 E0\n"), "{program}");
    // Every E word is a small per-move delta; their exact E lattice sum is the
    // replayed absolute filament, so no 32-bit absolute E ever accumulates.
    let mut units = 0i64;
    let mut largest = 0i64;
    for line in program.lines() {
        if line.starts_with("G92 E0") {
            units = 0;
            continue;
        }
        if !line.starts_with('G') {
            continue;
        }
        let Some(word) = line.split_ascii_whitespace().find(|w| w.starts_with('E')) else {
            continue;
        };
        let (whole, fraction) = word[1..].split_once('.').unwrap();
        assert_eq!(
            fraction.len(),
            program_coordinates::PROGRAM_E_DECIMALS,
            "{line}"
        );
        let negative = whole.starts_with('-');
        let magnitude = whole.trim_start_matches('-').parse::<i64>().unwrap()
            * program_coordinates::PROGRAM_E_TICKS as i64
            + fraction.parse::<i64>().unwrap();
        let delta = if negative { -magnitude } else { magnitude };
        largest = largest.max(delta.abs());
        units += delta;
    }
    assert!(
        largest < 100 * program_coordinates::PROGRAM_E_TICKS as i64,
        "largest delta {largest}"
    );
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    let total = units as f64 / program_coordinates::PROGRAM_E_SCALE;
    assert!(
        (total - report.filament_length_mm - report.priming_filament_length_mm).abs() < 1e-6,
        "{total} vs {} + {}",
        report.filament_length_mm,
        report.priming_filament_length_mm
    );
    // One E8 step on any delta breaks the exact replayed position.
    let line = program
        .lines()
        .filter(|l| l.starts_with("G1 X"))
        .nth(3)
        .unwrap()
        .to_string();
    let word = line
        .split_ascii_whitespace()
        .find(|w| w.starts_with('E'))
        .unwrap();
    let last = word.as_bytes()[word.len() - 1];
    let bumped = format!(
        "{}{}",
        &word[..word.len() - 1],
        if last == b'9' {
            '8'
        } else {
            (last + 1) as char
        }
    );
    let mutated = program.replacen(&line, &line.replacen(word, &bumped, 1), 1);
    assert!(verify(&mutated, &plan, &intent, &cancel).is_err());
}

#[test]
fn complete_job_rejects_unsafe_or_incompatible_specifications() {
    let (intent, plan) = complete_fixture();
    for mutation in 0..5 {
        let mut bad = intent.clone();
        if let JobWorkflow::CompleteMarlin { job } = &mut bad.printer.workflow {
            match mutation {
                0 => job.prime_end_mm[0] = 101.0,
                1 => job.park_xy_mm[0] = 500.0,
                2 => job.nozzle_temperature_c = 100.0,
                3 => job.prime_filament_length_mm = 101.0,
                _ => job.firmware_version = String::new(),
            }
        }
        assert!(emit_text(&plan, &bad, &AtomicBool::new(false)).is_err());
    }
    let mut bad = intent;
    bad.printer.capabilities.output_dialect = OutputDialect::CartesianAbsoluteGcodeV1;
    assert!(bad.validate().is_err());
}

#[test]
fn region_nominal_measurement_mutation_is_not_trusted() {
    let (intent, mut plan) = fixture();
    plan.layers[0].region_coverage.nominal_deposition_volume_mm3 += 1.0;
    assert!(verify(GOLDEN, &plan, &intent, &AtomicBool::new(false)).is_err());
}

#[test]
fn complete_job_requires_integral_celsius_and_declared_temperature_units() {
    let (intent, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    // M149 needs a non-default Marlin build option: only a declared step emits it.
    assert!(!program.contains("M149"));
    assert!(
        verify(
            &program.replacen("G28\n", "M149 C\nG28\n", 1),
            &plan,
            &intent,
            &cancel
        )
        .is_err()
    );
    let mut celsius = intent.clone();
    if let JobWorkflow::CompleteMarlin { job } = &mut celsius.printer.workflow {
        job.lifecycle.start.insert(0, LifecycleStep::CelsiusUnits);
    }
    let declared = emit_text(&plan, &celsius, &cancel).unwrap();
    assert!(declared.contains("\nM149 C\n"));
    verify(&declared, &plan, &celsius, &cancel).unwrap();
    for replacement in ["", "M149 F\n", "M149\n", "M149 C1\n"] {
        let mutated = declared.replacen("M149 C\n", replacement, 1);
        assert!(
            verify(&mutated, &plan, &celsius, &cancel).is_err(),
            "{replacement:?}"
        );
    }
    for temperature in [-0.1, 0.5, 169.999999, 200.25, 249.999999, 250.000001] {
        let mut bad = intent.clone();
        if let JobWorkflow::CompleteMarlin { job } = &mut bad.printer.workflow {
            job.nozzle_temperature_c = temperature;
        }
        assert!(bad.validate().is_err(), "{temperature}");
        assert!(emit_text(&plan, &bad, &cancel).is_err());
    }
    for temperature in [170.0, 250.0] {
        let mut boundary = intent.clone();
        if let JobWorkflow::CompleteMarlin { job } = &mut boundary.printer.workflow {
            job.nozzle_temperature_c = temperature;
        }
        let program = emit_text(&plan, &boundary, &cancel).unwrap();
        verify(&program, &plan, &boundary, &cancel).unwrap();
    }
    let mut bad = intent;
    if let JobWorkflow::CompleteMarlin { job } = &mut bad.printer.workflow {
        job.bed_temperature_c = 60.5;
    }
    assert!(bad.validate().is_err());
}

#[test]
fn priming_excludes_whole_object_xy_even_above_object_and_across_gaps() {
    let (intent, plan) = complete_fixture();
    for (start, end) in [
        ([0.0, 3.0, 1.0], [8.0, 3.0, 1.0]),
        ([3.0, 3.0, 1.0], [4.0, 3.0, 1.0]),
        ([0.0, 3.0, 9.0], [8.0, 3.0, 9.0]),
        ([0.0, 0.5, 1.0], [8.0, 0.5, 1.0]),
    ] {
        let mut bad = intent.clone();
        if let JobWorkflow::CompleteMarlin { job } = &mut bad.printer.workflow {
            job.prime_start_mm = start;
            job.prime_end_mm = end;
        }
        assert!(bad.validate().is_ok()); // Individually bounded lifecycle data.
        assert!(plan.validate(&bad).is_err()); // Captured object ownership matters.
        assert!(emit_text(&plan, &bad, &AtomicBool::new(false)).is_err());
    }
}

#[test]
fn priming_exclusion_accounts_for_emitted_rounding_at_boundary() {
    let (intent, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    for (y, admissible) in [(0.498, true), (0.4988, false), (0.5, false)] {
        let mut candidate = intent.clone();
        if let JobWorkflow::CompleteMarlin { job } = &mut candidate.printer.workflow {
            job.prime_start_mm = [0.0, y, 1.0];
            job.prime_end_mm = [8.0, y, 1.0];
        }
        assert_eq!(plan.validate(&candidate).is_ok(), admissible, "{y}");
        if admissible {
            let mut plan = plan.clone();
            crate::realization::canonicalize(&mut plan, &candidate, &cancel).unwrap();
            let program = emit_text(&plan, &candidate, &cancel).unwrap();
            verify(&program, &plan, &candidate, &cancel).unwrap();
            let mutated = program.replace("Y0.498", "Y0.500");
            assert!(verify(&mutated, &plan, &candidate, &cancel).is_err());
        }
    }
}

fn process_fixture() -> (ManufacturingIntent, NormalizedPrintPlan) {
    let (mut intent, mut plan) = fixture();
    intent.printer.capabilities.generated_supports = true;
    intent.recipe.supports = SupportPolicy::Breakaway {
        density: 0.5,
        xy_clearance_mm: 0.5,
        z_gap_mm: 0.25,
        interface_thickness_mm: 0.5,
        build_plate_only: false,
        overhang_threshold_deg: 45.0,
    };
    intent.recipe.process = ProcessPolicy {
        first_layer_speed_factor: 0.5,
        first_layer_flow_factor: 1.2,
        fan_first_layers: 0,
        fan_after_first_layers: 120,
        fan_ramp_layers: 0,
        avoid_crossing_walls: false,
        bridge_speed_factor: 0.4,
        bridge_flow_factor: 0.8,
        bridge_fan_pwm: 220,
        max_bridge_span_mm: 5.0,
        retraction: RetractionPolicy::Enabled {
            distance_mm: 0.4,
            speed_mm_s: 15.0,
            minimum_travel_mm: 1.0,
            z_hop_mm: 0.25,
            wipe_distance_mm: 0.0,
            z_hop_style: ZHopStyle::Vertical,
        },
        minimum_layer_time_s: 0.0,
        minimum_print_speed_mm_s: 10.0,
        fan_short_layer_time_s: 0.0,
        fan_short_layer_pwm: 255,
    };
    plan.layers[0].paths = vec![
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::SolidFill,
            owner: None,
            width: WidthProfile::Constant { width_mm: 1.0 },
            physical_z_mm: [0.0, 1.0],
            points_mm: vec![[9.0, 1.0, 1.0], [11.0, 1.0, 1.0]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        },
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::SupportInterface,
            owner: None,
            width: WidthProfile::Constant { width_mm: 1.0 },
            physical_z_mm: [0.0, 1.0],
            points_mm: vec![[5.0, 1.0, 1.0], [7.0, 1.0, 1.0]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        },
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::Support,
            owner: None,
            width: WidthProfile::Constant { width_mm: 1.0 },
            physical_z_mm: [0.0, 1.0],
            points_mm: vec![[1.0, 1.0, 1.0], [3.0, 1.0, 1.0]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        },
    ];
    plan.layers[0].region_coverage.support_area_mm2 = 4.0;
    plan.layers[1].height_mm = 0.5;
    plan.layers[1].z_mm = 1.5;
    plan.layers[1].section_z_mm = 1.25;
    plan.layers[1].paths = vec![DepositionPath {
        material_domain: None,
        kind: DepositionKind::Bridge,
        owner: None,
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [1.0, 1.5],
        points_mm: vec![[11.0, 1.0, 1.5], [15.0, 1.0, 1.5]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    }];
    refresh_volumes(&intent, &mut plan);
    crate::realization::canonicalize(&mut plan, &intent, &AtomicBool::new(false)).unwrap();
    (intent, plan)
}

// Written independently: support is 4*1.2*pi/4; object is 2*1.2*pi/4
// plus the half-height bridge 4*0.8*(0.25+pi/16). Recovery adds no material.
const PROCESS_GOLDEN: &str = "\
G21
G90
M82
G92 E0
M106 S0
G0 X1 Y1 Z1 F1200
G1 X3 Y1 Z1 E0.6 F300
G1 E0.2 F900
G0 X3 Y1 Z1.25 F1200
G0 X5 Y1 Z1.25 F1200
G0 X5 Y1 Z1 F1200
G1 E0.6 F900
G1 X7 Y1 Z1 E1.2 F300
G1 E0.8 F900
G0 X7 Y1 Z1.25 F1200
G0 X9 Y1 Z1.25 F1200
G0 X9 Y1 Z1 F1200
G1 E1.2 F900
G1 X11 Y1 Z1 E1.8 F300
M106 S220
G0 X11 Y1 Z1.5 F1200
G1 X15 Y1 Z1.5 E2.254648 F240
";

fn packed_process_descriptor(
    bytes: &[u8],
    bounds: AabbMm,
    intent: &ManufacturingIntent,
    plan: &NormalizedPrintPlan,
    report: &VerificationReport,
) -> ReplayDisplayDescriptor {
    let epochs = report.routing.as_ref().map_or(0, |r| r.selection_count);
    let waste = report.routing.as_ref().map_or(0, |r| {
        r.tools.iter().map(|t| t.waste_deposition_segments).sum()
    });
    let process = report.retraction_count * 2 - if epochs > 0 { 2 } else { 0 };
    let hash = spiling_contracts::geometry::SourceHash::from_bytes(bytes);
    let mut descriptor = ReplayDisplayDescriptor {
        pages: vec![],
        info: ReplayDisplayInfo {
            schema_version: REPLAY_SCHEMA_VERSION,
            bundle_hash: spiling_contracts::geometry::SourceHash::from_bytes(
                b"standalone software fixture",
            ),
            verifier_version: crate::VERIFIER_VERSION.into(),
            frame: intent.printer.coordinate_frame,
            event_count: report.deposition_segments
                + report.support_deposition_segments
                + report.travel_segments
                + process
                + epochs
                + waste
                + report.lifecycle_motion_count,
            deposition_count: report.deposition_segments
                + report.support_deposition_segments
                + waste,
            travel_count: report.travel_segments,
            lifecycle_count: report.lifecycle_motion_count,
            process_count: process,
            tool_epoch_count: epochs,
            waste_count: waste,
            layer_count: plan.layers.len() as u32,
            bounds_mm: bounds,
        },
        resource: spiling_contracts::ArtifactView {
            name: format!("artifacts/{}", hash.as_str()),
            sha256: hash.as_str().into(),
            size_bytes: bytes.len().to_string(),
            media_type: REPLAY_MEDIA_TYPE.into(),
        },
    };
    descriptor.pages = index_replay(std::io::Cursor::new(bytes), &descriptor.info).unwrap();
    descriptor
}

#[test]
fn independent_process_golden_separates_support_object_and_stationary_recovery() {
    let (intent, plan) = process_fixture();
    let cancel = AtomicBool::new(false);
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(PROCESS_GOLDEN, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    assert_eq!(report.support_deposition_segments, 2);
    assert_eq!(report.deposition_segments, 2);
    assert_eq!(report.travel_segments, 8);
    assert_eq!(report.retraction_count, 2);
    assert!((report.retracted_filament_mm - 0.8).abs() < 1e-12);
    assert!((report.support_filament_length_mm - 1.2).abs() < 1e-12);
    assert!((report.support_deposited_volume_mm3 - 1.2 * std::f64::consts::PI).abs() < 1e-12);
    assert!(
        (report.deposited_volume_mm3 - (0.8 + 0.8 * std::f64::consts::PI)).abs()
            < (0.8 + 0.8 * std::f64::consts::PI) * 1e-4
    );
    let (bytes, bounds) = sink.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    validate_replay_display(
        &bytes,
        &packed_process_descriptor(&bytes, bounds, &intent, &plan, &report),
    )
    .unwrap();
    assert_eq!(&bytes[88..92], &4u32.to_le_bytes());
    let records = bytes[96..].as_chunks::<REPLAY_RECORD_BYTES>().0;
    assert_eq!(
        records
            .iter()
            .filter(|r| ReplayRecord::decode(r).kind == 11)
            .count(),
        2
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| ReplayRecord::decode(r).kind == 12)
            .count(),
        2
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| matches!(ReplayRecord::decode(r).kind, 8..=10))
            .count(),
        3
    );
    for (i, r) in records
        .iter()
        .enumerate()
        .filter(|(_, r)| matches!(ReplayRecord::decode(r).kind, 11 | 12))
    {
        assert!(i > 0);
        assert_eq!(
            ReplayRecord::decode(r).position_um,
            ReplayRecord::decode(&records[i - 1]).position_um,
            "recovery must have actual stationary XYZ"
        );
    }
    report.validate().unwrap();
    let emitted = emit_text(&plan, &intent, &cancel).unwrap();
    let actual = verify(&emitted, &plan, &intent, &cancel).unwrap();
    assert_eq!(
        actual.support_deposition_segments,
        report.support_deposition_segments
    );
    assert!((actual.filament_length_mm - report.filament_length_mm).abs() < 1e-12);
}

#[test]
fn independently_rejects_cooling_recovery_first_layer_bridge_and_hop_mutations() {
    let (intent, plan) = process_fixture();
    let cancel = AtomicBool::new(false);
    for (from, to) in [
        ("M106 S0", "M106 S120"),
        ("M106 S220", "M106 S120"),
        ("M106 S220\n", ""),
        ("G1 E0.2 F900", "G1 E0.3 F900"),
        ("G1 E0.6 F900", "G1 E0.7 F900"),
        ("G1 E0.6 F900\n", ""),
        ("G1 E0.2 F900", "G1 X3 Y1 Z1 E0.2 F900"),
        ("G1 E0.2 F900", "G1 E0.2 F600"),
        ("Z1.25 F1200", "Z1.5 F1200"),
        ("E0.6 F300", "E0.6 F600"),
        ("E0.6 F300", "E0.5 F300"),
        ("E2.254648 F240", "E2.254648 F600"),
        ("E2.254648 F240", "E2.368310 F240"),
    ] {
        let mutated = PROCESS_GOLDEN.replacen(from, to, 1);
        assert_ne!(mutated, PROCESS_GOLDEN);
        assert!(
            verify(&mutated, &plan, &intent, &cancel).is_err(),
            "{from} -> {to}"
        );
    }
}

#[test]
fn unretraction_restores_actual_endpoint_without_decimal_tolerance() {
    let (mut intent, mut plan) = process_fixture();
    intent.recipe.filament_diameter_mm = 0.002;
    plan.layers.truncate(1);
    refresh_volumes(&intent, &mut plan);
    let program = "\
G21
G90
M82
G92 E0
M106 S0
G0 X1 Y1 Z1 F1200
G1 X3 Y1 Z1 E600000 F300
G1 E599999.6 F900
G0 X3 Y1 Z1.25 F1200
G0 X5 Y1 Z1.25 F1200
G0 X5 Y1 Z1 F1200
G1 E600000 F900
G1 X7 Y1 Z1 E1200000 F300
G1 E1199999.6 F900
G0 X7 Y1 Z1.25 F1200
G0 X9 Y1 Z1.25 F1200
G0 X9 Y1 Z1 F1200
G1 E1200000 F900
G1 X11 Y1 Z1 E1800000 F300
";
    let cancel = AtomicBool::new(false);
    let baseline = verify(program, &plan, &intent, &cancel).unwrap();
    assert_eq!(baseline.retraction_count, 2);
    let mutated = program.replacen("G1 E1200000 F900", "G1 E1200000.00000001 F900", 1);
    assert!(verify(&mutated, &plan, &intent, &cancel).is_err());
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    assert!(verify_actual(&mutated, &plan, &intent, &cancel, Some(&mut sink)).is_err());
}

#[test]
fn cooling_transition_and_variable_height_properties_use_actual_bytes() {
    let cancel = AtomicBool::new(false);
    for height in [0.1, 0.25, 0.5, 1.0] {
        for first_flow in [0.6, 1.0, 1.2] {
            let (mut intent, mut plan) = fixture();
            intent.recipe.process.first_layer_flow_factor = first_flow;
            intent.recipe.process.first_layer_speed_factor = 0.4;
            intent.recipe.process.fan_first_layers = 0;
            intent.recipe.process.fan_after_first_layers = 173;
            plan.layers[1].height_mm = height;
            plan.layers[1].z_mm = 1.0 + height;
            plan.layers[1].section_z_mm = 1.0 + height * 0.5;
            let z = plan.layers[1].z_mm;
            for path in &mut plan.layers[1].paths {
                path.physical_z_mm = [1.0, z];
                for p in &mut path.points_mm {
                    p[2] = z;
                }
            }
            refresh_volumes(&intent, &mut plan);
            let emitted = emit_text(&plan, &intent, &cancel).unwrap();
            assert!(emitted.contains("M106 S173\n"));
            let report = verify(&emitted, &plan, &intent, &cancel).unwrap();
            let expected = plan
                .layers
                .iter()
                .map(|l| l.region_coverage.nominal_deposition_volume_mm3)
                .sum::<f64>();
            assert!((report.deposited_volume_mm3 - expected).abs() < expected * 1e-4);
            let wrong = emitted.replacen("M106 S173", "M106 S172", 1);
            assert!(verify(&wrong, &plan, &intent, &cancel).is_err());
        }
    }
}

#[test]
fn preferred_seam_rejects_a_matching_policy_ignoring_plan_and_program() {
    let (mut intent, mut plan) = fixture();
    intent.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [0.6, 0.8] };
    let cancel = AtomicBool::new(false);
    // General geometry validation deliberately accepts pre-canonical plans.
    plan.validate(&intent).unwrap();
    let error = verify(GOLDEN, &plan, &intent, &cancel).unwrap_err();
    assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);

    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    let canonical_program = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(
        verify(&canonical_program, &plan, &intent, &cancel)
            .unwrap()
            .verified
    );
    assert_eq!(plan.layers[0].paths[0].points_mm[0], [5.0, 5.0, 1.0]);
    plan.layers[0].paths[0].rotate_closed(2).unwrap();
    plan.validate(&intent).unwrap();
    let policy_ignoring_program = emit_text(&plan, &intent, &cancel).unwrap();
    assert_ne!(policy_ignoring_program, canonical_program);
    let error = verify(&policy_ignoring_program, &plan, &intent, &cancel).unwrap_err();
    assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    assert_eq!(
        verify_actual(
            &policy_ignoring_program,
            &plan,
            &intent,
            &cancel,
            Some(&mut sink)
        )
        .unwrap_err()
        .code,
        ManufacturingErrorCode::VerificationFailed,
        "Packed actual replay enforces the same authored seam boundary"
    );
}

#[test]
fn preferred_seam_ties_follow_the_previous_actual_contour_endpoint() {
    let (mut intent, mut plan) = fixture();
    intent.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [1.0, 0.0] };
    for point in &mut plan.layers[0].paths[0].points_mm {
        point[1] += 9.0;
    }
    plan.layers[0].paths.push(DepositionPath {
        material_domain: None,
        kind: DepositionKind::Perimeter,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![
            [7.0, 1.0, 1.0],
            [9.0, 1.0, 1.0],
            [9.0, 5.0, 1.0],
            [7.0, 5.0, 1.0],
            [7.0, 1.0, 1.0],
        ],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    assert_eq!(plan.layers[0].paths[0].points_mm[0], [5.0, 10.0, 1.0]);
    assert_eq!(plan.layers[0].paths[1].points_mm[0], [9.0, 5.0, 1.0]);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
    plan.layers[0].paths[1].rotate_closed(3).unwrap();
    assert_eq!(plan.layers[0].paths[1].points_mm[0], [9.0, 1.0, 1.0]);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let error = verify(&program, &plan, &intent, &cancel).unwrap_err();
    assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);
}

#[test]
fn preferred_seam_exact_ties_use_projected_coordinates_and_prime_position() {
    let cancel = AtomicBool::new(false);
    for prime_y in [None, Some(10.0), Some(3.000_000_4)] {
        let (mut intent, mut plan) = if prime_y.is_some() {
            complete_fixture()
        } else {
            fixture()
        };
        intent.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [1.0, -0.0] };
        if let (Some(y), JobWorkflow::CompleteMarlin { job }) =
            (prime_y, &mut intent.printer.workflow)
        {
            job.prime_end_mm[1] = y;
        }
        // Isolate wall entry from path ordering: this test compares prime and
        // projected-coordinate ties, not a requirement to print walls first.
        plan.layers[0]
            .paths
            .retain(|p| p.owner == Some(DepositionOwner::Wall));
        // Both right vertices project to X5. Raw X must not defeat the exact
        // command-space tie: absent prior motion choose Y1, with high prime
        // choose Y5. A prime just above raw Y3 projects to Y3 and ties at Y1.
        plan.layers[0].paths[0].points_mm = vec![
            [1.0, 1.0, 1.0],
            [5.000_000_1, 1.0, 1.0],
            [5.000_000_4, 5.0, 1.0],
            [1.0, 5.0, 1.0],
            [1.0, 1.0, 1.0],
        ];
        refresh_volumes(&intent, &mut plan);
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
        let expected_y = if prime_y == Some(10.0) { 5.0 } else { 1.0 };
        assert_eq!(plan.layers[0].paths[0].points_mm[0][1], expected_y);
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);

        let other = plan.layers[0].paths[0].points_mm[..4]
            .iter()
            .position(|p| p[0] > 5.0 && p[1] != expected_y)
            .unwrap();
        plan.layers[0].paths[0].rotate_closed(other).unwrap();
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        let error = verify(&program, &plan, &intent, &cancel).unwrap_err();
        assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);
    }
}

#[test]
fn preferred_seam_score_has_no_proximity_epsilon_for_wall_bridges() {
    let (mut intent, mut plan) = complete_fixture();
    intent.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [1.0, 0.0] };
    // A one-lattice-step score advantage wins even though the prime endpoint is
    // much closer to the lower-scoring upper vertex.
    for point in &mut plan.layers[0].paths[0].points_mm {
        if point[0] == 5.0 && point[1] == 1.0 {
            point[0] = 5.001;
        }
    }
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    assert_eq!(plan.layers[0].paths[0].points_mm[0], [5.001, 1.0, 1.0]);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);

    plan.layers[0].paths[0].rotate_closed(1).unwrap();
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let error = verify(&program, &plan, &intent, &cancel).unwrap_err();
    assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);

    // Relabelling construction to Bridge preserves the closed-wall seam
    // obligation while retaining its separate feed, flow and cooling policy.
    plan.layers[0].paths[0].kind = DepositionKind::Bridge;
    refresh_volumes(&intent, &mut plan);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert_eq!(
        verify(&program, &plan, &intent, &cancel).unwrap_err().code,
        ManufacturingErrorCode::VerificationFailed
    );
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    assert_eq!(plan.layers[0].paths[0].points_mm[0], [5.001, 1.0, 1.0]);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert_eq!(report.deposition_segments, 6);
}

#[test]
fn nearest_seam_and_open_direction_are_useful_and_deterministic() {
    let (intent, mut plan) = fixture();
    plan.layers.truncate(1);
    // The second perimeter's stored seam is distant; the previous end is near
    // its third vertex. The following open stroke should enter its far endpoint.
    plan.layers[0].paths.push(DepositionPath {
        material_domain: None,
        kind: DepositionKind::Perimeter,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![
            [10.0, 10.0, 1.0],
            [10.0, 2.0, 1.0],
            [2.0, 2.0, 1.0],
            [2.0, 10.0, 1.0],
            [10.0, 10.0, 1.0],
        ],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    plan.layers[0].paths[1].points_mm = vec![[20.0, 2.0, 1.0], [2.0, 2.0, 1.0]];
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    assert_eq!(plan.layers[0].paths[1].points_mm[0], [2.0, 2.0, 1.0]);
    assert_eq!(plan.layers[0].paths[2].points_mm[0], [2.0, 2.0, 1.0]);
    let emitted = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(emitted.contains("G0 X2.000 Y2.000 Z1.000"));
    assert!(!emitted.contains("G0 X20.000 Y2.000"));
    verify(&emitted, &plan, &intent, &cancel).unwrap();
    assert_eq!(emitted, emit_text(&plan, &intent, &cancel).unwrap());
}

fn distributed_square_fixture(layer_count: usize) -> (ManufacturingIntent, NormalizedPrintPlan) {
    let (mut intent, mut plan) = fixture();
    intent.recipe.seam_policy = SeamPolicy::Distributed;
    let mut template = plan.layers[0].clone();
    template.paths.truncate(1);
    plan.layers = (0..layer_count)
        .map(|index| {
            let mut layer = template.clone();
            layer.index = index as u32;
            layer.hatch_course = index as u32;
            layer.lower_z_mm = index as f64;
            layer.z_mm = index as f64 + 1.0;
            layer.section_z_mm = index as f64 + 0.5;
            for path in &mut layer.paths {
                path.physical_z_mm = [layer.lower_z_mm, layer.z_mm];
                for point in &mut path.points_mm {
                    point[2] = layer.z_mm;
                }
            }
            layer
        })
        .collect();
    refresh_volumes(&intent, &mut plan);
    (intent, plan)
}

#[test]
fn distributed_seams_turn_with_the_layer_by_a_hand_derived_compass() {
    // The square's least vertex (1, 1) mixes to identity 4, so layer k faces
    // compass entry (7k + 4) mod 16: (0,1), (-1,-2), (1,1), (-2,-1), (1,0),
    // (-2,1), (1,-1), (-1,2), (0,-1), (1,2), (-1,-1), (2,1). Layer 0's tie
    // has no previous position and takes the least XY; layers 4 and 8 tie
    // toward the previous layer's actual end, (1, 1) and (1, 5).
    let (intent, mut plan) = distributed_square_fixture(12);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    let expected = [
        [1.0, 5.0],
        [1.0, 1.0],
        [5.0, 5.0],
        [1.0, 1.0],
        [5.0, 1.0],
        [1.0, 5.0],
        [5.0, 1.0],
        [1.0, 5.0],
        [1.0, 1.0],
        [5.0, 5.0],
        [1.0, 1.0],
        [5.0, 5.0],
    ];
    for (layer, xy) in plan.layers.iter().zip(expected) {
        assert_eq!(layer.paths[0].points_mm[0], [xy[0], xy[1], layer.z_mm]);
    }
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    assert_eq!(report.deposition_segments, 48);
    assert!(report.verified);
    assert_eq!(program, emit_text(&plan, &intent, &cancel).unwrap());
    plan.layers[9].paths[0].rotate_closed(1).unwrap();
    let mutated = emit_text(&plan, &intent, &cancel).unwrap();
    let error = verify(&mutated, &plan, &intent, &cancel).unwrap_err();
    assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);
    assert!(error.message.contains("seam policy"));
}

#[test]
fn distributed_seams_accept_independent_two_square_numeric_program() {
    let (intent, mut plan) = distributed_square_fixture(2);
    plan.layers[0].paths[0].rotate_closed(3).unwrap();
    let program = "G21\nG90\nM82\nG92 E0\nM106 S0\n\
G0 X1 Y5 Z1 F1200\n\
G1 X1 Y1 Z1 E1 F600\n\
G1 X5 Y1 Z1 E2 F600\n\
G1 X5 Y5 Z1 E3 F600\n\
G1 X1 Y5 Z1 E4 F600\n\
G0 X1 Y1 Z2 F1200\n\
G1 X5 Y1 Z2 E5 F600\n\
G1 X5 Y5 Z2 E6 F600\n\
G1 X1 Y5 Z2 E7 F600\n\
G1 X1 Y1 Z2 E8 F600\n";
    let report = verify(program, &plan, &intent, &AtomicBool::new(false)).unwrap();
    assert_eq!(report.deposition_segments, 8);
    assert_eq!(report.filament_length_mm, 8.0);
}

#[test]
fn distributed_ties_follow_the_actual_previous_end_from_the_prime_endpoint() {
    // Layers 0 and 4 tie two corners. The prime end (20, 10) breaks layer
    // 0's tie; layer 4's goes to the corner nearer layer 3's actual end (1, 1).
    let (mut intent, mut plan) = distributed_square_fixture(5);
    let (complete, _) = complete_fixture();
    intent.printer = complete.printer;
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    let expected = [[5.0, 5.0], [1.0, 1.0], [5.0, 5.0], [1.0, 1.0], [5.0, 1.0]];
    for (layer, xy) in plan.layers.iter().zip(expected) {
        assert_eq!(layer.paths[0].points_mm[0], [xy[0], xy[1], layer.z_mm]);
    }
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
}

#[test]
fn distributed_seams_face_each_loop_its_own_direction_within_a_layer() {
    let (intent, mut plan) = distributed_square_fixture(2);
    for layer in &mut plan.layers {
        for point in &mut layer.paths[0].points_mm {
            point[0] = if point[0] == 1.0 { 1.0 } else { 9.0 };
            point[1] = if point[1] == 1.0 { 1.0 } else { 9.0 };
        }
        let mut inner = layer.paths[0].clone();
        for point in &mut inner.points_mm {
            point[0] = if point[0] == 1.0 { 2.0 } else { 8.0 };
            point[1] = if point[1] == 1.0 { 2.0 } else { 8.0 };
        }
        layer.paths.push(inner);
    }
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    // Outer (least vertex (1, 1)) and inner ((2, 2)) loops face (0,1) and
    // (-2,-1) on layer 0, then (-1,-2) and (1,0) on layer 1; the inner tie
    // on layer 1 goes to the corner nearer the outer seam.
    assert_eq!(plan.layers[0].paths[0].points_mm[0], [1.0, 9.0, 1.0]);
    assert_eq!(plan.layers[0].paths[1].points_mm[0], [2.0, 2.0, 1.0]);
    assert_eq!(plan.layers[1].paths[0].points_mm[0], [1.0, 1.0, 2.0]);
    assert_eq!(plan.layers[1].paths[1].points_mm[0], [8.0, 2.0, 2.0]);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
}

#[test]
fn distributed_seam_directions_ignore_non_wall_and_open_wall_paths() {
    for closed in [false, true] {
        let (intent, mut plan) = distributed_square_fixture(2);
        let mut other = plan.layers[0].paths[0].clone();
        other.points_mm = if closed {
            vec![
                [5.0, 5.0, 1.0],
                [6.0, 5.0, 1.0],
                [6.0, 6.0, 1.0],
                [5.0, 6.0, 1.0],
                [5.0, 5.0, 1.0],
            ]
        } else {
            vec![[5.0, 5.0, 1.0], [6.0, 5.0, 1.0]]
        };
        if closed {
            other.owner = None;
            other.kind = DepositionKind::Bridge;
        }
        plan.layers[0].paths.push(other);
        refresh_volumes(&intent, &mut plan);
        let cancel = AtomicBool::new(false);
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
        let wall = plan.layers[0]
            .paths
            .iter()
            .find(|path| path.points_mm.len() == 5 && path.owner == Some(DepositionOwner::Wall))
            .unwrap();
        // The layer-0 direction (0,1) ties two corners; either is authored.
        assert!(matches!(wall.points_mm[0], [1.0 | 5.0, 5.0, 1.0]));
        assert_eq!(plan.layers[1].paths[0].points_mm[0], [1.0, 1.0, 2.0]);
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
    }
}

#[test]
fn distributed_seam_ties_use_projected_scores_then_the_previous_end() {
    // Layer 4 faces (1, 0): (5, 1) and (5, 5) tie once projected, though
    // (5, 5)'s raw x is larger. With or without a prime, the layer below
    // ends at (1, 1), so the nearer (5, 1) wins.
    for primed in [false, true] {
        let (mut intent, mut plan) = distributed_square_fixture(5);
        if primed {
            intent.printer = complete_fixture().0.printer;
        }
        let (expected, alternate) = ([5.0, 1.0, 5.0], [5.0, 5.0, 5.0]);
        for point in &mut plan.layers[4].paths[0].points_mm {
            if *point == alternate {
                point[0] += 0.000_000_4;
            }
        }
        refresh_volumes(&intent, &mut plan);
        let cancel = AtomicBool::new(false);
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
        assert_eq!(plan.layers[4].paths[0].points_mm[0], expected);
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
        let wall = &mut plan.layers[4].paths[0];
        let index = wall
            .points_mm
            .iter()
            .position(|point| point[1] == alternate[1] && point[0] != 1.0)
            .unwrap();
        wall.rotate_closed(index).unwrap();
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        assert_eq!(
            verify(&program, &plan, &intent, &cancel).unwrap_err().code,
            ManufacturingErrorCode::VerificationFailed
        );
    }
}

#[test]
fn distributed_seams_preserve_directed_edges_widths_and_wall_bridge_dose() {
    let (mut intent, mut plan) = distributed_square_fixture(3);
    intent.recipe.process.first_layer_flow_factor = 1.1;
    intent.recipe.process.bridge_flow_factor = 0.8;
    let second = &mut plan.layers[2].paths[0];
    second.kind = DepositionKind::Bridge;
    second.width = WidthProfile::PerEdge {
        widths_mm: vec![1.0, 1.001, 1.005, 1.01],
    };
    let mut expected = second.clone();
    expected.rotate_closed(2).unwrap();
    refresh_volumes(&intent, &mut plan);
    let volume: f64 = plan
        .layers
        .iter()
        .map(|layer| layer.region_coverage.nominal_deposition_volume_mm3)
        .sum();
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    assert_eq!(plan.layers[2].paths[0], expected);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert_eq!(report.deposition_segments, 12);
    assert!((report.deposited_volume_mm3 - volume).abs() < volume * 1e-4);
    assert!(program.contains("M106 S255\n"));
    if let WidthProfile::PerEdge { widths_mm } = &mut plan.layers[2].paths[0].width {
        widths_mm.rotate_left(1);
    }
    refresh_volumes(&intent, &mut plan);
    assert_eq!(
        verify(&program, &plan, &intent, &cancel).unwrap_err().code,
        ManufacturingErrorCode::VerificationFailed
    );
}

#[test]
fn distributed_seams_reject_matching_rotated_program_and_byte_only_mutations() {
    let (intent, mut plan) = distributed_square_fixture(3);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let altered = program.replacen("G0 X5.000 Y5.000 Z3.000", "G0 X1.000 Y1.000 Z3.000", 1);
    assert_ne!(altered, program);
    assert!(verify(&altered, &plan, &intent, &cancel).is_err());
    plan.layers[2].paths[0].rotate_closed(2).unwrap();
    plan.validate(&intent).unwrap();
    let altered = emit_text(&plan, &intent, &cancel).unwrap();
    assert_ne!(altered, program);
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let error = verify_actual(&altered, &plan, &intent, &cancel, Some(&mut sink)).unwrap_err();
    assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);
    assert!(error.message.contains("seam policy"));
}

#[test]
fn distributed_seams_honor_cancellation_in_realization_and_independent_replay() {
    let (intent, mut plan) = distributed_square_fixture(2);
    let running = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &running).unwrap();
    let program = emit_text(&plan, &intent, &running).unwrap();
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        crate::realization::canonicalize(&mut plan, &intent, &cancelled)
            .unwrap_err()
            .code,
        ManufacturingErrorCode::Cancelled
    );
    assert_eq!(
        expected::validate_wall_seams(&plan, &intent.recipe, None, None, &cancelled)
            .unwrap_err()
            .code,
        ManufacturingErrorCode::Cancelled
    );
    assert_eq!(
        verify(&program, &plan, &intent, &cancelled)
            .unwrap_err()
            .code,
        ManufacturingErrorCode::Cancelled
    );
}

#[test]
fn support_only_layers_are_real_and_not_object_accounting() {
    let (mut intent, mut plan) = process_fixture();
    intent.recipe.process.retraction = RetractionPolicy::Disabled;
    plan.layers[0].paths.retain(|p| {
        matches!(
            p.kind,
            DepositionKind::Support | DepositionKind::SupportInterface
        )
    });
    let coverage = &mut plan.layers[0].region_coverage;
    coverage.section_area_mm2 = 0.0;
    coverage.source_section_area_mm2 = 0.0;
    coverage.wall_area_mm2 = 0.0;
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert_eq!(report.deposition_segments, 1);
    assert_eq!(report.support_deposition_segments, 2);
    // Micrometre coordinates and five-decimal E: compare to 0.01%.
    assert!(
        (report.deposited_volume_mm3 - (0.8 + 0.2 * std::f64::consts::PI)).abs()
            < (0.8 + 0.2 * std::f64::consts::PI) * 1e-4
    );
}

#[test]
fn real_contact_gap_admits_larger_than_minimum_but_rejects_insufficient_gap_or_missing_interface() {
    let (mut intent, mut plan) = process_fixture();
    intent.recipe.process.retraction = RetractionPolicy::Disabled;
    plan.layers[0].paths.retain(|p| {
        matches!(
            p.kind,
            DepositionKind::Support | DepositionKind::SupportInterface
        )
    });
    plan.layers[0].region_coverage.section_area_mm2 = 0.0;
    plan.layers[0].region_coverage.source_section_area_mm2 = 0.0;
    plan.layers[0].region_coverage.wall_area_mm2 = 0.0;
    let mut gap = PrintLayer {
        skin_command_fits: Vec::new(),
        index: 1,
        hatch_course: 1,
        z_mm: 1.25,
        lower_z_mm: 1.0,
        height_mm: 0.25,
        section_z_mm: 1.125,
        paths: vec![],
        region_coverage: coverage(),
    };
    gap.region_coverage.section_area_mm2 = 0.0;
    gap.region_coverage.source_section_area_mm2 = 0.0;
    gap.region_coverage.wall_area_mm2 = 0.0;
    plan.layers[1].index = 2;
    plan.layers[1].hatch_course = 2;
    plan.layers[1].height_mm = 0.25;
    plan.layers[1].lower_z_mm = 1.25;
    for path in &mut plan.layers[1].paths {
        path.physical_z_mm = [1.25, 1.5];
    }
    plan.layers[1].section_z_mm = 1.375;
    plan.layers.insert(1, gap);
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    let (bytes, _) = sink.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    assert_eq!(&bytes[24..28], &3u32.to_le_bytes());
    for record in bytes[96..].as_chunks::<REPLAY_RECORD_BYTES>().0 {
        assert_ne!(replay_record_layer(record), 1);
    }
    assert_eq!(report.support_deposition_segments, 2);
    assert_eq!(report.deposition_segments, 1);
    if let SupportPolicy::Breakaway { z_gap_mm, .. } = &mut intent.recipe.supports {
        *z_gap_mm = 0.1;
    }
    assert!(verify(&program, &plan, &intent, &cancel).is_ok());
    let mut detached = plan.clone();
    for path in &mut detached.layers[0].paths {
        if path.kind == DepositionKind::SupportInterface {
            path.kind = DepositionKind::Support;
        }
    }
    refresh_volumes(&intent, &mut detached);
    assert!(detached.validate(&intent).is_err());
    if let SupportPolicy::Breakaway { z_gap_mm, .. } = &mut intent.recipe.supports {
        *z_gap_mm = 0.3;
    }
    assert!(verify(&program, &plan, &intent, &cancel).is_err());
}

#[test]
fn threshold_and_zero_hop_recovery_preserve_absolute_extrusion_without_extra_xyz() {
    let cancel = AtomicBool::new(false);
    for minimum_travel_mm in [1.0, 10.0] {
        let (mut intent, mut plan) = fixture();
        intent.recipe.process.retraction = RetractionPolicy::Enabled {
            distance_mm: 10.0,
            speed_mm_s: 15.0,
            minimum_travel_mm,
            z_hop_mm: 0.0,
            wipe_distance_mm: 0.0,
            z_hop_style: ZHopStyle::Vertical,
        };
        refresh_volumes(&intent, &mut plan);
        let emitted = emit_text(&plan, &intent, &cancel).unwrap();
        let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
        let report = verify_actual(&emitted, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
        let (bytes, bounds) = sink.finish().unwrap();
        let bytes = bytes.to_vec().unwrap();
        validate_replay_display(
            &bytes,
            &packed_process_descriptor(&bytes, bounds, &intent, &plan, &report),
        )
        .unwrap();
        assert_eq!(report.travel_segments, 3);
        assert_eq!(report.filament_length_mm, 6.0);
        if minimum_travel_mm == 1.0 {
            assert_eq!(report.retraction_count, 2);
            assert!(emitted.contains("G1 E-6.000000 F900.0\n"));
        } else {
            assert_eq!(report.retraction_count, 0);
        }
        assert!(
            emitted
                .lines()
                .filter(|line| line.starts_with("G1 E"))
                .all(|line| !line.contains('X') && !line.contains('Y') && !line.contains('Z'))
        );
    }
}

#[test]
fn complete_prime_to_first_body_can_retract_at_known_stationary_position() {
    let (mut intent, plan) = complete_fixture();
    intent.recipe.process.retraction = RetractionPolicy::Enabled {
        distance_mm: 0.4,
        speed_mm_s: 15.0,
        minimum_travel_mm: 1.0,
        z_hop_mm: 0.25,
        wipe_distance_mm: 0.0,
        z_hop_style: ZHopStyle::Vertical,
    };
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    let (bytes, bounds) = sink.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    assert_eq!(
        bytes[96 + 2 * REPLAY_RECORD_BYTES + REPLAY_KIND_OFFSET],
        11,
        "first body event retracts after complete prime"
    );
    assert_eq!(
        &bytes[96 + REPLAY_RECORD_BYTES..96 + REPLAY_RECORD_BYTES + 12],
        &bytes[96 + 2 * REPLAY_RECORD_BYTES..96 + 2 * REPLAY_RECORD_BYTES + 12]
    );
    assert_eq!(report.priming_filament_length_mm, 1.0);
    assert!((report.filament_length_mm - 6.0).abs() < 1e-12);
    validate_replay_display(
        &bytes,
        &packed_process_descriptor(&bytes, bounds, &intent, &plan, &report),
    )
    .unwrap();
}

#[test]
fn coarse_sparse_dimensions_are_verified_and_packed() {
    let (mut intent, mut plan) = fixture();
    intent.recipe.layer_height_mm = 0.1;
    intent.recipe.bead_width_mm = 0.45;
    intent.recipe.sparse_infill = SparseInfillPolicy::CombineEligible { max_height_mm: 0.3 };
    intent.printer.motion_resolution.z_mm = 0.001;
    intent.printer.deposition_limits = DepositionLimits {
        min_bead_width_mm: 0.449,
        max_bead_width_mm: 0.451,
        min_bead_height_mm: 0.001,
        max_bead_height_mm: 0.3,
    };
    plan.layers.truncate(1);
    plan.layers[0].paths.truncate(1);
    plan.layers[0].paths[0] = DepositionPath {
        material_domain: None,
        kind: DepositionKind::SolidFill,
        owner: None,
        width: WidthProfile::Constant { width_mm: 0.45 },
        physical_z_mm: [0.0, 0.1],
        points_mm: vec![[2.0, 2.0, 0.1], [6.0, 2.0, 0.1]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    };
    plan.layers[0].lower_z_mm = 0.0;
    plan.layers[0].z_mm = 0.1;
    plan.layers[0].height_mm = 0.1;
    plan.layers[0].section_z_mm = 0.05;
    for index in 1..=2 {
        let mut layer = plan.layers[0].clone();
        layer.index = index;
        layer.hatch_course = index;
        layer.lower_z_mm = if index == 1 { 0.1 } else { 0.2 };
        layer.z_mm = if index == 1 { 0.2 } else { 0.3 };
        layer.section_z_mm = (layer.lower_z_mm + layer.z_mm) * 0.5;
        let path = &mut layer.paths[0];
        path.physical_z_mm = [layer.lower_z_mm, layer.z_mm];
        for point in &mut path.points_mm {
            point[2] = layer.z_mm;
            if index == 1 {
                point[1] = 8.0;
            }
        }
        if index == 2 {
            path.kind = DepositionKind::SparseFill;
            path.physical_z_mm = [0.1, 0.3];
        }
        plan.layers.push(layer);
    }
    // The retained intermediate fine row also needs a genuine earlier anchor;
    // the later coarse row is never its support authority.
    let mut fine_anchor = plan.layers[0].paths[0].clone();
    for point in &mut fine_anchor.points_mm {
        point[1] = 8.0;
    }
    plan.layers[0].paths.push(fine_anchor);
    intent.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    plan.sparse_bands.push(SparseBandDecision {
        landing_aligned: false,
        first_layer: 1,
        last_layer: 2,
        owner: None,
        disposition: SparseBandDisposition::Combined,
    });
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    // Independently calculated capsule areas: three fine rows, one double-height row.
    let fine_area = 0.35 * 0.1 + std::f64::consts::PI * 0.05f64.powi(2);
    let coarse_area = 0.25 * 0.2 + std::f64::consts::PI * 0.1f64.powi(2);
    // Micrometre coordinates and five-decimal E: compare to 0.01%.
    let expected = 4.0 * (3.0 * fine_area + coarse_area);
    assert!((report.deposited_volume_mm3 - expected).abs() < expected * 1e-4);
    let (bytes, bounds) = sink.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    let descriptor = packed_process_descriptor(&bytes, bounds, &intent, &plan, &report);
    validate_replay_display(&bytes, &descriptor).unwrap();
    let sparse = bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
        .iter()
        .map(ReplayRecord::decode)
        .find(|record| record.kind == 5)
        .unwrap();
    assert_eq!(sparse.width_mm(), 0.45);
    assert_eq!(sparse.physical_z_mm(), [0.1, 0.3]);
    for mutation in 0..4 {
        let mut invalid = plan.clone();
        let path = &mut invalid.layers[2].paths[0];
        match mutation {
            0 => path.kind = DepositionKind::Bridge,
            1 => path.width = WidthProfile::Constant { width_mm: 0.46 },
            2 => path.physical_z_mm[0] = 0.11,
            _ => invalid.sparse_bands.clear(),
        }
        assert!(verify(&program, &invalid, &intent, &cancel).is_err());
    }
    let mut changed_height = plan.clone();
    changed_height.layers[2].paths[0].physical_z_mm = [0.2, 0.3];
    changed_height.sparse_bands.clear();
    refresh_volumes(&intent, &mut changed_height);
    assert!(verify(&program, &changed_height, &intent, &cancel).is_err());
    let mut limited = intent.clone();
    limited.printer.max_volumetric_flow_mm3_s = 0.6;
    assert!(
        limited.validate().is_ok(),
        "fine recipe remains within flow envelope"
    );
    assert!(
        verify(&program, &plan, &limited, &cancel).is_err(),
        "coarse emitted feed exceeds flow envelope"
    );
    let mut blocked_landing = plan.clone();
    for point in &mut blocked_landing.layers[0].paths[0].points_mm {
        point[1] = 20.0;
    }
    refresh_volumes(&intent, &mut blocked_landing);
    let unsupported = emit_text(&blocked_landing, &intent, &cancel).unwrap();
    assert!(verify(&unsupported, &blocked_landing, &intent, &cancel).is_err());
    use std::fmt::Write;
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in &bytes {
        write!(&mut hex, "{byte:02x}").unwrap();
    }
    let positions: Vec<[f64; 3]> = bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
        .iter()
        .map(|record| ReplayRecord::decode(record).position_mm())
        .collect();
    let fixture = serde_json::json!({ "encoding":"hex", "descriptor":descriptor,
        "data":hex, "actual_positions":positions, "program":program });
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/protocol/replay-sparse.json"
    );
    if std::env::var_os("SPILING_UPDATE_REPLAY_FIXTURE").is_some() {
        std::fs::write(path, serde_json::to_vec_pretty(&fixture).unwrap()).unwrap();
    } else {
        let mut committed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let mut actual = fixture.clone();
        // Producer freshness is validated against captured provenance elsewhere;
        // an ABI golden owns motion bytes, dimensions, association and layout,
        // not an incidental producer literal.
        for value in [&mut committed, &mut actual] {
            let info = value["descriptor"]["info"].as_object_mut().unwrap();
            info.remove("verifier_version");
        }
        assert_eq!(
            committed, actual,
            "combined sparse replay motion/dimension/association ABI drift"
        );
    }
    let mut regional = plan.clone();
    let mut regional_intent = intent.clone();
    regional_intent.recipe.infill_fraction = 0.2;
    for layer in &mut regional.layers {
        layer.region_coverage.wall_area_mm2 = 0.0;
        layer.region_coverage.sparse_interior_area_mm2 = 16.0;
        layer.region_coverage.intentional_void_area_mm2 = 12.8;
        layer.region_coverage.process_regions = vec![ProcessRegionCoverage {
            functional_solid_zone: None,
            material_domain: None,
            area_mm2: 16.0,
            fraction: 0.2,
            contributions: vec![],
        }];
    }
    let owner = Some(DepositionOwner::Regional { region_index: 0 });
    regional.sparse_bands[0].owner = owner;
    regional.layers[2].paths[0].owner = owner;
    regional.layers[2].paths[0].kind = DepositionKind::Bridge;
    let check = |mut candidate: NormalizedPrintPlan| {
        refresh_volumes(&regional_intent, &mut candidate);
        let bytes = emit_text(&candidate, &regional_intent, &cancel).unwrap();
        verify(&bytes, &candidate, &regional_intent, &cancel)
    };
    assert!(
        check(regional.clone()).is_err(),
        "supported coarse row cannot borrow a Bridge label"
    );
    // A genuine gap uses the band's BASE, not the retained intermediate fine
    // row at y=8 or a fabricated terminal-previous sparse owner.
    regional.layers[0].paths[0].points_mm[1][0] = 3.0;
    let mut right = regional.layers[0].paths[0].clone();
    right.points_mm = vec![[5.0, 2.0, 0.1], [6.0, 2.0, 0.1]];
    regional.layers[0].paths.push(right);
    check(regional.clone()).unwrap();
    let mut ordinary = regional.clone();
    ordinary.layers[2].paths[0].kind = DepositionKind::SparseFill;
    assert!(
        check(ordinary).is_err(),
        "coarse ordinary row cannot conceal a genuine base gap"
    );
    regional.layers[0].paths.pop();
    assert!(
        check(regional).is_err(),
        "coarse Bridge requires both actual direct base anchors"
    );
}

#[test]
fn deferred_sparse_bonds_cover_every_fine_interval_but_never_support_earlier_walls() {
    use spiling_contracts::geometry::{DefinitionId, OccurrenceId};
    use spiling_contracts::process::{ProcessLayerId, ProcessOperationId, ProcessProvenance};
    let (intent, mut plan) = fixture();
    let occurrence_id = OccurrenceId::new(1).unwrap();
    let definition_id = DefinitionId::from_source_sha256(&[7; 32]);
    let provenance = ProcessProvenance {
        layer_id: ProcessLayerId::new(1).unwrap(),
        operation_id: ProcessOperationId::new(1).unwrap(),
    };
    let region = ProcessRegionCoverage {
        functional_solid_zone: None,
        material_domain: None,
        area_mm2: 4.0,
        fraction: 0.2,
        contributions: vec![ProcessRegionContribution {
            occurrence_id,
            definition_id: definition_id.clone(),
            provenance: Some(provenance),
        }],
    };
    let mut other = region.clone();
    other.fraction = 0.4;
    let interface = ProcessInterfaceCoverage {
        occurrence_id,
        definition_id,
        provenance,
        region_indices: [0, 1],
        axis: 0,
        coordinate_mm: 3.0,
        thickness_mm: 0.45,
        bonding_overlap_mm: 0.225,
        area_mm2: 1.5975,
        centerlines_mm: vec![[[3.0, 1.225], [3.0, 4.775]]],
        endpoint_bonds: vec![[
            ProcessEndpointBond::Wall {
                wall_segment_mm: [[1.0, 1.0], [5.0, 1.0]],
            },
            ProcessEndpointBond::Wall {
                wall_segment_mm: [[1.0, 5.0], [5.0, 5.0]],
            },
        ]],
    };
    let template = plan.layers[0].clone();
    plan.layers = (0..4)
        .map(|index| {
            let mut layer = template.clone();
            layer.index = index;
            layer.hatch_course = index;
            layer.lower_z_mm = f64::from(index) * 0.1;
            layer.z_mm = f64::from(index + 1) * 0.1;
            layer.height_mm = 0.1;
            layer.section_z_mm = (layer.lower_z_mm + layer.z_mm) * 0.5;
            layer.region_coverage.process_regions = vec![region.clone(), other.clone()];
            layer.region_coverage.process_interfaces = vec![interface.clone()];
            layer.paths = vec![DepositionPath {
                material_domain: None,
                kind: DepositionKind::SeparatorWall,
                owner: None,
                width: WidthProfile::Constant { width_mm: 0.45 },
                physical_z_mm: [layer.lower_z_mm, layer.z_mm],
                points_mm: vec![[3.0, 1.225, layer.z_mm], [3.0, 4.775, layer.z_mm]],
                arcs: Vec::new(),
                exposed: false,
                connectors: Vec::new(),
                overhangs: Vec::new(),
                ams_slot: None,
            }];
            layer
        })
        .collect();
    // Effective region identity is preserved while terminal table indices move.
    plan.layers[3].region_coverage.process_regions.swap(0, 1);
    plan.layers[3].region_coverage.process_interfaces[0].region_indices = [1, 0];
    plan.layers[3].paths.push(DepositionPath {
        material_domain: None,
        kind: DepositionKind::SparseFill,
        owner: Some(DepositionOwner::Regional { region_index: 1 }),
        width: WidthProfile::Constant { width_mm: 0.45 },
        physical_z_mm: [0.1, 0.4],
        points_mm: vec![[1.0, 3.0, 0.4], [2.775, 3.0, 0.4]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    plan.sparse_bands = vec![SparseBandDecision {
        landing_aligned: false,
        first_layer: 1,
        last_layer: 3,
        owner: Some(DepositionOwner::Regional { region_index: 1 }),
        disposition: SparseBandDisposition::Combined,
    }];
    let cancel = AtomicBool::new(false);
    let contact = |plan: &NormalizedPrintPlan| {
        interfaces::deferred_sparse_contact(
            plan,
            1,
            &plan.layers[1].region_coverage.process_interfaces[0],
            0,
            &mut 0,
            &cancel,
        )
    };
    assert!(
        contact(&plan).unwrap(),
        "strict .025mm nominal inner-core margin"
    );
    interfaces::verify_earlier_fine_paths(
        &plan,
        1,
        &intent.recipe,
        &mut 0,
        &mut crate::planner::support::AnchorWorkspace::default(),
        &cancel,
    )
    .unwrap();
    let mut future_only = plan.clone();
    future_only.layers[0].paths.clear();
    assert!(contact(&future_only).unwrap(), "eventual bond still exists");
    assert!(
        interfaces::verify_earlier_fine_paths(
            &future_only,
            1,
            &intent.recipe,
            &mut 0,
            &mut crate::planner::support::AnchorWorkspace::default(),
            &cancel
        )
        .is_err(),
        "future coarse deposition cannot support an earlier fine wall"
    );
    for mutation in 0..6 {
        let mut broken = plan.clone();
        match mutation {
            0 => broken.layers[3].paths[1].physical_z_mm[0] = 0.11,
            1 => broken.layers[2].region_coverage.process_regions[0].fraction = 0.3,
            2 => {
                broken.layers[3].region_coverage.process_regions[1].contributions[0].occurrence_id =
                    OccurrenceId::new(2).unwrap()
            }
            3 => broken.layers[3].paths[1].points_mm[1][0] = 2.5,
            4 => {
                // Preserve a contiguous .3mm band but make one fine interval
                // .15mm: its core is only tangent to the coarse core.
                broken.layers[1].z_mm = 0.15;
                broken.layers[1].height_mm = 0.05;
                broken.layers[1].section_z_mm = 0.125;
                broken.layers[1].paths[0].physical_z_mm = [0.1, 0.15];
                for point in &mut broken.layers[1].paths[0].points_mm {
                    point[2] = 0.15;
                }
                broken.layers[2].lower_z_mm = 0.15;
                broken.layers[2].z_mm = 0.3;
                broken.layers[2].height_mm = 0.15;
                broken.layers[2].section_z_mm = 0.225;
                broken.layers[2].paths[0].physical_z_mm = [0.15, 0.3];
                for point in &mut broken.layers[2].paths[0].points_mm {
                    point[2] = 0.3;
                }
            }
            _ => broken.layers[3].paths[1].width = WidthProfile::Constant { width_mm: 0.3 },
        }
        assert!(
            !contact(&broken).unwrap_or(false),
            "broken full-height/core/source bond {mutation}"
        );
    }
    // Insert a positive nominal end interval without changing the combined
    // physical extent or any XY/source witness. XYZ6 has no guaranteed vertical
    // interior for this tiny interval, so nominal containment alone cannot bond.
    let mut tiny_end = plan.clone();
    let mut tiny = tiny_end.layers[1].clone();
    tiny.z_mm = tiny.lower_z_mm.next_up();
    tiny.height_mm = tiny.z_mm - tiny.lower_z_mm;
    tiny.section_z_mm = tiny.lower_z_mm;
    tiny.paths[0].physical_z_mm = [tiny.lower_z_mm, tiny.z_mm];
    for point in &mut tiny.paths[0].points_mm {
        point[2] = tiny.z_mm;
    }
    tiny_end.layers[1].lower_z_mm = tiny.z_mm;
    tiny_end.layers[1].paths[0].physical_z_mm[0] = tiny.z_mm;
    tiny_end.layers.insert(1, tiny);
    for (index, layer) in tiny_end.layers.iter_mut().enumerate() {
        layer.index = index as u32;
        layer.hatch_course = index as u32;
    }
    tiny_end.sparse_bands[0].last_layer = 4;
    let interval = [tiny_end.layers[1].lower_z_mm, tiny_end.layers[1].z_mm];
    assert!(
        interval[0] < interval[1],
        "nominal interval is strictly positive"
    );
    let inner = program_coordinates::project_xyz6_bead_inner_height_mm(interval).unwrap();
    assert!(inner[0] >= inner[1], "no guaranteed XYZ6 vertical interior");
    assert!(
        !contact(&tiny_end).unwrap(),
        "tiny end interval cannot borrow outer-hull overlap"
    );
}

#[test]
fn emitted_top_skin_touching_fractional_separator_boundary_is_not_longitudinal_overlap() {
    use spiling_contracts::geometry::{DefinitionId, OccurrenceId};
    use spiling_contracts::process::{ProcessLayerId, ProcessOperationId, ProcessProvenance};
    let (mut intent, mut plan) = fixture();
    intent.recipe.layer_height_mm = 0.1;
    intent.recipe.bead_width_mm = 0.45;
    intent.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    intent.recipe.top_skin_axis = RectilinearAxisPolicy::Y;
    let start_y = 1.224_999_950_008_16;
    let end_y = 4.775;
    let occurrence_id = OccurrenceId::new(1).unwrap();
    let definition_id = DefinitionId::from_source_sha256(&[9; 32]);
    let provenance = ProcessProvenance {
        layer_id: ProcessLayerId::new(1).unwrap(),
        operation_id: ProcessOperationId::new(1).unwrap(),
    };
    let interface = ProcessInterfaceCoverage {
        occurrence_id,
        definition_id: definition_id.clone(),
        provenance,
        region_indices: [0, 1],
        axis: 0,
        coordinate_mm: 3.0,
        thickness_mm: 0.45,
        bonding_overlap_mm: 0.225,
        area_mm2: 0.45 * (end_y - start_y),
        centerlines_mm: vec![[[3.0, start_y], [3.0, end_y]]],
        endpoint_bonds: vec![[
            ProcessEndpointBond::Wall {
                wall_segment_mm: [[1.0, 1.0], [5.0, 1.0]],
            },
            ProcessEndpointBond::Wall {
                wall_segment_mm: [[1.0, 5.0], [5.0, 5.0]],
            },
        ]],
    };
    for layer in &mut plan.layers {
        layer.lower_z_mm = f64::from(layer.index) * 0.1;
        layer.z_mm = f64::from(layer.index + 1) * 0.1;
        layer.height_mm = 0.1;
        layer.section_z_mm = (layer.lower_z_mm + layer.z_mm) * 0.5;
        layer.paths = vec![DepositionPath {
            material_domain: None,
            kind: DepositionKind::Perimeter,
            owner: Some(DepositionOwner::Wall),
            width: WidthProfile::Constant { width_mm: 0.45 },
            physical_z_mm: [layer.lower_z_mm, layer.z_mm],
            points_mm: vec![
                [1.0, 1.0, layer.z_mm],
                [5.0, 1.0, layer.z_mm],
                [5.0, 5.0, layer.z_mm],
                [1.0, 5.0, layer.z_mm],
                [1.0, 1.0, layer.z_mm],
            ],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        }];
    }
    // The lower separator anchor is actual earlier deposition, not a future
    // fill or a synthetic declared band. Keep its explicit closed traversal.
    plan.layers[0].paths.push(DepositionPath {
        material_domain: None,
        kind: DepositionKind::Perimeter,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 0.45 },
        physical_z_mm: [0.0, 0.1],
        points_mm: vec![[3.0, 1.0, 0.1], [3.0, 5.0, 0.1], [3.0, 1.0, 0.1]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    plan.layers[0].paths.push(DepositionPath {
        material_domain: None,
        kind: DepositionKind::SolidFill,
        owner: None,
        width: WidthProfile::Constant { width_mm: 0.45 },
        physical_z_mm: [0.0, 0.1],
        points_mm: vec![[1.0, 3.0, 0.1], [5.0, 3.0, 0.1]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    let fine = &mut plan.layers[1];
    fine.paths.extend([
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::TopSkin,
            owner: Some(DepositionOwner::MandatorySkin {
                skin: ProcessSkinKind::TopSkin,
            }),
            width: WidthProfile::Constant { width_mm: 0.45 },
            physical_z_mm: [0.1, 0.2],
            points_mm: vec![[3.0, 1.0, 0.2], [3.0, start_y, 0.2]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        },
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::SeparatorWall,
            owner: None,
            width: WidthProfile::Constant { width_mm: 0.45 },
            physical_z_mm: [0.1, 0.2],
            points_mm: vec![[3.0, start_y, 0.2], [3.0, end_y, 0.2]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        },
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::SparseFill,
            owner: Some(DepositionOwner::Regional { region_index: 0 }),
            width: WidthProfile::Constant { width_mm: 0.45 },
            physical_z_mm: [0.1, 0.2],
            points_mm: vec![[1.225, 3.0, 0.2], [2.775, 3.0, 0.2]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        },
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::SparseFill,
            owner: Some(DepositionOwner::Regional { region_index: 1 }),
            width: WidthProfile::Constant { width_mm: 0.45 },
            physical_z_mm: [0.1, 0.2],
            points_mm: vec![[3.225, 3.0, 0.2], [4.775, 3.0, 0.2]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        },
    ]);
    fine.region_coverage.process_regions = [0.2, 0.4]
        .map(|fraction| ProcessRegionCoverage {
            functional_solid_zone: None,
            material_domain: None,
            area_mm2: 4.0,
            fraction,
            contributions: vec![ProcessRegionContribution {
                occurrence_id,
                definition_id: definition_id.clone(),
                provenance: None,
            }],
        })
        .to_vec();
    fine.region_coverage.separator_area_mm2 = interface.area_mm2;
    fine.region_coverage.top_skin_area_mm2 = 0.5;
    fine.region_coverage.sparse_interior_area_mm2 = 8.0;
    fine.region_coverage.intentional_void_area_mm2 = 5.6;
    fine.region_coverage.wall_area_mm2 = 16.0 - 8.0 - 0.5 - interface.area_mm2;
    fine.region_coverage.process_interfaces = vec![interface];
    plan.process_resolution = vec![ProcessRegionResolution {
        occurrence_id,
        definition_id,
        provenance,
        status: ProcessRegionStatus::Applied,
    }];
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
    let actual_touch = project_xyz6_coordinate_mm(start_y).unwrap();
    assert!(
        actual_touch > start_y,
        "raw/XYZ6 mixing would invent a positive overlap"
    );
    // Both mutations still match newly emitted bytes. Admission must therefore
    // distinguish projected tangency from actual longitudinal ownership.
    for intrusion in [0.001, 0.01] {
        let mut overlapping = plan.clone();
        let path = overlapping.layers[1]
            .paths
            .iter_mut()
            .find(|path| path.kind == DepositionKind::TopSkin)
            .unwrap();
        let endpoint = path
            .points_mm
            .iter_mut()
            .max_by(|a, b| a[1].total_cmp(&b[1]))
            .unwrap();
        endpoint[1] = start_y + intrusion;
        refresh_volumes(&intent, &mut overlapping);
        let changed_program = emit_text(&overlapping, &intent, &cancel).unwrap();
        let error = verify(&changed_program, &overlapping, &intent, &cancel).unwrap_err();
        assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);
        assert!(
            error
                .message
                .contains("mandatory skin/Bridge duplicates longitudinal separator ownership")
        );
    }
}

#[test]
fn affected_fine_regional_rows_require_actual_support_or_genuine_bounded_bridge() {
    let (mut intent, mut plan) = fixture();
    intent.recipe.infill_fraction = 0.2;
    let following = &mut plan.layers[1];
    following.paths[0].kind = DepositionKind::Bridge;
    following.paths[0].owner = Some(DepositionOwner::Regional { region_index: 0 });
    following.paths[0].points_mm = vec![[2.0, 2.0, 2.0], [2.0, 5.0, 2.0]];
    following.region_coverage.wall_area_mm2 = 0.0;
    following.region_coverage.sparse_interior_area_mm2 = 16.0;
    following.region_coverage.intentional_void_area_mm2 = 12.8;
    following.region_coverage.process_regions = vec![ProcessRegionCoverage {
        functional_solid_zone: None,
        material_domain: None,
        area_mm2: 16.0,
        fraction: 0.2,
        contributions: vec![],
    }];
    let cancel = AtomicBool::new(false);
    let check = |intent: &ManufacturingIntent, mut plan: NormalizedPrintPlan| {
        refresh_volumes(intent, &mut plan);
        // Establish actual-byte/path correspondence first. Exercise the
        // affected-landing consumer directly without inventing a Combined band.
        let program = emit_text(&plan, intent, &cancel).unwrap();
        verify(&program, &plan, intent, &cancel).unwrap();
        interfaces::verify_earlier_fine_paths(
            &plan,
            1,
            &intent.recipe,
            &mut 0,
            &mut crate::planner::support::AnchorWorkspace::default(),
            &cancel,
        )
    };
    check(&intent, plan.clone()).unwrap();
    let mut mislabeled = plan.clone();
    mislabeled.layers[1].paths[0].kind = DepositionKind::SparseFill;
    assert!(
        check(&intent, mislabeled).is_err(),
        "ordinary row cannot hide a genuine lower gap"
    );
    let mut fully_supported = plan.clone();
    fully_supported.layers[1].paths[0].points_mm = vec![[2.0, 2.0, 2.0], [2.0, 2.25, 2.0]];
    assert!(
        check(&intent, fully_supported).is_err(),
        "Bridge must have a genuine bounded span"
    );
    let mut no_anchors = plan.clone();
    for path in &mut no_anchors.layers[0].paths {
        for point in &mut path.points_mm {
            point[0] += 40.0;
        }
    }
    assert!(
        check(&intent, no_anchors).is_err(),
        "actual immediate-prior anchors are mandatory"
    );
    let mut too_short = intent.clone();
    too_short.recipe.process.max_bridge_span_mm = 0.25;
    assert!(
        check(&too_short, plan).is_err(),
        "actual span must meet explicit bridge limit"
    );
}

fn skin_fit_box(x: [f64; 2], y: [f64; 2]) -> DiaphragmPolygonMm {
    DiaphragmPolygonMm {
        outer: vec![
            [x[0], y[0]],
            [x[1], y[0]],
            [x[1], y[1]],
            [x[0], y[1]],
            [x[0], y[0]],
        ],
        holes: Vec::new(),
    }
}

fn minimum_skin_fixture() -> (ManufacturingIntent, NormalizedPrintPlan) {
    use spiling_contracts::geometry::{DefinitionId, OccurrenceId};
    let (mut intent, mut plan) = fixture();
    intent.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    intent.recipe.top_skin_axis = RectilinearAxisPolicy::X;
    plan.layers.truncate(1);
    let layer = &mut plan.layers[0];
    let region = ProcessRegionCoverage {
        functional_solid_zone: None,
        material_domain: None,
        area_mm2: 15.98,
        fraction: 1.0,
        contributions: vec![ProcessRegionContribution {
            occurrence_id: OccurrenceId::new(1).unwrap(),
            definition_id: DefinitionId::from_source_sha256(&[13; 32]),
            provenance: None,
        }],
    };
    let fit = SkinCommandFit {
        required_mm: [[2.0, 2.0, 1.0], [2.01, 2.0, 1.0]],
        fitted_mm: [[2.0, 2.0, 1.0], [2.022, 2.0, 1.0]],
    };
    layer.paths = vec![DepositionPath {
        material_domain: None,
        kind: DepositionKind::BottomSkin,
        owner: Some(DepositionOwner::MandatorySkin {
            skin: ProcessSkinKind::BottomSkin,
        }),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: fit.fitted_mm.to_vec(),
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    }];
    layer.skin_command_fits = vec![SkinCommandFitDomain {
        region_index: 0,
        region: region.clone(),
        skin: ProcessSkinKind::BottomSkin,
        regional: vec![skin_fit_box([2.01, 5.0], [0.0, 4.0])],
        mandatory: vec![skin_fit_box([2.0, 2.01], [1.0, 3.0])],
        source_owner: vec![skin_fit_box([1.0, 5.0], [0.0, 4.0])],
        fits: vec![fit],
    }];
    layer.region_coverage.wall_area_mm2 = 0.0;
    layer.region_coverage.bottom_skin_area_mm2 = 0.02;
    layer.region_coverage.solid_interior_area_mm2 = 15.98;
    layer.region_coverage.process_regions = vec![region];
    refresh_volumes(&intent, &mut plan);
    (intent, plan)
}

fn replay_skin_fit(
    intent: &ManufacturingIntent,
    mut plan: NormalizedPrintPlan,
) -> Result<VerificationReport, ManufacturingError> {
    let cancel = AtomicBool::new(false);
    refresh_volumes(intent, &mut plan);
    let program = emit_text(&plan, intent, &cancel)?;
    verify(&program, &plan, intent, &cancel)
}

#[test]
fn minimum_skin_command_preserves_required_material_and_replays_actual_extra_volume() {
    let (intent, mut plan) = minimum_skin_fixture();
    // Independent circular-bead numeric golden: E = commanded length / 4.
    let program =
        "G21\nG90\nM82\nG92 E0\nM106 S0\nG0 X2 Y2 Z1 F1200\nG1 X2.022 Y2 Z1 E0.005500 F600\n";
    let report = verify(program, &plan, &intent, &AtomicBool::new(false)).unwrap();
    assert!((report.deposited_volume_mm3 - 0.022 * std::f64::consts::PI / 4.0).abs() < 1e-12);
    assert!(report.deposited_volume_mm3 > 0.01 * std::f64::consts::PI / 4.0);
    assert_eq!(plan.layers[0].region_coverage.bottom_skin_area_mm2, 0.02);
    plan.layers[0].paths[0].points_mm.reverse();
    replay_skin_fit(&intent, plan).unwrap();
}

#[test]
fn minimum_skin_replay_rejects_lost_requirement_holes_winner_escape_and_missing_construction() {
    let (intent, plan) = minimum_skin_fixture();
    for mutation in 0..8 {
        let mut bad = plan.clone();
        let layer = &mut bad.layers[0];
        match mutation {
            0 => layer.skin_command_fits[0].fits[0].required_mm[0][0] = 2.001,
            1 => layer.skin_command_fits[0].source_owner[0]
                .holes
                .push(skin_fit_box([2.015, 2.016], [1.5, 2.5]).outer),
            2 => layer.skin_command_fits[0].regional = vec![skin_fit_box([2.015, 5.0], [0.0, 4.0])],
            3 => {
                layer.paths[0].points_mm[0][0] += 0.001;
                layer.paths[0].points_mm[1][0] += 0.001;
            }
            4 => layer.skin_command_fits[0].region_index = 1,
            5 => layer.paths[0].owner = Some(DepositionOwner::Regional { region_index: 0 }),
            6 => {
                layer.skin_command_fits[0].fits[0].fitted_mm[1][0] = 2.03;
                layer.paths[0].points_mm[1][0] = 2.03;
            }
            7 => {
                layer.region_coverage.process_regions[0].area_mm2 = 7.99;
                layer.skin_command_fits[0].region =
                    layer.region_coverage.process_regions[0].clone();
                let mut other = layer.region_coverage.process_regions[0].clone();
                other.contributions[0].occurrence_id =
                    spiling_contracts::geometry::OccurrenceId::new(2).unwrap();
                layer.region_coverage.process_regions.push(other);
                layer.skin_command_fits[0].region_index = 1;
            }
            _ => unreachable!(),
        }
        assert!(
            replay_skin_fit(&intent, bad).is_err(),
            "minimum-command construction must not authorize lost skin, void/winner escape or a missing actual stroke: {mutation}"
        );
    }
}

#[test]
fn minimum_skin_replay_rejects_duplicate_witnesses_and_positive_collinear_extrusion() {
    let (intent, plan) = minimum_skin_fixture();
    let mut repeated = plan.clone();
    let fit = repeated.layers[0].skin_command_fits[0].fits[0].clone();
    repeated.layers[0].skin_command_fits[0].fits.push(fit);
    assert!(replay_skin_fit(&intent, repeated).is_err());
    let mut duplicate = plan.clone();
    let mut other = duplicate.layers[0].paths[0].clone();
    other.kind = DepositionKind::SolidFill;
    other.owner = Some(DepositionOwner::Regional { region_index: 0 });
    other.points_mm = vec![[2.015, 2.0, 1.0], [2.035003, 2.0, 1.0]];
    duplicate.layers[0].paths.push(other);
    let failure = replay_skin_fit(&intent, duplicate).unwrap_err();
    assert!(
        failure
            .message
            .contains("duplicates positive collinear commanded extrusion"),
        "{failure:?}"
    );
}

#[test]
fn fitted_skin_bridge_still_requires_genuine_direct_lower_anchors_and_bounded_span() {
    let (intent, mut plan) = minimum_skin_fixture();
    let mut upper = plan.layers[0].clone();
    upper.index = 1;
    upper.hatch_course = 1;
    upper.lower_z_mm = 1.0;
    upper.z_mm = 2.0;
    upper.section_z_mm = 1.5;
    let domain = &mut upper.skin_command_fits[0];
    domain.mandatory = vec![skin_fit_box([4.0, 4.01], [1.0, 3.0])];
    domain.regional = vec![
        skin_fit_box([1.0, 4.0], [0.0, 4.0]),
        skin_fit_box([4.01, 9.0], [0.0, 4.0]),
    ];
    domain.source_owner = vec![skin_fit_box([1.0, 9.0], [0.0, 4.0])];
    domain.fits[0] = SkinCommandFit {
        required_mm: [[4.0, 2.0, 2.0], [4.01, 2.0, 2.0]],
        fitted_mm: [[4.0, 2.0, 2.0], [4.020003, 2.0, 2.0]],
    };
    upper.paths[0].kind = DepositionKind::Bridge;
    upper.paths[0].physical_z_mm = [1.0, 2.0];
    upper.paths[0].points_mm = vec![[2.0, 2.0, 2.0], [6.0, 2.0, 2.0]];
    let lower = &mut plan.layers[0];
    lower.skin_command_fits.clear();
    lower.paths[0].kind = DepositionKind::SolidFill;
    lower.paths[0].owner = Some(DepositionOwner::Regional { region_index: 0 });
    lower.paths[0].points_mm = vec![[2.0, 2.0, 1.0], [2.1, 2.0, 1.0]];
    let mut right = lower.paths[0].clone();
    right.points_mm = vec![[5.9, 2.0, 1.0], [6.0, 2.0, 1.0]];
    lower.paths.push(right);
    plan.layers.push(upper);
    replay_skin_fit(&intent, plan.clone()).unwrap();
    let mut supported = plan.clone();
    supported.layers[0].paths[0].points_mm[1][0] = 6.0;
    supported.layers[0].paths.pop();
    assert!(
        replay_skin_fit(&intent, supported).is_err(),
        "a fit does not excuse a false Bridge label"
    );
    let mut floating = plan.clone();
    for path in &mut floating.layers[0].paths {
        for point in &mut path.points_mm {
            point[1] = 40.0;
        }
    }
    assert!(
        replay_skin_fit(&intent, floating).is_err(),
        "a fit is never lower-anchor authority"
    );
    let mut short_span = intent.clone();
    short_span.recipe.process.max_bridge_span_mm = 1.0;
    assert!(
        replay_skin_fit(&short_span, plan).is_err(),
        "a fit never relaxes maximum bridge span"
    );
}

#[test]
fn ordinary_fitted_skin_uses_actual_lower_strokes_not_source_material_as_support() {
    let (intent, mut plan) = minimum_skin_fixture();
    let mut upper = plan.layers[0].clone();
    upper.index = 1;
    upper.hatch_course = 1;
    upper.lower_z_mm = 1.0;
    upper.z_mm = 2.0;
    upper.section_z_mm = 1.5;
    upper.paths[0].physical_z_mm = [1.0, 2.0];
    for point in &mut upper.paths[0].points_mm {
        point[2] = 2.0;
    }
    let fit = &mut upper.skin_command_fits[0].fits[0];
    for point in fit.required_mm.iter_mut().chain(&mut fit.fitted_mm) {
        point[2] = 2.0;
    }
    plan.layers[0].skin_command_fits.clear();
    plan.layers[0].paths[0].kind = DepositionKind::SolidFill;
    plan.layers[0].paths[0].owner = Some(DepositionOwner::Regional { region_index: 0 });
    plan.layers.push(upper);
    replay_skin_fit(&intent, plan.clone()).unwrap();
    for point in &mut plan.layers[0].paths[0].points_mm {
        point[1] = 40.0;
    }
    assert!(
        replay_skin_fit(&intent, plan).is_err(),
        "captured source material cannot replace an earlier deposited anchor"
    );
}

#[test]
fn projected_skin_just_below_command_minimum_still_receives_complete_fitted_material() {
    let (intent, mut plan) = minimum_skin_fixture();
    let layer = &mut plan.layers[0];
    let domain = &mut layer.skin_command_fits[0];
    domain.fits[0] = SkinCommandFit {
        required_mm: [[4.0, 2.0, 1.0], [4.019, 2.0, 1.0]],
        fitted_mm: [[4.0, 2.0, 1.0], [4.022, 2.0, 1.0]],
    };
    domain.mandatory = vec![skin_fit_box([4.0, 4.019], [1.0, 3.0])];
    domain.regional = vec![skin_fit_box([4.019, 9.0], [0.0, 4.0])];
    domain.source_owner = vec![skin_fit_box([1.0, 9.0], [0.0, 4.0])];
    layer.paths[0].points_mm = domain.fits[0].fitted_mm.to_vec();
    layer.region_coverage.bottom_skin_area_mm2 = 0.038;
    layer.region_coverage.solid_interior_area_mm2 = 15.962;
    layer.region_coverage.process_regions[0].area_mm2 = 15.962;
    domain.region = layer.region_coverage.process_regions[0].clone();
    let required = domain.fits[0].required_mm;
    let a = project_xyz6_point_mm(required[0]).unwrap();
    let b = project_xyz6_point_mm(required[1]).unwrap();
    assert!((b[0] - a[0]).abs() < program_coordinates::MIN_DEPOSITION_COMMAND_MM);
    let mut unfitted = plan.clone();
    unfitted.layers[0].skin_command_fits.clear();
    unfitted.layers[0].paths[0].points_mm = required.to_vec();
    assert!(
        replay_skin_fit(&intent, unfitted).is_err(),
        "the original projected stroke must still fail the unchanged command minimum"
    );
    replay_skin_fit(&intent, plan).unwrap();
}

#[test]
fn minimum_skin_replay_rejects_off_lattice_rows_inside_unchanged_captured_masks() {
    let (intent, mut plan) = minimum_skin_fixture();
    let layer = &mut plan.layers[0];
    let fit = &mut layer.skin_command_fits[0].fits[0];
    // The rectangle's centered three-row lattice includes Y=2, not Y=2.001.
    // Required material, added corridor and source masks all still contain the
    // shifted interval; only the independent authored-phase proof can veto it.
    for point in fit.required_mm.iter_mut().chain(&mut fit.fitted_mm) {
        point[1] += 0.001;
    }
    for point in &mut layer.paths[0].points_mm {
        point[1] += 0.001;
    }
    assert!(
        replay_skin_fit(&intent, plan).is_err(),
        "jointly shifting the requirement, fit and actual construction must not invent a new hatch phase"
    );
}

#[test]
fn minimum_skin_projects_the_authored_slanted_interval_but_rechecks_actual_source_ownership() {
    let (intent, mut plan) = minimum_skin_fixture();
    let row = 2.0004;
    // A steep slant: a sub-step row offset moves its boundary well beyond
    // the lateral command budget.
    let y = [row - 0.02, row + 0.02];
    let layer = &mut plan.layers[0];
    let domain = &mut layer.skin_command_fits[0];
    domain.mandatory = vec![DiaphragmPolygonMm {
        outer: vec![
            [1.4, y[0]],
            [1.41, y[0]],
            [2.61, y[1]],
            [2.6, y[1]],
            [1.4, y[0]],
        ],
        holes: Vec::new(),
    }];
    domain.regional = vec![DiaphragmPolygonMm {
        outer: vec![
            [1.41, y[0]],
            [5.0, y[0]],
            [5.0, y[1]],
            [2.61, y[1]],
            [1.41, y[0]],
        ],
        holes: Vec::new(),
    }];
    let fit = &mut domain.fits[0];
    for point in fit.required_mm.iter_mut().chain(&mut fit.fitted_mm) {
        point[1] = row;
    }
    for point in &mut layer.paths[0].points_mm {
        point[1] = row;
    }
    layer.region_coverage.bottom_skin_area_mm2 = 0.0004;
    layer.region_coverage.solid_interior_area_mm2 = 15.9996;
    layer.region_coverage.process_regions[0].area_mm2 = 15.9996;
    domain.region = layer.region_coverage.process_regions[0].clone();
    // Q(Y) is below the authored row: re-sectioning the slanted mandatory
    // mask there loses a micron from Q(required), despite correct projection.
    replay_skin_fit(&intent, plan.clone()).unwrap();
    let source = &mut plan.layers[0].skin_command_fits[0].source_owner;
    *source = vec![DiaphragmPolygonMm {
        outer: vec![
            [1.0, y[0]],
            [1.426, y[0]],
            [2.626, y[1]],
            [1.0, y[1]],
            [1.0, y[0]],
        ],
        holes: Vec::new(),
    }];
    assert!(
        replay_skin_fit(&intent, plan).is_err(),
        "authored classification projection cannot authorize escape from the independently evaluated actual source row"
    );
}

fn mixed_skin_fixture() -> (ManufacturingIntent, NormalizedPrintPlan) {
    let (mut intent, mut plan) = fixture();
    intent.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    let row = 2.0004;
    let y = [row - 0.2, row + 0.2];
    let boundary = 3.4 + (row - y[0]) * (4.6 - 3.4) / (y[1] - y[0]);
    plan.layers[0].paths = [[2.0, 2.1], [5.9, 6.0]]
        .into_iter()
        .map(|x| DepositionPath {
            material_domain: None,
            kind: DepositionKind::SolidFill,
            owner: None,
            width: WidthProfile::Constant { width_mm: 1.0 },
            physical_z_mm: [0.0, 1.0],
            points_mm: vec![[x[0], row, 1.0], [x[1], row, 1.0]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        })
        .collect();
    let layer = &mut plan.layers[1];
    layer.paths = vec![DepositionPath {
        material_domain: None,
        kind: DepositionKind::Bridge,
        owner: Some(DepositionOwner::RegionalSkinBridge {
            region_index: 0,
            skin: ProcessSkinKind::BottomSkin,
            skin_first: false,
        }),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [1.0, 2.0],
        points_mm: vec![[2.0, row, 2.0], [boundary, row, 2.0], [5.4, row, 2.0]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    }];
    layer.region_coverage.wall_area_mm2 = 14.0;
    layer.region_coverage.bottom_skin_area_mm2 = 1.2;
    layer.region_coverage.solid_interior_area_mm2 = 0.8;
    layer.region_coverage.process_regions = vec![ProcessRegionCoverage {
        functional_solid_zone: None,
        material_domain: None,
        area_mm2: 0.8,
        fraction: 1.0,
        contributions: Vec::new(),
    }];
    layer.region_coverage.skin_bridge_domains = vec![SkinBridgeDomain {
        region_index: 0,
        skin: ProcessSkinKind::BottomSkin,
        regional: vec![DiaphragmPolygonMm {
            outer: vec![
                [2.0, y[0]],
                [3.4, y[0]],
                [4.6, y[1]],
                [2.0, y[1]],
                [2.0, y[0]],
            ],
            holes: Vec::new(),
        }],
        mandatory: vec![DiaphragmPolygonMm {
            outer: vec![
                [3.4, y[0]],
                [7.0, y[0]],
                [7.0, y[1]],
                [4.6, y[1]],
                [3.4, y[0]],
            ],
            holes: Vec::new(),
        }],
        source_owner: vec![skin_fit_box([1.0, 8.0], [0.0, 4.0])],
    }];
    refresh_volumes(&intent, &mut plan);
    (intent, plan)
}

#[test]
fn mixed_skin_projects_original_classified_intervals_without_rehatching_the_rounded_row() {
    let (intent, plan) = mixed_skin_fixture();
    // Q(Y) is below the authored row. Re-sectioning these original slanted
    // masks at Q(Y) moves their shared boundary to Q(X)=3.999999, although
    // the complete captured regional interval correctly projects to [2, 4].
    replay_skin_fit(&intent, plan.clone()).unwrap();
    let mut reversed = plan.clone();
    reversed.layers[1].paths[0].reverse();
    replay_skin_fit(&intent, reversed).unwrap();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let alternate = program.replacen("Y2.000 ", "Y2.001 ", 1);
    assert_ne!(alternate, program);
    assert!(
        verify(&alternate, &plan, &intent, &cancel).is_err(),
        "captured-row projection never authorizes an alternate actual XYZ6 neighbor"
    );
    let mut escaped = plan;
    let row = escaped.layers[1].paths[0].points_mm[0][1];
    let y = [row - 0.2, row + 0.2];
    escaped.layers[1].region_coverage.skin_bridge_domains[0].source_owner =
        vec![DiaphragmPolygonMm {
            outer: vec![
                [1.0, y[0]],
                [4.8, y[0]],
                [6.0, y[1]],
                [1.0, y[1]],
                [1.0, y[0]],
            ],
            holes: Vec::new(),
        }];
    assert!(
        replay_skin_fit(&intent, escaped).is_err(),
        "physical source confinement must still use the actual emitted row, not its authored preimage"
    );
}

#[test]
fn mixed_skin_replay_keeps_complete_regional_rows_mandatory_masks_and_direct_lower_anchors() {
    let (intent, plan) = mixed_skin_fixture();
    for mutation in 0..7 {
        let mut bad = plan.clone();
        match mutation {
            0 => bad.layers[1].paths[0].points_mm[0][0] = 2.01,
            1 => bad.layers[1].region_coverage.skin_bridge_domains[0].mandatory[0]
                .holes
                .push(skin_fit_box([4.5, 4.6], [1.9, 2.1]).outer),
            2 => bad.layers[1].region_coverage.skin_bridge_domains[0].source_owner[0]
                .holes
                .push(skin_fit_box([3.0, 3.1], [1.9, 2.1]).outer),
            3 => {
                for path in &mut bad.layers[0].paths {
                    for point in &mut path.points_mm {
                        point[1] = 40.0;
                    }
                }
            }
            4 => bad.layers[1].paths[0].points_mm[2][0] += 0.05,
            5 => bad.layers[1].paths[0].points_mm[1][1] += 0.0000001,
            6 => {
                for point in &mut bad.layers[1].paths[0].points_mm {
                    point[2] += 0.0000001;
                }
            }
            _ => unreachable!(),
        }
        assert!(
            replay_skin_fit(&intent, bad).is_err(),
            "authored-row projection must not excuse missing material, holes, changed raw row/height or false anchors: {mutation}"
        );
    }
    let mut wrong_axis = intent.clone();
    wrong_axis.recipe.rectilinear_axis = RectilinearAxisPolicy::Y;
    assert!(
        replay_skin_fit(&wrong_axis, plan).is_err(),
        "a mixed regional row must retain its declared authored hatch axis"
    );
}

fn fixed_dual_fixture() -> (ManufacturingIntent, NormalizedPrintPlan) {
    let (numeric, mut plan) = fixture();
    let mut intent: ManufacturingIntent = serde_json::from_slice(include_bytes!(
        "../../../../fixtures/manufacturing/fixed-dual.intent.json"
    ))
    .unwrap();
    intent.recipe = numeric.recipe;
    intent.printer.nozzle_diameter_mm = numeric.printer.nozzle_diameter_mm;
    intent.printer.deposition_limits = numeric.printer.deposition_limits;
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    for tool in &mut job.tools {
        tool.nozzle_diameter_mm = intent.printer.nozzle_diameter_mm;
        tool.deposition_limits = intent.printer.deposition_limits;
        tool.filament_diameter_mm = intent.recipe.filament_diameter_mm;
        tool.waste_bead_width_mm = intent.recipe.bead_width_mm;
    }
    for layer in &mut plan.layers {
        for path in &mut layer.paths {
            for point in &mut path.points_mm {
                point[0] += 20.0;
                point[1] += 20.0;
            }
        }
        let mut second = layer.paths.clone();
        for path in &mut second {
            for point in &mut path.points_mm {
                point[0] += 100.0;
            }
        }
        layer.paths.extend(second);
        layer.region_coverage.section_area_mm2 *= 2.0;
        layer.region_coverage.source_section_area_mm2 *= 2.0;
        layer.region_coverage.wall_area_mm2 *= 2.0;
    }
    refresh_volumes(&intent, &mut plan);
    plan.native_geometry.height_analysis_count = 2;
    plan.native_geometry.slab_count = 4;
    plan.routing_tool_orders = vec![[0, 1]; plan.layers.len()];
    crate::realization::canonicalize(&mut plan, &intent, &AtomicBool::new(false)).unwrap();
    (intent, plan)
}

#[test]
fn same_formulation_keeps_independent_explicit_tool_ownership_in_actual_replay() {
    let (mut intent, mut plan) = fixed_dual_fixture();
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    job.tools[1].material = job.tools[0].material.clone();
    for (index, assignment) in job.assignments.iter_mut().enumerate() {
        assignment.material = OccurrenceMaterial::Uniform {
            material_id: job.tools[0].material.id.clone(),
        };
        assignment.tool_id = Some(job.tools[index].id.clone());
    }
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    let routing = report.routing.unwrap();
    assert!(
        routing
            .tools
            .iter()
            .all(|t| t.model_deposition_segments > 0)
    );
    let changed = program.replacen("T1 S1", "T0 S1", 1);
    assert_ne!(program, changed);
    assert!(verify(&changed, &plan, &intent, &cancel).is_err());
}

#[test]
fn fixed_dual_actual_epochs_repay_feeders_and_separate_waste_from_model() {
    fixed_dual_golden(None);
}

#[test]
fn distributed_fixed_dual_seams_turn_per_loop_and_start_at_each_waste_end() {
    let (mut intent, mut plan) = fixed_dual_fixture();
    intent.recipe.seam_policy = SeamPolicy::Distributed;
    let mut template = plan.layers[0].clone();
    template
        .paths
        .retain(|path| path.owner == Some(DepositionOwner::Wall));
    plan.layers = (0..7)
        .map(|index| {
            let mut layer = template.clone();
            layer.index = index;
            layer.hatch_course = index;
            layer.lower_z_mm = f64::from(index);
            layer.z_mm = f64::from(index) + 1.0;
            layer.section_z_mm = f64::from(index) + 0.5;
            for path in &mut layer.paths {
                path.physical_z_mm = [layer.lower_z_mm, layer.z_mm];
                for point in &mut path.points_mm {
                    point[2] = layer.z_mm;
                }
            }
            layer
        })
        .collect();
    plan.routing_tool_orders = vec![[0, 1]; plan.layers.len()];
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    // Per layer, tool 0's and tool 1's loop seams. Ties (tool 1 on layer 1)
    // go to the corner nearer that group's waste end (180, 160).
    let expected = [
        [[25.0, 21.0], [125.0, 21.0]],
        [[21.0, 25.0], [125.0, 25.0]],
        [[25.0, 21.0], [121.0, 21.0]],
        [[25.0, 25.0], [125.0, 25.0]],
        [[21.0, 21.0], [121.0, 21.0]],
        [[25.0, 25.0], [125.0, 25.0]],
        [[21.0, 21.0], [121.0, 25.0]],
    ];
    for (layer, seams) in plan.layers.iter().zip(expected) {
        let JobWorkflow::FixedDualMarlin { job } = &intent.printer.workflow else {
            unreachable!()
        };
        for tool in 0..2 {
            let path = layer
                .paths
                .iter()
                .find(|p| job.tool_for_path(p).unwrap() == tool)
                .unwrap();
            let xy = seams[tool as usize];
            assert_eq!(path.points_mm[0], [xy[0], xy[1], layer.z_mm]);
        }
    }
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    assert!(report.verified);
    plan.layers[6].paths[1].rotate_closed(1).unwrap();
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let error = verify(&program, &plan, &intent, &cancel).unwrap_err();
    assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);
    assert!(error.message.contains("seam policy"));
}

#[test]
fn distributed_fixed_dual_seam_ties_use_actual_xyz6_waste_endpoint() {
    let (mut intent, mut plan) = fixed_dual_fixture();
    intent.recipe.seam_policy = SeamPolicy::Distributed;
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    job.tools[0].waste_line_xy_mm = [[60.0, 23.0], [80.0, 23.000_000_4]];
    plan.layers[0]
        .paths
        .retain(|p| p.owner == Some(DepositionOwner::Wall));
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    assert_eq!(plan.layers[0].paths[0].points_mm[0], [25.0, 21.0, 1.0]);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(program.contains("G1 X80.000 Y23.000 Z1.000"));
    assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
}

#[test]
fn fixed_dual_waste_only_groups_keep_exact_debt_and_zero_model_accounting() {
    for tool in [0, 1] {
        fixed_dual_golden(Some(tool));
    }
}

fn fixed_dual_golden(model_tool: Option<usize>) {
    let (mut intent, mut plan) = fixed_dual_fixture();
    if let Some(model_tool) = model_tool {
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        for assignment in &mut job.assignments {
            assignment.material = OccurrenceMaterial::Uniform {
                material_id: job.tools[model_tool].material.id.clone(),
            };
        }
        crate::realization::canonicalize(&mut plan, &intent, &AtomicBool::new(false)).unwrap();
    }
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    report.validate().unwrap();
    let routing = report.routing.as_ref().unwrap();
    assert_eq!(routing.selection_count, plan.routing_selection_count());
    assert_eq!(report.deposition_segments, 12);
    assert_eq!(report.retraction_count, plan.routing_selection_count());
    for tool in &routing.tools {
        let model = model_tool.map_or(6, |active| {
            if usize::from(tool.tool) == active {
                12
            } else {
                0
            }
        });
        assert_eq!(tool.model_deposition_segments, model);
        assert_eq!(tool.waste_deposition_segments, 2);
        assert!((tool.model_filament_length_mm - f64::from(model)).abs() < 1e-8);
        assert!((tool.waste_filament_length_mm - 10.0).abs() < 1e-8);
        assert_eq!(tool.outstanding_retraction_mm, 0.6);
    }
    let (bytes, bounds) = sink.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    let descriptor = packed_process_descriptor(&bytes, bounds, &intent, &plan, &report);
    validate_replay_display(&bytes, &descriptor).unwrap();
    let records = bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0;
    assert_eq!(
        records
            .iter()
            .filter(|record| ReplayRecord::decode(record).kind == 14)
            .count(),
        routing.selection_count as usize
    );
    for record in records
        .iter()
        .map(ReplayRecord::decode)
        .filter(|record| record.kind == 14)
    {
        assert_eq!(
            record.flags, 0,
            "a tool-frame jump is never a printed connecting line"
        );
        assert_eq!(record.feed_dmm, 0);
    }
    let hex = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let positions: Vec<[f64; 3]> = records
        .iter()
        .map(|record| ReplayRecord::decode(record).position_mm())
        .collect();
    let golden = serde_json::json!({"encoding":"hex", "descriptor":descriptor,
        "data":hex, "actual_positions":positions, "program":program});
    if model_tool == Some(0) {
        return;
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(if model_tool.is_some() {
        "../../fixtures/protocol/replay-waste-only.json"
    } else {
        "../../fixtures/protocol/replay-fixed-dual.json"
    });
    if std::env::var_os("SPILING_UPDATE_REPLAY_FIXTURE").is_some() {
        std::fs::write(&path, serde_json::to_vec_pretty(&golden).unwrap()).unwrap();
    } else {
        let mut committed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let mut golden = golden;
        for value in [&mut committed, &mut golden] {
            let info = value["descriptor"]["info"].as_object_mut().unwrap();
            info.remove("verifier_version");
        }
        assert_eq!(
            golden, committed,
            "fixed-dual Rust/TypeScript actual-byte golden drift"
        );
    }
}

#[test]
fn fixed_dual_independent_replay_rejects_tool_offset_epoch_wait_debt_and_waste_mutations() {
    let (intent, plan) = fixed_dual_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    for (from, to) in [
        ("T1 S1", "T0 S1"),
        ("T1 S1", "T1"),
        (
            "M218 T1 X25.000 Y0.000 Z0.000",
            "M218 T1 X24.000 Y0.000 Z0.000",
        ),
        ("M218 T0 X0.000 Y0.000 Z0.000\n", ""),
        ("G92 E0\n", ""),
        ("M109 T1 R200.0", "M104 T1 S200.0"),
        ("M109 T1 R200.0", "M109 T0 R200.0"),
        ("G1 E0.600000 F1500.0", "G1 E0.500000 F1500.0"),
        ("G1 X80.000 Y160.000", "G1 X80.000 Y159.000"),
        ("M104 T1 S0\n", ""),
    ] {
        let changed = program.replacen(from, to, 1);
        assert_ne!(
            changed, program,
            "mutation did not address an emitted command: {from}"
        );
        assert!(
            verify(&changed, &plan, &intent, &cancel).is_err(),
            "accepted {from} -> {to}"
        );
    }
    let mut collision = intent.clone();
    if let JobWorkflow::FixedDualMarlin { job } = &mut collision.printer.workflow {
        job.tools[1].offset_xy_mm = [2.0, 0.0];
    }
    assert!(
        emit_text(&plan, &collision, &cancel).is_err(),
        "a coplanar inactive nozzle must not sweep the source's own deposited prefix"
    );
}

#[test]
fn fixed_dual_waste_bead_must_fit_bed_not_only_centerline() {
    let (mut intent, plan) = fixed_dual_fixture();
    let cancel = AtomicBool::new(false);
    let original = emit_text(&plan, &intent, &cancel).unwrap();
    if let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow {
        job.tools[0].waste_line_xy_mm = [[60.0, 0.0], [80.0, 0.0]];
    }
    assert!(
        emit_text(&plan, &intent, &cancel).is_err(),
        "a legal centerline cannot authorize a waste bead extending beyond the bed"
    );
    let changed = original.replace("Y160.000", "Y0.000");
    assert!(
        verify(&changed, &plan, &intent, &cancel).is_err(),
        "independent replay must reject the actual out-of-bed waste footprint"
    );
}

fn fixed_dual_cycle_fixture() -> (ManufacturingIntent, NormalizedPrintPlan) {
    let (mut intent, mut plan) = fixed_dual_fixture();
    let height = plan.layers[0].z_mm - plan.layers[0].lower_z_mm;
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    let material_ids = std::array::from_fn(|index| job.tools[index].material.id.clone());
    for (index, assignment) in job.assignments.iter_mut().enumerate() {
        assignment.material = OccurrenceMaterial::LayerCycle {
            recipe: spiling_contracts::optical::LayerCycle {
                slots: vec![
                    spiling_contracts::optical::OpticalSlot {
                        material: 0,
                        height_mm: height,
                    },
                    spiling_contracts::optical::OpticalSlot {
                        material: 1,
                        height_mm: height,
                    },
                ],
                phase_slot: index as u16,
                origin_z_mm: 0.0,
            },
            material_ids: material_ids.clone(),
        };
    }
    for layer in &mut plan.layers {
        layer
            .paths
            .sort_unstable_by_key(|path| job.tool_for_path(path).unwrap());
    }
    plan.routing_tool_orders = vec![[0, 1]; plan.layers.len()];
    crate::realization::canonicalize(&mut plan, &intent, &AtomicBool::new(false)).unwrap();
    (intent, plan)
}

#[test]
fn physical_cycles_route_same_z_occurrences_independently_in_actual_commands() {
    let (intent, plan) = fixed_dual_cycle_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let mut sink = ReplaySink::new(plan.layers.len()).unwrap();
    verify_actual(&program, &plan, &intent, &cancel, Some(&mut sink)).unwrap();
    let (bytes, _) = sink.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    let mut seen = [[0u32; 2]; 2];
    for record in bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
    {
        let rec = ReplayRecord::decode(record);
        if !matches!(rec.kind, 1..=5 | 8 | 13) {
            continue;
        }
        let pos = rec.position_mm();
        let x = pos[0];
        let z = pos[2];
        let interval = match z {
            1.0 => 0,
            2.0 => 1,
            _ => panic!("unexpected actual deposition Z {z}"),
        };
        let occurrence = usize::from(x >= 100.0);
        let actual_tool = u32::from(rec.tool);
        assert_eq!(
            actual_tool,
            [[0, 1], [1, 0]][interval][occurrence],
            "physical phase belongs to each occurrence, never a global layer color"
        );
        seen[interval][occurrence] += 1;
    }
    assert_eq!(seen, [[5, 5], [1, 1]]);

    let mut swapped = intent.clone();
    let mut swapped_plan = plan.clone();
    if let JobWorkflow::FixedDualMarlin { job } = &mut swapped.printer.workflow {
        for assignment in &mut job.assignments {
            if let OccurrenceMaterial::LayerCycle { recipe, .. } = &mut assignment.material {
                recipe.phase_slot ^= 1;
            }
        }
        for layer in &mut swapped_plan.layers {
            layer
                .paths
                .sort_unstable_by_key(|path| job.tool_for_path(path).unwrap());
        }
    }
    swapped_plan.routing_tool_orders = vec![[0, 1]; swapped_plan.layers.len()];
    crate::realization::canonicalize(&mut swapped_plan, &swapped, &cancel).unwrap();
    assert!(
        verify(&program, &swapped_plan, &swapped, &cancel).is_err(),
        "a valid changed source-phase plan cannot reuse the old material program"
    );
    let changed = emit_text(&swapped_plan, &swapped, &cancel)
        .expect("both phase-swapped occurrence groups must remain executable");
    assert_ne!(
        changed, program,
        "both phase-swapped occurrences must realize a different executable job"
    );
    verify(&changed, &swapped_plan, &swapped, &cancel).unwrap();

    let mut crossing = intent.clone();
    if let JobWorkflow::FixedDualMarlin { job } = &mut crossing.printer.workflow {
        for assignment in &mut job.assignments {
            if let OccurrenceMaterial::LayerCycle { recipe, .. } = &mut assignment.material {
                for slot in &mut recipe.slots {
                    slot.height_mm = 1.5;
                }
            }
        }
    }
    assert!(
        emit_text(&plan, &crossing, &cancel).is_err(),
        "an already captured physical interval may not straddle a recipe slot"
    );
}

#[test]
fn actual_deposition_beads_recheck_captured_plate_and_fixture_bounds() {
    use spiling_contracts::hardware::*;
    let (mut intent, plan) = fixture();
    let catalog = builtin_catalog().unwrap();
    let mut capture = ProjectHardwareCapture {
        setup: catalog.setups[0].clone(),
        plate: catalog.plates[0].clone(),
        face: "textured".into(),
        accessories: vec![],
    };
    capture.setup.printer = intent.printer.clone();
    let cancel = AtomicBool::new(false);
    intent.hardware = Some(std::sync::Arc::new(capture.clone()));
    assert!(verify(GOLDEN, &plan, &intent, &cancel).unwrap().verified);
    // All command centerlines fit; the independent replay must include bead width.
    capture.plate.faces[0].usable_mm.max[0] = 6.25;
    intent.hardware = Some(std::sync::Arc::new(capture.clone()));
    let error = verify(GOLDEN, &plan, &intent, &cancel).unwrap_err();
    assert!(error.message.contains("usable region"), "{error:?}");
    capture.plate.faces[0].usable_mm.max[0] = 100.;
    capture.accessories.push(AccessoryDefinition {
        id: "test.clip".into(),
        label: "Clip".into(),
        mounting_interface: capture.setup.model.mounting_interface.clone(),
        effect: AccessoryEffect::Fixture {
            bounds_mm: AabbMm {
                min: [2.75, 0.55, 0.],
                max: [3.25, 0.8, 0.5],
            },
        },
    });
    intent.hardware = Some(std::sync::Arc::new(capture));
    let error = verify(GOLDEN, &plan, &intent, &cancel).unwrap_err();
    assert!(error.message.contains("fixture"), "{error:?}");
}

#[test]
fn per_tool_profiles_drive_actual_feed_flow_cooling_and_reject_swapped_feed() {
    let (mut intent, mut plan) = fixed_dual_fixture();
    let selected: ManufacturingIntent = decode_intent(include_bytes!(
        "../../../../fixtures/manufacturing/fixed-dual-profiles.intent.json"
    ))
    .unwrap();
    let JobWorkflow::FixedDualMarlin { job: profiles } = selected.printer.workflow else {
        unreachable!()
    };
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    for (index, tool) in job.tools.iter_mut().enumerate() {
        let mut capture = profiles.tools[index].material_profile.clone().unwrap();
        let selection = &mut capture.selection;
        let p = &mut selection.profile;
        p.material.id = tool.material.id.clone();
        p.material.revision = tool.material.revision.clone();
        p.material.filament_diameter_mm = tool.filament_diameter_mm;
        p.nozzle_diameter_mm = tool.nozzle_diameter_mm;
        p.deposition_limits = tool.deposition_limits;
        p.process = intent.recipe.process.clone();
        p.process.fan_after_first_layers = if index == 0 { 128 } else { 160 };
        p.print_speed_mm_s = if index == 0 { 6.0 } else { 4.0 };
        p.flow_multiplier = if index == 0 { 1.03 } else { 0.97 };
        tool.nozzle_temperature_c = selection.nozzle_temperature_c();
        tool.material_profile = Some(capture);
    }
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert!(report.verified);
    let line = program
        .lines()
        .find(|line| line.starts_with("G1 X12") && line.contains(" E") && line.ends_with("F240.0"))
        .expect("tool one model move at4 mm/s");
    let swapped = program.replacen(line, &line.replace("F240.0", "F360.0"), 1);
    assert!(verify(&swapped, &plan, &intent, &cancel).is_err());
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    job.tools[1]
        .material_profile
        .as_mut()
        .unwrap()
        .selection
        .profile
        .max_volumetric_flow_mm3_s = 0.0001;
    assert!(verify(&program, &plan, &intent, &cancel).is_err());
}

#[test]
fn malformed_plan_has_same_replay_refusal_with_or_without_motion() {
    let (intent, mut plan) = fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    plan.schema_version = 0;
    let report_only = verify(&program, &plan, &intent, &cancel).unwrap_err();
    let mut sink = None;
    let with_motion = super::verify_actual(
        &chunks(&program),
        &plan,
        &intent,
        &cancel,
        Some(ReplayTarget::Capture(&mut sink)),
    )
    .unwrap_err();
    assert!(sink.is_none());
    assert_eq!(report_only, with_motion);
    assert_eq!(
        with_motion.code,
        ManufacturingErrorCode::InvalidSpecification
    );
    assert_eq!(with_motion.message, "unsupported plan schema");
}

#[test]
fn motion_beyond_display_capacity_is_omitted_without_failing_verification() {
    let (intent, plan) = fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report_only = verify(&program, &plan, &intent, &cancel).unwrap();
    // Too small to hold the actual stream: recording stops, replay continues.
    let mut small = ReplaySink::with_capacity(plan.layers.len(), 3).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut small)).unwrap();
    assert_eq!(report, report_only);
    assert!(report.verified);
    assert!(small.omitted());
    assert_eq!(
        small.finish().unwrap_err().code,
        ManufacturingErrorCode::ResourceLimit
    );
    // Omission never hides a real defect: tampered bytes still fail.
    let tampered = program.replacen("G1 ", "G0 ", 1);
    let mut small = ReplaySink::with_capacity(plan.layers.len(), 3).unwrap();
    assert!(verify_actual(&tampered, &plan, &intent, &cancel, Some(&mut small)).is_err());
    // A sufficient capacity still yields a complete, valid display.
    let mut full = ReplaySink::new(plan.layers.len()).unwrap();
    let report = verify_actual(&program, &plan, &intent, &cancel, Some(&mut full)).unwrap();
    assert!(!full.omitted());
    let (bytes, bounds) = full.finish().unwrap();
    let bytes = bytes.to_vec().unwrap();
    validate_replay_display(
        &bytes,
        &packed_process_descriptor(&bytes, bounds, &intent, &plan, &report),
    )
    .unwrap();
}

#[test]
fn next_generation_scheduler_preserves_deposition_across_input_permutations() {
    let (intent, mut original) = fixture();
    original.layers.truncate(1);
    let mut extra = original.layers[0].paths[1].clone();
    for point in &mut extra.points_mm {
        point[1] += 2.;
    }
    original.layers[0].paths.push(extra);
    refresh_volumes(&intent, &mut original);
    let inventory = |plan: &NormalizedPrintPlan| {
        let mut edges = Vec::new();
        for path in &plan.layers[0].paths {
            for edge in path.checked_edges().unwrap() {
                let mut endpoints = [
                    edge.points_mm[0].map(f64::to_bits),
                    edge.points_mm[1].map(f64::to_bits),
                ];
                if path.owner != Some(DepositionOwner::Wall) {
                    endpoints.sort_unstable();
                }
                edges.push(format!(
                    "{:?}:{:?}:{:?}:{:?}:{:?}",
                    path.kind,
                    path.owner,
                    endpoints,
                    edge.width_mm.to_bits(),
                    path.physical_z_mm.map(f64::to_bits)
                ));
            }
        }
        edges.sort_unstable();
        edges
    };
    let expected = inventory(&original);
    let cancel = AtomicBool::new(false);
    for permutation in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut plan = original.clone();
        plan.layers[0].paths = permutation
            .map(|i| original.layers[0].paths[i].clone())
            .into();
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
        assert_eq!(inventory(&plan), expected, "{permutation:?}");
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        assert!(verify(&program, &plan, &intent, &cancel).unwrap().verified);
    }
}

#[test]
fn scheduled_free_tool_order_reduces_actual_selections_and_keeps_all_waste() {
    let (intent, original) = fixed_dual_fixture();
    let cancel = AtomicBool::new(false);
    let mut reports = Vec::new();
    for order in [
        spiling_deposition_routing::ToolOrder::Fixed,
        spiling_deposition_routing::ToolOrder::Free,
    ] {
        let mut plan = original.clone();
        crate::realization::canonicalize_with_tool_order(&mut plan, &intent, &cancel, order)
            .unwrap();
        let text = emit_text(&plan, &intent, &cancel).unwrap();
        let report = verify(&text, &plan, &intent, &cancel).unwrap();
        assert!(report.verified);
        let routing = report.routing.as_ref().unwrap();
        for tool in &routing.tools {
            assert_eq!(tool.waste_deposition_segments, plan.layers.len() as u32);
            assert_eq!(tool.outstanding_retraction_mm, 0.6);
        }
        assert_eq!(routing.selection_count, plan.routing_selection_count());
        for invalid in [vec![], vec![[0, 0]; plan.layers.len()]] {
            let mut missing = plan.clone();
            missing.routing_tool_orders = invalid;
            assert!(missing.validate(&intent).is_err());
            assert!(verify(&text, &missing, &intent, &cancel).is_err());
        }
        reports.push(report);
    }
    let before = reports[0].routing.as_ref().unwrap();
    let after = reports[1].routing.as_ref().unwrap();
    assert!(after.selection_count < before.selection_count);
    assert_eq!(
        reports[0].deposition_segments,
        reports[1].deposition_segments
    );
    for (a, b) in before.tools.iter().zip(&after.tools) {
        assert_eq!(a.waste_deposition_segments, b.waste_deposition_segments);
        assert_eq!(a.model_filament_length_mm, b.model_filament_length_mm);
        assert_eq!(a.model_volume_mm3, b.model_volume_mm3);
        assert_eq!(a.waste_filament_length_mm, b.waste_filament_length_mm);
        assert_eq!(a.waste_volume_mm3, b.waste_volume_mm3);
    }
}

/// The complete fixture in a shipped setup's dialect with its derived lifecycle.
fn shipped_dialect(
    setup: &spiling_contracts::hardware::HardwareSetupDefinition,
) -> ManufacturingIntent {
    let (mut intent, _) = complete_fixture();
    let JobWorkflow::CompleteMarlin { job: derived } = &setup.printer.workflow else {
        panic!("derived setups are complete jobs");
    };
    intent.printer.capabilities.output_dialect = setup.printer.capabilities.output_dialect;
    if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
        job.lifecycle = derived.lifecycle.clone();
        job.delivery = derived.delivery.clone();
    }
    intent
}

/// Static acceptance: every command an emitted program uses, by dialect, with
/// the documentation that defines it. Opaque block lines are excluded (they
/// are reported, not interpreted).
fn documented(dialect: OutputDialect, line: &str) -> Result<(), String> {
    // Marlin: https://marlinfw.org/docs/gcode/<code>.html for each code.
    const MARLIN: &[&str] = &[
        "G0", "G1", "G2", "G3", "G21", "G28", "G29", "G90", "G92", "M83", "M84", "M104", "M106",
        "M107", "M109", "M140", "M190", "M200", "M204", "M220", "M221", "M400", "M420",
    ];
    // Prusa Buddy: Marlin-derived codes, plus M555/M862.x/G29 per
    // https://help.prusa3d.com/article/buddy-firmware-specific-g-code-commands_633112
    // and PrusaSlicer's MK4S start G-code (G29 P1/P3.2/P3.13/A).
    const PRUSA: &[&str] = &[
        "G0", "G1", "G2", "G3", "G21", "G28", "G29", "G90", "G92", "M83", "M84", "M104", "M106",
        "M107", "M109", "M140", "M190", "M204", "M220", "M221", "M400", "M555", "M862.1", "M862.3",
    ];
    // Klipper: https://www.klipper3d.org/G-Codes.html (G21 is a registered
    // no-op in klippy/extras/gcode_move.py); G2/G3 need [gcode_arcs].
    const KLIPPER: &[&str] = &[
        "G0",
        "G1",
        "G21",
        "G28",
        "G90",
        "G92",
        "M83",
        "M84",
        "M104",
        "M106",
        "M107",
        "M109",
        "M140",
        "M190",
        "M204",
        "M220",
        "M221",
        "M400",
        "BED_MESH_CALIBRATE",
        "BED_MESH_PROFILE",
        "BED_MESH_CLEAR",
    ];
    // Bambu Lab: every command word that Bambu Studio 02.09.01.70's own A1,
    // A1 mini, P1S and X1C exports use (no public firmware G-code reference
    // exists).
    const BAMBU: &[&str] = &[
        "G0", "G1", "G2", "G3", "G21", "G28", "G29", "G29.1", "G29.2", "G90", "G92", "M18", "M73",
        "M83", "M104", "M106", "M109", "M140", "M190", "M204", "M220", "M221", "M400", "M412",
        "M622", "M623", "M975", "M991", "M1002",
    ];
    let code = line.split_once(';').map_or(line, |(code, _)| code).trim();
    let Some(word) = code.split_ascii_whitespace().next() else {
        return Ok(());
    };
    let set = match dialect {
        OutputDialect::Marlin2SingleExtruderGcodeV1 => MARLIN,
        OutputDialect::PrusaMarlinSingleExtruderGcodeV1 => PRUSA,
        OutputDialect::KlipperSingleExtruderGcodeV1 => KLIPPER,
        OutputDialect::BambuLabGcode3mfV1 => BAMBU,
        _ => return Err(format!("{dialect:?} has no documented command set")),
    };
    if !set.contains(&word) {
        return Err(format!(
            "{word} is not in the {dialect:?} command set: {line}"
        ));
    }
    // Klipper's M109/M190 read only S; R would leave the target at zero.
    if dialect == OutputDialect::KlipperSingleExtruderGcodeV1
        && matches!(word, "M109" | "M190")
        && !code
            .split_ascii_whitespace()
            .nth(1)
            .is_some_and(|w| w.starts_with('S'))
    {
        return Err(format!("Klipper waits take S: {line}"));
    }
    if dialect.max_line_bytes().is_some_and(|max| line.len() > max) {
        return Err(format!("line exceeds the firmware command buffer: {line}"));
    }
    Ok(())
}

#[test]
fn shipped_setups_emit_only_their_dialects_documented_commands() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let (_, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let mut dialects = std::collections::BTreeSet::new();
    for setup in catalog.setups.iter().filter(|s| s.machine.is_some()) {
        let intent = shipped_dialect(setup);
        let dialect = intent.printer.capabilities.output_dialect;
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        let report = verify(&program, &plan, &intent, &cancel).unwrap();
        assert!(
            !program.contains("M420 S0") && !program.contains("M149"),
            "{}",
            setup.id
        );
        for line in program.lines() {
            documented(dialect, line).unwrap_or_else(|e| panic!("{}: {e}", setup.id));
        }
        // Mesh levelling is commanded, never disabled, and reported.
        let probe = match dialect {
            OutputDialect::KlipperSingleExtruderGcodeV1 => "\nBED_MESH_CALIBRATE\n",
            OutputDialect::PrusaMarlinSingleExtruderGcodeV1 => "\nG29 A\n",
            OutputDialect::BambuLabGcode3mfV1 => {
                "\nM109 S140\nG29.2 S1\nM1002 judge_flag g29_before_print_flag\nM622 J1\nM1002 gcode_claim_action : 1\nG29 A"
            }
            _ => "\nG28\nM190 R60\nG29\n",
        };
        assert!(program.contains(probe), "{}: {program}", setup.id);
        assert!(
            report.limitations.iter().any(|l| l.contains("mesh probed")),
            "{}",
            setup.id
        );
        dialects.insert(format!("{dialect:?}"));
    }
    assert_eq!(dialects.len(), 4, "{dialects:?}");
}

#[test]
fn prusa_lifecycle_checks_printer_and_probes_at_standby() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let setup = catalog
        .setups
        .iter()
        .find(|s| s.id == "prusa.mk4s.04")
        .unwrap();
    let intent = shipped_dialect(setup);
    let (_, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let start: Vec<&str> = program.lines().skip(5).take(17).collect();
    assert_eq!(
        start,
        [
            "M862.1 P1",
            "M862.3 P \"MK4S\"",
            "M220 S100",
            "M221 S100",
            "M107",
            "M140 S60",
            "M104 S170",
            "M109 R170",
            "G28",
            "M190 R60",
            // PrusaSlicer's MK4S probe area over the first layer's bounds.
            "M555 X1 Y0 W32 H5",
            "G29 P1",
            "G29 P3.2",
            "G29 P3.13",
            "G29 A",
            "M109 R200",
            "G0 X10.000 Y10.000 Z1.000 F1200.0",
        ],
        "{program}"
    );
    verify(&program, &plan, &intent, &cancel).unwrap();
    for (from, to) in [
        ("M862.3 P \"MK4S\"", "M862.3 P \"MK3S\""),
        ("G29 A\n", ""),
        ("M109 R170\n", ""),
    ] {
        let mutated = program.replacen(from, to, 1);
        assert!(verify(&mutated, &plan, &intent, &cancel).is_err(), "{from}");
    }
}

#[test]
fn bambu_lifecycle_probes_at_standby_and_marks_every_layer() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let setup = catalog
        .setups
        .iter()
        .find(|s| s.id == "bambulab.a1.04")
        .unwrap();
    let intent = shipped_dialect(setup);
    let (_, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let lines: Vec<&str> = program.lines().collect();
    assert_eq!(lines[0], "; HEADER_BLOCK_START");
    let layers = format!("; total layer number: {}", plan.layers.len());
    assert!(lines.contains(&layers.as_str()), "{program}");
    let exec = lines
        .iter()
        .position(|l| *l == "; EXECUTABLE_BLOCK_START")
        .unwrap();
    assert_eq!(lines.last(), Some(&"; EXECUTABLE_BLOCK_END"));
    assert_eq!(
        lines[exec + 1..exec + 58],
        [
            "G21",
            "G90",
            "M83",
            "G92 E0",
            lines[exec + 5],
            "M220 S100",
            "M221 S100",
            "M106 S0",
            "M975 S1",
            "M412 S1",
            "G29.1 Z0",
            "M1002 gcode_claim_action : 2",
            "M140 S60",
            "M104 S140",
            "M109 S140",
            "M1002 gcode_claim_action : 13",
            "G28 T145",
            "M190 S60",
            // A1 purge over the left-side wiper, cool to 140 °C while flicking, restore modes.
            "M1002 gcode_claim_action : 14",
            "G90",
            "M83",
            "G1 Z10 F1200",
            "G1 X-48.2 Y0 F18000",
            "M109 S200",
            "G1 E40 F200",
            "M400",
            "M106 S255",
            "G1 E-0.5 F300",
            "M104 S140",
            "G1 X-28.5 F18000",
            "G1 X-48.2 F3000",
            "G1 X-28.5 F18000",
            "G1 X-48.2 F3000",
            "M109 S140",
            "G1 X-28.5 F12000",
            "G1 X-48.2 F3000",
            "G1 X-28.5 F12000",
            "G1 X-48.2 F3000",
            "M106 S0",
            "G1 Z10 F1200",
            "G1 X128 Y128 F18000",
            "G21",
            "G90",
            "M83",
            "M104 S140",
            "M109 S140",
            "G29.2 S1",
            "M1002 judge_flag g29_before_print_flag",
            "M622 J1",
            "M1002 gcode_claim_action : 1",
            "G29 A1 X1 Y1 I5 J4",
            "M400",
            "M623",
            "M109 S200",
            "G92 E0",
            // Textured PEI: the A1 references lower the nozzle 0.02 mm.
            "G29.1 Z-0.02",
            "M1002 gcode_claim_action : 0",
        ],
        "{program}"
    );
    assert!(lines[exec + 5].starts_with("M73 P0 R"));
    assert_eq!(
        lines.iter().filter(|l| l.starts_with("M73 L")).count(),
        plan.layers.len()
    );
    assert!(program.ends_with("M18 X Y Z\nM73 P100 R0\n; EXECUTABLE_BLOCK_END\n"));
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert!(
        report
            .limitations
            .iter()
            .any(|l| l.contains("Bambu vibration suppression")),
        "{:?}",
        report.limitations
    );
    for (from, to) in [
        ("M991 S0 P0\n", ""),
        ("M73 L2\n", ""),
        ("M73 L1\nM991 S0 P0\n", ""),
        ("M73 P100 R0\n", ""),
        ("M73 L1\n", "M73 L2\n"),
        ("G28 T145\n", "G28\n"),
        ("M622 J1\n", ""),
        ("M109 S140\n", ""),
    ] {
        let mutated = program.replacen(from, to, 1);
        assert_ne!(mutated, program, "{from}");
        assert!(verify(&mutated, &plan, &intent, &cancel).is_err(), "{from}");
    }
    // A marker moved after the layer's first motion fails.
    let first = program.find("M73 L1\nM991 S0 P0\n").unwrap();
    let mut moved = program.replacen("M73 L1\nM991 S0 P0\n", "", 1);
    let after = moved[first..].find("\nG1 ").unwrap() + first + 1;
    let end = moved[after..].find('\n').unwrap() + after + 1;
    moved.insert_str(end, "M73 L1\nM991 S0 P0\n");
    assert!(verify(&moved, &plan, &intent, &cancel).is_err());
}

#[test]
fn bambu_p1_x1_lifecycle_purges_and_wipes_before_probing_with_its_own_form() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let setup = catalog
        .setups
        .iter()
        .find(|s| s.id == "bambulab.p1s.04")
        .unwrap();
    let intent = shipped_dialect(setup);
    let (_, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let at = |needle: &str| {
        program
            .find(needle)
            .unwrap_or_else(|| panic!("{needle}: {program}"))
    };
    // Heat, home, purge over the chute and wipe, restore modes, probe with
    // the P1/X1 form, wait to print, zero E, trim the textured plate, prime.
    let order = [
        "M1002 gcode_claim_action : 54\n",
        "G28 T145\n",
        "M1002 gcode_claim_action : 14\n",
        "G1 Y265 F3000\n",
        "G1 E40 F200\n",
        "G1 X128 Y128 F18000\nG21\nG90\nM83\n",
        "G29 A X1 Y1 I5 J4\n",
        "M109 S200\nG92 E0\nG29.1 Z-0.04\nM1002 gcode_claim_action : 0\n",
    ];
    for pair in order.windows(2) {
        assert!(at(pair[0]) < at(pair[1]), "{pair:?}");
    }
    assert!(!program.contains("G29 A1"));
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert!(
        report
            .limitations
            .iter()
            .any(|l| l.contains("purge into the waste chute")),
        "{:?}",
        report.limitations
    );
    for (from, to) in [
        ("G29 A X1", "G29 A1 X1"),
        ("G1 E40 F200\n", "G1 E80 F200\n"),
        ("G29.1 Z-0.04\n", ""),
        (
            "G1 X128 Y128 F18000\nG21\nG90\nM83\n",
            "G1 X128 Y128 F18000\n",
        ),
    ] {
        let mutated = program.replacen(from, to, 1);
        assert_ne!(mutated, program, "{from}");
        assert!(verify(&mutated, &plan, &intent, &cancel).is_err(), "{from}");
    }
}

#[test]
fn bambu_a1_and_a1_mini_lifecycle_purge_and_wipe_at_model_wiper() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let (_, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    for (setup_id, wiper_move, center_move) in [
        (
            "bambulab.a1.04",
            "G1 X-48.2 Y0 F18000\n",
            "G1 X128 Y128 F18000\n",
        ),
        (
            "bambulab.a1-mini.04",
            "G1 X-13.5 Y0 F18000\n",
            "G1 X90 Y90 F18000\n",
        ),
    ] {
        let setup = catalog.setups.iter().find(|s| s.id == setup_id).unwrap();
        let intent = shipped_dialect(setup);
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        let at = |needle: &str| {
            program
                .find(needle)
                .unwrap_or_else(|| panic!("{setup_id}: missing {needle} in:\n{program}"))
        };
        let order = [
            "M1002 gcode_claim_action : 2\n",
            "G28 T145\n",
            "M1002 gcode_claim_action : 14\n",
            wiper_move,
            "G1 E40 F200\n",
            center_move,
            "G29 A1 X1 Y1 I5 J4\n",
            "M109 S200\nG92 E0\nG29.1 Z-0.02\nM1002 gcode_claim_action : 0\n",
        ];
        for pair in order.windows(2) {
            assert!(at(pair[0]) < at(pair[1]), "{setup_id}: {pair:?}");
        }
        let report = verify(&program, &plan, &intent, &cancel).unwrap();
        assert!(
            report
                .limitations
                .iter()
                .any(|l| l.contains("purge over the wiper")),
            "{setup_id}: {:?}",
            report.limitations
        );
        let mutated = program.replacen("G1 E40 F200\n", "G1 E80 F200\n", 1);
        assert!(
            verify(&mutated, &plan, &intent, &cancel).is_err(),
            "{setup_id}"
        );
    }
}

fn klipper_macros() -> (LifecycleBlock, LifecycleBlock) {
    (
        LifecycleBlock::klipper_start_print(),
        LifecycleBlock::klipper_end_print(),
    )
}

#[test]
fn opaque_blocks_are_checked_by_declared_effects_and_reported_not_refused() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let mut setup = catalog
        .setups
        .iter()
        .find(|s| s.id == "generic.klipper-cartesian.04")
        .unwrap()
        .clone();
    let (start, end) = klipper_macros();
    let machine = setup.machine.as_mut().unwrap();
    machine.start_block = Some(start);
    machine.end_block = Some(end);
    setup.rederive().unwrap();
    let intent = shipped_dialect(&setup);
    let (_, plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    // The macro homes, levels and heats: the table omits what it covers and
    // re-establishes modes and E it may have changed.
    assert!(
        program.contains(
            "M107\nSTART_PRINT BED_TEMP=60 EXTRUDER_TEMP=200\nG21\nG90\nM83\nG92 E0\nG0 X10.000"
        ),
        "{program}"
    );
    assert!(!program.contains("G28") && !program.contains("BED_MESH") && !program.contains("M109"));
    assert!(program.ends_with("M400\nEND_PRINT\n"), "{program}");
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert!(report.verified);
    let opaque: Vec<_> = report
        .limitations
        .iter()
        .filter(|l| l.starts_with("Opaque "))
        .collect();
    assert_eq!(opaque.len(), 2, "{:?}", report.limitations);
    assert!(opaque[0].contains("START_PRINT") && opaque[0].contains("homes, position unknown"));
    assert!(
        report
            .limitations
            .iter()
            .any(|l| l.contains("declared active by an opaque block"))
    );
    // Opaque content is still bound byte for byte, and the program around it
    // must restore what the block's effects leave unknown.
    for (from, to) in [
        ("EXTRUDER_TEMP=200", "EXTRUDER_TEMP=260"),
        ("G92 E0\nG0 X10", "G0 X10"),
        ("G90\nM83\nG92 E0\n", "G92 E0\n"),
        ("END_PRINT\n", ""),
    ] {
        let mutated = program.replacen(from, to, 1);
        assert_ne!(mutated, program, "{from}");
        assert!(verify(&mutated, &plan, &intent, &cancel).is_err(), "{from}");
    }
}

#[test]
fn a_block_that_does_not_home_cannot_be_followed_by_motion() {
    let (mut intent, plan) = complete_fixture();
    let (mut block, _) = klipper_macros();
    block.label = "operator preamble".into();
    block.lines = vec!["M117 Printing".into()];
    block.effects.homes = false;
    let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    // The declaration loses the position and homing never follows: refused.
    job.lifecycle.start.retain(|s| *s != LifecycleStep::Home);
    job.lifecycle.start.insert(
        0,
        LifecycleStep::Block {
            block: block.clone(),
        },
    );
    let error = intent.validate().unwrap_err();
    assert!(error.message.contains("before homing"), "{error:?}");
    // A block that keeps the position and changes nothing is reported, not refused.
    let (mut intent, plan2) = complete_fixture();
    block.effects = BlockEffects::NONE;
    if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
        job.lifecycle
            .start
            .insert(0, LifecycleStep::Block { block });
    }
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan2, &intent, &cancel).unwrap();
    let report = verify(&program, &plan2, &intent, &cancel).unwrap();
    assert!(
        report
            .limitations
            .iter()
            .any(|l| l.contains("'operator preamble'"))
    );
    // Independently of validation, replay refuses motion without homing.
    let mutated = program.replacen("G28\n", "", 1);
    let error = verify(&mutated, &plan2, &intent, &cancel).unwrap_err();
    assert!(
        error.message.contains("G28") || error.message.contains("homing"),
        "{error:?}"
    );
    let _ = plan;
}

#[test]
fn park_lifts_a_clearance_above_the_highest_emitted_z_not_to_the_envelope_top() {
    let (mut intent, plan) = complete_fixture();
    intent.printer.build_envelope.max[2] = 1000.0;
    let cancel = AtomicBool::new(false);
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    verify(&program, &plan, &intent, &cancel).unwrap();
    let z = |l: &str| {
        l.split(' ')
            .find_map(|w| w.strip_prefix('Z'))
            .map(|z| z.parse::<f64>().unwrap())
    };
    let motions: Vec<&str> = program
        .lines()
        .filter(|l| {
            l.starts_with("G0 ")
                || l.starts_with("G1 X")
                || l.starts_with("G2 ")
                || l.starts_with("G3 ")
        })
        .collect();
    let (park, body) = motions
        .split_last_chunk::<2>()
        .map(|(b, p)| (p, b))
        .unwrap();
    let body_top = body
        .iter()
        .filter_map(|l| z(l))
        .fold(f64::NEG_INFINITY, f64::max);
    let top = body_top + 10.0;
    assert!(top < 100.0, "{top}");
    assert_eq!(z(park[0]), Some(top));
    assert_eq!(z(park[1]), Some(top));
    // A forged lower lift is refused.
    let mutated = program.replace(&format!("Z{top:.3}"), &format!("Z{:.3}", top - 5.0));
    assert!(verify(&mutated, &plan, &intent, &cancel).is_err());
}

#[test]
fn block_lines_must_fit_the_firmware_command_buffer() {
    let (mut intent, _) = complete_fixture();
    let (mut block, _) = klipper_macros();
    block.lines = vec![format!("M117 {}", "x".repeat(100))];
    block.effects = BlockEffects::NONE;
    if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
        job.lifecycle
            .start
            .insert(0, LifecycleStep::Block { block });
    }
    assert!(intent.validate().is_err());
    intent.printer.capabilities.output_dialect = OutputDialect::KlipperSingleExtruderGcodeV1;
    if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
        // Klipper has no M200; its table never declares it.
        job.lifecycle
            .start
            .retain(|s| *s != LifecycleStep::VolumetricOff);
    }
    intent.validate().unwrap();
}

/// A skin row split at its bridged span: the Bridge piece is checked against
/// its own anchors, its supported neighbours against direct lower support.
fn split_bridge_fixture(
    pieces: &[(DepositionKind, [f64; 2])],
    lower: &[[f64; 2]],
) -> (ManufacturingIntent, NormalizedPrintPlan) {
    let (intent, mut plan) = minimum_skin_fixture();
    plan.layers[0].skin_command_fits.clear();
    let template = plan.layers[0].paths[0].clone();
    let mut upper = plan.layers[0].clone();
    upper.index = 1;
    upper.hatch_course = 1;
    upper.lower_z_mm = 1.0;
    upper.z_mm = 2.0;
    upper.section_z_mm = 1.5;
    upper.paths = pieces
        .iter()
        .map(|&(kind, x)| DepositionPath {
            kind,
            physical_z_mm: [1.0, 2.0],
            points_mm: vec![[x[0], 2.0, 2.0], [x[1], 2.0, 2.0]],
            ..template.clone()
        })
        .collect();
    plan.layers[0].paths = lower
        .iter()
        .map(|&x| DepositionPath {
            kind: DepositionKind::SolidFill,
            owner: Some(DepositionOwner::Regional { region_index: 0 }),
            points_mm: vec![[x[0], 2.0, 1.0], [x[1], 2.0, 1.0]],
            ..template.clone()
        })
        .collect();
    plan.layers.push(upper);
    (intent, plan)
}

#[test]
fn split_skin_bridge_pieces_need_their_own_anchors_and_supported_neighbours() {
    use DepositionKind::{BottomSkin, Bridge};
    let lower = [[1.0, 3.0], [5.0, 8.0]];
    let (intent, plan) = split_bridge_fixture(
        &[
            (BottomSkin, [1.0, 2.5]),
            (Bridge, [2.5, 5.5]),
            (BottomSkin, [5.5, 8.0]),
        ],
        &lower,
    );
    replay_skin_fit(&intent, plan).unwrap();
    // A supported piece reaching into the gap past the half-bead overhang
    // allowance is an unsupported skin stroke.
    let (intent, plan) = split_bridge_fixture(
        &[
            (BottomSkin, [1.0, 4.4]),
            (Bridge, [4.4, 5.5]),
            (BottomSkin, [5.5, 8.0]),
        ],
        &lower,
    );
    let error = replay_skin_fit(&intent, plan).unwrap_err();
    assert!(error.message.contains("split"), "{error:?}");
    // A Bridge piece over continuous lower strokes is a false Bridge label.
    let (intent, plan) = split_bridge_fixture(
        &[
            (BottomSkin, [1.0, 2.5]),
            (Bridge, [2.5, 5.5]),
            (BottomSkin, [5.5, 8.0]),
        ],
        &[[1.0, 8.0]],
    );
    assert!(replay_skin_fit(&intent, plan).is_err());
    // A gap past the span limit is never an anchored Bridge piece.
    let (mut intent, plan) = split_bridge_fixture(
        &[
            (BottomSkin, [1.0, 2.5]),
            (Bridge, [2.5, 5.5]),
            (BottomSkin, [5.5, 8.0]),
        ],
        &lower,
    );
    intent.recipe.process.max_bridge_span_mm = 0.5;
    assert!(replay_skin_fit(&intent, plan).is_err());
}

#[test]
fn decimal_fast_path_matches_the_standard_parser() {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut texts = vec![
        "0".to_owned(),
        "-0".to_owned(),
        "-0.000".to_owned(),
        "+1.5".to_owned(),
        "000123.400".to_owned(),
        "999999999999999".to_owned(),
        "99999999999.9999".to_owned(),
        "0.000001".to_owned(),
    ];
    for _ in 0..300_000 {
        let bits = next();
        let digits = 1 + (bits % 15) as usize;
        let fraction = (bits >> 8) as usize % (digits.min(6) + 1);
        let units = (bits >> 16) % 10u64.pow(digits as u32);
        let text = format!("{units:0digits$}");
        let (whole, part) = text.split_at(digits - fraction);
        let whole = if whole.is_empty() { "0" } else { whole };
        let sign = ["", "-", "+"][(bits >> 60) as usize % 3];
        texts.push(if fraction == 0 {
            format!("{sign}{whole}")
        } else {
            format!("{sign}{whole}.{part}")
        });
    }
    for text in texts {
        let expected = text.parse::<f64>().unwrap();
        let actual = decimal(&text, 6).unwrap();
        assert_eq!(actual.to_bits(), expected.to_bits(), "{text}");
    }
}

#[test]
fn role_accelerations_emit_m204_verify_independently_reject_tampering_and_shape_time() {
    let (mut intent, mut plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    // Attach a timing model and explicit per-role accelerations.
    if let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow {
        job.timing_model = Some(PrintTimeModel {
            acceleration_mm_s2: 10_000.0,
            junction_deviation_mm: 0.05,
        });
    }
    let fast_accels = RoleAccelerations::derive(PrintPriority::Fast, true, 10_000.0);
    let slow_accels = RoleAccelerations::derive(PrintPriority::Surface, true, 10_000.0);
    // Make layer 0 and layer 1 have an exposed outer perimeter wall.
    plan.layers[0].paths[0].kind = DepositionKind::Perimeter;
    plan.layers[0].paths[0].owner = Some(DepositionOwner::Wall);
    plan.layers[0].paths[0].exposed = true;
    plan.layers[1].paths[0].kind = DepositionKind::Perimeter;
    plan.layers[1].paths[0].owner = Some(DepositionOwner::Wall);
    plan.layers[1].paths[0].exposed = true;

    intent.recipe.role_accelerations = Some(fast_accels);
    let fast_program = emit_text(&plan, &intent, &cancel).unwrap();
    let fast_report = verify(&fast_program, &plan, &intent, &cancel).unwrap();
    assert!(
        fast_program.contains(&format!(
            "M204 S{}\n",
            fast_accels.first_layer_mm_s2.round() as u32
        )),
        "{fast_program}"
    );
    assert!(
        fast_program.contains(&format!(
            "M204 S{}\n",
            fast_accels.outer_wall_mm_s2.round() as u32
        )),
        "{fast_program}"
    );
    assert!(
        fast_program.contains(&format!(
            "M204 S{}\n",
            fast_accels.travel_mm_s2.round() as u32
        )),
        "{fast_program}"
    );

    // Tampering with an emitted M204 or dropping it must be rejected by the independent verifier.
    let needle = format!("M204 S{}\n", fast_accels.outer_wall_mm_s2.round() as u32);
    let wrong = fast_program.replacen(&needle, "M204 S1234\n", 1);
    assert!(verify(&wrong, &plan, &intent, &cancel).is_err());
    let dropped = fast_program.replacen(&needle, "", 1);
    assert!(verify(&dropped, &plan, &intent, &cancel).is_err());
    let over_max = fast_program.replacen(&needle, "M204 S25000\n", 1);
    assert!(verify(&over_max, &plan, &intent, &cancel).is_err());

    // Lowering accelerations must measurably increase the independent modeled print time.
    intent.recipe.role_accelerations = Some(slow_accels);
    let slow_program = emit_text(&plan, &intent, &cancel).unwrap();
    let slow_report = verify(&slow_program, &plan, &intent, &cancel).unwrap();
    assert!(
        slow_report.estimated_seconds.unwrap() > fast_report.estimated_seconds.unwrap(),
        "expected slower outer-wall accel to increase modeled time"
    );
}

#[test]
fn wall_order_policy_enforces_inner_first_outer_first_and_inner_outer_inner_without_cycles() {
    let (mut intent, mut plan) = fixture();
    let cancel = AtomicBool::new(false);
    intent.recipe.perimeter_count = 3;
    let rect_loop = |lo: f64, hi: f64, exposed: bool| DepositionPath {
        material_domain: None,
        kind: DepositionKind::Perimeter,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![
            [lo, lo, 1.0],
            [hi, lo, 1.0],
            [hi, hi, 1.0],
            [lo, hi, 1.0],
            [lo, lo, 1.0],
        ],
        arcs: Vec::new(),
        exposed,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    };
    // Three concentric wall loops around one island plus a nested hole wall pair.
    let base_paths = vec![
        rect_loop(1.0, 19.0, true),  // outer (exposed)
        rect_loop(2.0, 18.0, false), // inner 1 (outermost inner, largest diag)
        rect_loop(3.0, 17.0, false), // inner 2 (deeper inner)
        rect_loop(7.0, 13.0, false), // hole inner
        rect_loop(8.0, 12.0, true),  // hole outer (exposed)
    ];

    for (policy, priority) in [
        (WallOrderPolicy::InnerFirst, PrintPriority::Balanced),
        (WallOrderPolicy::OuterFirst, PrintPriority::Balanced),
        (WallOrderPolicy::InnerOuterInner, PrintPriority::Balanced),
        (WallOrderPolicy::Auto, PrintPriority::Precision),
        (WallOrderPolicy::Auto, PrintPriority::Fast),
    ] {
        intent.recipe.wall_order = policy;
        intent.recipe.priority = priority;
        plan.layers[0].paths = base_paths.clone();
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
        let pos = |lo: f64| {
            plan.layers[0]
                .paths
                .iter()
                .position(|p| p.points_mm.iter().any(|q| (q[0] - lo).abs() < 1e-6))
                .unwrap()
        };
        let outer = pos(1.0);
        let inner1 = pos(2.0);
        let inner2 = pos(3.0);
        match (policy, priority) {
            (WallOrderPolicy::InnerFirst, _) | (WallOrderPolicy::Auto, PrintPriority::Fast) => {
                assert!(inner1 < outer && inner2 < outer, "{policy:?}/{priority:?}");
            }
            (WallOrderPolicy::OuterFirst, _) => {
                assert!(outer < inner1 && outer < inner2, "{policy:?}/{priority:?}");
            }
            (WallOrderPolicy::InnerOuterInner, _)
            | (WallOrderPolicy::Auto, PrintPriority::Precision) => {
                assert!(
                    inner1 < outer && outer < inner2,
                    "expected inner1({inner1}) < outer({outer}) < inner2({inner2})"
                );
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn overhang_walls_slow_down_boost_fan_verify_independently_and_force_inner_first() {
    let (mut intent, mut plan) = fixture();
    let cancel = AtomicBool::new(false);
    intent.recipe.perimeter_count = 3;
    intent.recipe.wall_order = WallOrderPolicy::InnerOuterInner;
    intent.recipe.print_speed_mm_s = 100.0;
    intent.recipe.process.fan_after_first_layers = 100;
    intent.recipe.process.bridge_fan_pwm = 255;
    intent.recipe.process.minimum_print_speed_mm_s = 10.0;
    let rect_loop =
        |lo: f64, hi: f64, z: f64, exposed: bool, overhangs: Vec<OverhangRun>| DepositionPath {
            material_domain: None,
            kind: DepositionKind::Perimeter,
            owner: Some(DepositionOwner::Wall),
            width: WidthProfile::Constant { width_mm: 1.0 },
            physical_z_mm: [z - 1.0, z],
            points_mm: vec![
                [lo, lo, z],
                [hi, lo, z],
                [hi, hi, z],
                [lo, hi, z],
                [lo, lo, z],
            ],
            arcs: Vec::new(),
            exposed,
            connectors: Vec::new(),
            overhangs,
            ams_slot: None,
        };
    plan.layers[0].paths = vec![rect_loop(1.0, 19.0, 1.0, true, Vec::new())];
    // Layer 1 has an overhanging exposed outer wall (band 2 on edge 1, band 4 on edge 2) plus 2 inners.
    let overhangs = vec![
        OverhangRun {
            first: 1,
            last: 2,
            band: 2,
        },
        OverhangRun {
            first: 2,
            last: 3,
            band: 4,
        },
    ];
    plan.layers[1].paths = vec![
        rect_loop(1.0, 19.0, 2.0, true, overhangs),
        rect_loop(2.0, 18.0, 2.0, false, Vec::new()),
        rect_loop(3.0, 17.0, 2.0, false, Vec::new()),
    ];

    // Even under InnerOuterInner, the overhanging outer wall (band >= 2) must print AFTER BOTH inners.
    refresh_volumes(&intent, &mut plan);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    let outer_pos = plan.layers[1].paths.iter().position(|p| p.exposed).unwrap();
    assert_eq!(
        outer_pos, 2,
        "overhanging outer wall must print after all inner walls"
    );

    let program = emit_text(&plan, &intent, &cancel).unwrap();
    verify(&program, &plan, &intent, &cancel).unwrap();
    // Band 2 fan (~178) and band 4 fan (255) must appear, and band 2/4 feeds (2100 / 720 mm/min) must appear.
    assert!(program.contains("M106 S178\n"), "{program}");
    assert!(program.contains("M106 S255\n"), "{program}");
    assert!(program.contains("F2100"), "{program}");
    assert!(program.contains("F720"), "{program}");
    // Tampering with overhang fan or overhang feed must fail independent verification.
    let bad_fan = program.replacen("M106 S178\n", "M106 S100\n", 1);
    assert!(verify(&bad_fan, &plan, &intent, &cancel).is_err());
    let bad_feed = program.replacen("F2100", "F6000", 1);
    assert!(verify(&bad_feed, &plan, &intent, &cancel).is_err());
}

#[test]
fn wipe_while_retracting_sloped_zhop_and_avoid_crossing_walls_verify_independently() {
    let (mut intent, mut plan) = fixture();
    let cancel = AtomicBool::new(false);
    intent.recipe.seam_policy = SeamPolicy::AlignedCorner;
    intent.recipe.process.avoid_crossing_walls = true;
    intent.recipe.process.retraction = RetractionPolicy::Enabled {
        distance_mm: 0.8,
        speed_mm_s: 20.0,
        minimum_travel_mm: 1.0,
        z_hop_mm: 0.4,
        wipe_distance_mm: 1.5,
        z_hop_style: ZHopStyle::Sloped,
    };
    // U-shaped outer wall enclosing [1..19]x[1..19] with a deep top notch [7..13]x[10..19].
    let u_wall = DepositionPath {
        material_domain: None,
        kind: DepositionKind::Perimeter,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![
            [1.0, 1.0, 1.0],
            [19.0, 1.0, 1.0],
            [19.0, 19.0, 1.0],
            [13.0, 19.0, 1.0],
            [13.0, 10.0, 1.0],
            [7.0, 10.0, 1.0],
            [7.0, 19.0, 1.0],
            [1.0, 19.0, 1.0],
            [1.0, 1.0, 1.0],
        ],
        arcs: Vec::new(),
        exposed: true,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    };
    // Two interior roads in the left and right arms of the U (along X for layer 0): direct travel crosses the notch!
    let left_arm = DepositionPath {
        material_domain: None,
        kind: DepositionKind::SolidFill,
        owner: None,
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![[2.0, 15.0, 1.0], [6.0, 15.0, 1.0]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    };
    let right_arm = DepositionPath {
        material_domain: None,
        kind: DepositionKind::SolidFill,
        owner: None,
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![[14.0, 15.0, 1.0], [18.0, 15.0, 1.0]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    };
    plan.layers.truncate(1);
    plan.layers[0].paths = vec![u_wall, left_arm, right_arm];
    refresh_volumes(&intent, &mut plan);

    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    // AlignedCorner must pick one of the two reflex corners (7, 10) or (13, 10) on the U-wall!
    let u_start = plan.layers[0]
        .paths
        .iter()
        .find(|p| p.exposed)
        .unwrap()
        .points_mm[0];
    assert!(
        (u_start[1] - 10.0).abs() < 1e-6
            && ((u_start[0] - 7.0).abs() < 1e-6 || (u_start[0] - 13.0).abs() < 1e-6),
        "U-wall seam must hide in reflex notch corner, got {u_start:?}"
    );

    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    assert!(report.retraction_count >= 1);
    // Must contain a wipe-retract move (G1 X.. Y.. Z.. E.. F1200) and a sloped Z-hop (Z1.4).
    let wipe_line = program
        .lines()
        .find(|l| l.starts_with("G1 X") && l.contains("F1200"))
        .expect("wipe-while-retracting line");
    assert!(program.contains("Z1.4"), "{program}");
    // Tampering with wipe coordinates or Z-hop height must be rejected independently.
    let bad_wipe = program.replacen(wipe_line, "G1 E-0.8 F1200", 1);
    assert!(verify(&bad_wipe, &plan, &intent, &cancel).is_err());
    let bad_hop = program.replacen("Z1.4", "Z1.0", 1);
    assert!(verify(&bad_hop, &plan, &intent, &cancel).is_err());
}

#[test]
fn scarf_seam_ramps_z_and_conserves_flow_on_smooth_contours_with_tamper_rejection() {
    let (mut intent, mut plan) = fixture();
    intent.recipe.scarf_seam = ScarfSeamPolicy::SmoothContours {
        length_mm: 8.0,
        start_height_fraction: 0.15,
    };
    intent.recipe.seam_policy = SeamPolicy::AlignedCorner;
    let cancel = AtomicBool::new(false);
    // Build a smooth 32-gon circle of radius 10 mm (circumference ~62.8 mm >= 16 mm) on layers 0 & 1.
    let circle_pts = |z: f64| -> Vec<[f64; 3]> {
        let mut pts = Vec::with_capacity(33);
        for i in 0..32 {
            let a = std::f64::consts::TAU * (i as f64) / 32.0;
            pts.push([20.0 + 10.0 * a.cos(), 20.0 + 10.0 * a.sin(), z]);
        }
        pts.push(pts[0]);
        pts
    };
    let make_loop = |lower_z: f64, z: f64| DepositionPath {
        material_domain: None,
        kind: DepositionKind::Perimeter,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [lower_z, z],
        points_mm: circle_pts(z),
        arcs: Vec::new(),
        exposed: true,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    };
    plan.layers.truncate(2);
    plan.layers[0].paths = vec![make_loop(0.0, 1.0)];
    plan.layers[1].paths = vec![make_loop(1.0, 2.0)];
    refresh_volumes(&intent, &mut plan);

    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    // Layer 0 is never scarfed; Layer 1 smooth circle gets a scarf prefix.
    assert_eq!(
        scarf_prefix_edge_count(intent.recipe.scarf_seam, 0, &plan.layers[0].paths[0]),
        0
    );
    let prefix_k = scarf_prefix_edge_count(intent.recipe.scarf_seam, 1, &plan.layers[1].paths[0]);
    assert!(
        prefix_k >= 4,
        "expected >=4 scarf ramp edges, got {prefix_k}"
    );

    let program = emit_text(&plan, &intent, &cancel).unwrap();
    let report = verify(&program, &plan, &intent, &cancel).unwrap();
    // Segment count includes layer 0 (32) + layer 1 (32 + prefix_k overlap tail).
    assert_eq!(report.deposition_segments as usize, 64 + prefix_k);
    // Must contain the initial scarf entry height Z1.15 (= 1.0 + 0.15 * 1.0).
    assert!(
        program.contains("Z1.15"),
        "expected scarf start Z1.15 in:\n{program}"
    );
    // Tampering with the scarf Z ramp must be independently rejected.
    let tampered_z = program.replacen("Z1.15", "Z2", 1);
    assert!(verify(&tampered_z, &plan, &intent, &cancel).is_err());

    // Sharp 90-degree square corners must NOT be scarfed (corners hide seams naturally).
    let square = DepositionPath {
        material_domain: None,
        kind: DepositionKind::Perimeter,
        owner: Some(DepositionOwner::Wall),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [1.0, 2.0],
        points_mm: vec![
            [0.0, 0.0, 2.0],
            [20.0, 0.0, 2.0],
            [20.0, 20.0, 2.0],
            [0.0, 20.0, 2.0],
            [0.0, 0.0, 2.0],
        ],
        arcs: Vec::new(),
        exposed: true,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    };
    assert_eq!(
        scarf_prefix_edge_count(intent.recipe.scarf_seam, 1, &square),
        0
    );
}

#[test]
fn monotonic_top_skin_and_ironing_are_scheduled_and_verified_independently() {
    let (mut intent, mut plan) = fixture();
    intent.recipe.top_surface = TopSurfacePolicy {
        monotonic: true,
        one_wall_top: false,
        ironing: Some(IroningPolicy {
            flow_fraction: 0.10,
            speed_mm_s: 20.0,
            spacing_mm: 0.15,
        }),
        uniform_outer_sheen: false,
    };
    let cancel = AtomicBool::new(false);
    let top_row = |y: f64, x0: f64, x1: f64| DepositionPath {
        material_domain: None,
        kind: DepositionKind::TopSkin,
        owner: Some(DepositionOwner::MandatorySkin {
            skin: ProcessSkinKind::TopSkin,
        }),
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![[x0, y, 1.0], [x1, y, 1.0]],
        arcs: Vec::new(),
        exposed: true,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    };
    let iron_pass = DepositionPath {
        material_domain: None,
        kind: DepositionKind::Ironing,
        owner: None,
        width: WidthProfile::Constant { width_mm: 1.0 },
        physical_z_mm: [0.0, 1.0],
        points_mm: vec![[2.0, 2.0, 1.0], [8.0, 8.0, 1.0]],
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    };
    plan.layers.truncate(1);
    // Deliberately place ironing first and exposed TopSkin rows out of Y order.
    plan.layers[0].paths = vec![
        iron_pass,
        top_row(8.0, 2.0, 10.0),
        top_row(2.0, 2.0, 10.0),
        top_row(5.0, 2.0, 5.0),
        top_row(5.0, 7.0, 10.0),
    ];
    refresh_volumes(&intent, &mut plan);

    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    // Ironing must be scheduled in its own barrier AFTER all TopSkin paths.
    assert_eq!(
        plan.layers[0].paths.last().unwrap().kind,
        DepositionKind::Ironing
    );
    // Exposed TopSkin paths must be in non-decreasing Y order: 2 -> 5 -> 5 -> 8.
    let ys: Vec<f64> = plan.layers[0]
        .paths
        .iter()
        .filter(|p| p.kind == DepositionKind::TopSkin && p.exposed)
        .map(|p| p.points_mm[0][1])
        .collect();
    assert_eq!(ys, vec![2.0, 5.0, 5.0, 8.0]);

    let program = emit_text(&plan, &intent, &cancel).unwrap();
    verify(&program, &plan, &intent, &cancel).unwrap();
    // Ironing must emit exact F1200 (= 20 mm/s * 60).
    assert!(
        program.contains("F1200"),
        "expected ironing feed F1200 in:\n{program}"
    );
    // Tampering with ironing feed must fail verification.
    let bad_iron = program.replacen("F1200", "F2400", 1);
    assert!(verify(&bad_iron, &plan, &intent, &cancel).is_err());

    // Swapping two TopSkin rows out of monotonic order in the plan must fail independent verification.
    let mut bad_plan = plan.clone();
    bad_plan.layers[0].paths.swap(0, 3);
    assert!(verify(&program, &bad_plan, &intent, &cancel).is_err());
}

fn verify_with_mode(
    program: &str,
    plan: &NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    cancel: &AtomicBool,
    mode: super::VerifyMode,
) -> Result<VerificationReport, ManufacturingError> {
    super::verify_reader_with_mode(
        std::io::Cursor::new(program.as_bytes()),
        plan,
        intent,
        cancel,
        None,
        mode,
    )
}

#[test]
fn layer_pauses_and_filament_changes_emit_verify_and_reject_tampering_across_all_dialects() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let (_, base_plan) = complete_fixture();
    let cancel = AtomicBool::new(false);
    // Extend the 2-layer complete fixture to 3 layers (0, 1, 2) so we can pause
    // at layer 1 and swap filament at layer 2.
    let mut plan = base_plan.clone();
    let h = plan.layers[0].z_mm - plan.layers[0].lower_z_mm;
    while plan.layers.len() < 3 {
        let idx = plan.layers.len() as u32;
        let mut layer = plan.layers[(idx as usize) % 2].clone();
        layer.index = idx;
        layer.hatch_course = idx;
        layer.lower_z_mm = f64::from(idx) * h;
        layer.z_mm = f64::from(idx + 1) * h;
        layer.section_z_mm = layer.lower_z_mm + 0.5 * h;
        for path in &mut layer.paths {
            path.physical_z_mm = [layer.lower_z_mm, layer.z_mm];
            for p in &mut path.points_mm {
                p[2] = layer.z_mm;
            }
        }
        plan.layers.push(layer);
    }
    plan.native_geometry.certified_layer_count = plan.layers.len() as u32;
    plan.native_geometry
        .source_feature_coverage
        .disjoint_source_layer_count = plan.layers.len() as u32;

    let cases = [
        (OutputDialect::Marlin2SingleExtruderGcodeV1, "M0", "M600"),
        (
            OutputDialect::PrusaMarlinSingleExtruderGcodeV1,
            "M601",
            "M600",
        ),
        (OutputDialect::KlipperSingleExtruderGcodeV1, "PAUSE", "M600"),
        (OutputDialect::BambuLabGcode3mfV1, "M400 U1", "M400 U1"),
    ];
    for (dialect, expected_pause, expected_swap) in cases {
        let setup = catalog
            .setups
            .iter()
            .find(|s| s.machine.is_some() && s.printer.capabilities.output_dialect == dialect)
            .unwrap_or_else(|| panic!("missing setup for {dialect:?}"));
        let setup_id = setup.id.as_str();
        let mut intent = shipped_dialect(setup);
        intent.recipe.layer_pauses = vec![
            LayerPause {
                layer_index: 1,
                kind: LayerPauseKind::Pause,
                message: Some("Insert M3 nut".into()),
            },
            LayerPause {
                layer_index: 2,
                kind: LayerPauseKind::FilamentChange,
                message: None,
            },
        ];
        refresh_volumes(&intent, &mut plan);
        crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
        let program = emit_text(&plan, &intent, &cancel).unwrap();
        assert!(
            program.contains(&format!("M117 Insert M3 nut\n{expected_pause}\n")),
            "{setup_id}: expected pause sequence in:\n{program}"
        );
        assert!(
            program.contains(&format!("\n{expected_swap}\n")),
            "{setup_id}: expected swap command {expected_swap} in:\n{program}"
        );
        let serial = verify_with_mode(
            &program,
            &plan,
            &intent,
            &cancel,
            super::VerifyMode::ForceSerial,
        )
        .unwrap_or_else(|e| panic!("{setup_id} serial failed: {e}"));
        let parallel = verify_with_mode(
            &program,
            &plan,
            &intent,
            &cancel,
            super::VerifyMode::ForceParallel,
        )
        .unwrap_or_else(|e| panic!("{setup_id} parallel failed: {e}"));
        assert_eq!(serial, parallel, "{setup_id} serial/parallel mismatch");

        // Tamper 1: removing the pause command must fail both serial and parallel verification.
        let removed = program.replacen(&format!("\n{expected_pause}\n"), "\n", 1);
        assert!(
            verify_with_mode(
                &removed,
                &plan,
                &intent,
                &cancel,
                super::VerifyMode::ForceSerial,
            )
            .is_err(),
            "{setup_id}: deleted pause should fail serial verification"
        );
        assert!(
            verify_with_mode(
                &removed,
                &plan,
                &intent,
                &cancel,
                super::VerifyMode::ForceParallel,
            )
            .is_err(),
            "{setup_id}: deleted pause should fail parallel verification"
        );

        // Tamper 2: mutating the M117 message must fail verification.
        let bad_msg = program.replacen("M117 Insert M3 nut", "M117 Wrong note", 1);
        assert!(verify(&bad_msg, &plan, &intent, &cancel).is_err());

        // Tamper 3: wrong dialect command must fail verification.
        let wrong_cmd = if expected_pause == "M0" {
            "PAUSE"
        } else {
            "M0"
        };
        let swapped = program.replacen(
            &format!("\n{expected_pause}\n"),
            &format!("\n{wrong_cmd}\n"),
            1,
        );
        assert!(verify(&swapped, &plan, &intent, &cancel).is_err());

        // Tamper 4: undeclared extra pause must fail verification.
        let extra = program.replacen(
            &format!("\n{expected_swap}\n"),
            &format!("\n{expected_swap}\n{expected_swap}\n"),
            1,
        );
        assert!(verify(&extra, &plan, &intent, &cancel).is_err());

        // Out-of-range layer index must be explicitly refused.
        let mut oob = intent.clone();
        oob.recipe.layer_pauses = vec![LayerPause {
            layer_index: 99,
            kind: LayerPauseKind::Pause,
            message: None,
        }];
        assert!(plan.validate(&oob).is_err());
    }

    // DiagnosticBodyOnly workflow must explicitly refuse layer pauses.
    let (mut diag_intent, _) = fixture();
    diag_intent.recipe.layer_pauses = vec![LayerPause {
        layer_index: 1,
        kind: LayerPauseKind::Pause,
        message: None,
    }];
    assert!(diag_intent.validate().is_err());
}

#[test]
fn bambu_non_ams_parallel_verifier_matches_serial_and_rejects_marker_tampering() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let setup = catalog
        .setups
        .iter()
        .find(|s| s.id == "bambulab.x1c.04")
        .unwrap();
    let intent = shipped_dialect(setup);
    let (_, base_plan) = complete_fixture();
    let mut plan = base_plan.clone();
    let h = plan.layers[0].z_mm - plan.layers[0].lower_z_mm;
    while plan.layers.len() < 4 {
        let idx = plan.layers.len() as u32;
        let mut layer = plan.layers[(idx as usize) % 2].clone();
        layer.index = idx;
        layer.hatch_course = idx;
        layer.lower_z_mm = f64::from(idx) * h;
        layer.z_mm = f64::from(idx + 1) * h;
        layer.section_z_mm = layer.lower_z_mm + 0.5 * h;
        for path in &mut layer.paths {
            path.physical_z_mm = [layer.lower_z_mm, layer.z_mm];
            for p in &mut path.points_mm {
                p[2] = layer.z_mm;
            }
        }
        plan.layers.push(layer);
    }
    plan.native_geometry.certified_layer_count = plan.layers.len() as u32;
    plan.native_geometry
        .source_feature_coverage
        .disjoint_source_layer_count = plan.layers.len() as u32;
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    let program = emit_text(&plan, &intent, &cancel).unwrap();

    let serial = verify_with_mode(
        &program,
        &plan,
        &intent,
        &cancel,
        super::VerifyMode::ForceSerial,
    )
    .unwrap();
    let parallel = verify_with_mode(
        &program,
        &plan,
        &intent,
        &cancel,
        super::VerifyMode::ForceParallel,
    )
    .unwrap();
    assert_eq!(serial, parallel);

    // Tamper checks under ForceParallel:
    // 1. Missing layer marker M73 L2
    let no_l2 = program.replacen("M73 L2\n", "", 1);
    assert!(
        verify_with_mode(
            &no_l2,
            &plan,
            &intent,
            &cancel,
            super::VerifyMode::ForceParallel,
        )
        .is_err()
    );
    // 2. Missing layer notification M991 S0 P1
    let no_notify = program.replacen("M991 S0 P1\n", "", 1);
    assert!(
        verify_with_mode(
            &no_notify,
            &plan,
            &intent,
            &cancel,
            super::VerifyMode::ForceParallel,
        )
        .is_err()
    );
    // 3. Missing final 100% progress marker M73 P100 R0
    let no_end_progress = program.replacen("M73 P100 R0\n", "", 1);
    assert!(
        verify_with_mode(
            &no_end_progress,
            &plan,
            &intent,
            &cancel,
            super::VerifyMode::ForceParallel,
        )
        .is_err()
    );
}

#[test]
fn custom_start_and_end_gcode_emit_verify_and_reject_tampering() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let setup = catalog
        .setups
        .iter()
        .find(|s| s.id == "prusa.mk4s.04")
        .unwrap();
    let mut intent = shipped_dialect(setup);
    let dialect = intent.printer.capabilities.output_dialect;
    let JobWorkflow::CompleteMarlin { job } = &mut intent.printer.workflow else {
        panic!("expected complete workflow");
    };
    job.lifecycle
        .set_custom_start_gcode(
            "M117 Start {nozzle_temperature_c}C / {bed_temperature_c}C\n; custom start note",
            dialect,
        )
        .unwrap();
    job.lifecycle
        .set_custom_end_gcode("M300 S440 P150\n; custom end note", dialect)
        .unwrap();
    // Invalid placeholder must be rejected up front.
    assert!(
        job.lifecycle
            .set_custom_start_gcode("M117 {unknown_placeholder}", dialect)
            .is_err()
    );

    let (_, mut plan) = complete_fixture();
    refresh_volumes(&intent, &mut plan);
    let cancel = AtomicBool::new(false);
    crate::realization::canonicalize(&mut plan, &intent, &cancel).unwrap();
    let program = emit_text(&plan, &intent, &cancel).unwrap();
    assert!(
        program.contains("M117 Start 200C / 60C\n; custom start note\n"),
        "expected expanded custom start block in:\n{program}"
    );
    assert!(
        program.contains("M300 S440 P150\n; custom end note\n"),
        "expected custom end block in:\n{program}"
    );
    let serial = verify_with_mode(
        &program,
        &plan,
        &intent,
        &cancel,
        super::VerifyMode::ForceSerial,
    )
    .unwrap();
    let parallel = verify_with_mode(
        &program,
        &plan,
        &intent,
        &cancel,
        super::VerifyMode::ForceParallel,
    )
    .unwrap();
    assert_eq!(serial, parallel);

    // Mutating either custom start or custom end G-code must fail independent verification.
    let bad_start = program.replacen("M117 Start 200C / 60C", "M117 Tampered", 1);
    assert!(verify(&bad_start, &plan, &intent, &cancel).is_err());
    let bad_end = program.replacen("M300 S440 P150", "M300 S880 P150", 1);
    assert!(verify(&bad_end, &plan, &intent, &cancel).is_err());
}
