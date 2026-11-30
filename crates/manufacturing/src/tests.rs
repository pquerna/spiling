// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use super::*;
use spiling_contracts::geometry::{AabbMm, OccurrenceId, RigidPoseMm, SourceHash};
use spiling_contracts::process::{
    ProcessAction, ProcessLayer, ProcessLayerId, ProcessOperation, ProcessOperationId,
    ProcessSelector, ProcessValue,
};
use spiling_contracts::surface::SurfaceScope;

/// Bundle document bytes as persisted beside the program artifact.
fn encode(result: &ManufacturingResult) -> Vec<u8> {
    let mut bytes = Vec::new();
    spiling_contracts::manufacturing::encode_bundle(&result.bundle, &mut bytes).unwrap();
    bytes
}
/// Saved-return pairing: a freshly decoded bundle with the retained program.
fn reload(bytes: &[u8], program: &ChunkSource) -> ManufacturingResult {
    ManufacturingResult::new(decode_bundle(bytes).unwrap(), program.clone()).unwrap()
}
/// Programs in these tests are edited as text.
fn chunks(program: &str) -> ChunkSource {
    ChunkSource::from_slice(program.as_bytes(), u64::MAX).unwrap()
}
/// Replace a result's program and its descriptor together, so the verifier
/// itself, not the descriptor binding, judges the edited bytes.
fn with_program(result: &ManufacturingResult, program: &str) -> ManufacturingResult {
    let mut edited = result.clone();
    edited.program = chunks(program);
    edited.bundle.program = crate::program_descriptor(&edited.program);
    edited
}

fn intent() -> ManufacturingIntent {
    ManufacturingIntent {
        hardware: None,
        material_profile: None,
        printer: PrinterSpecification {
            schema_version: MANUFACTURING_SCHEMA_VERSION,
            id: "software-cartesian".into(),
            revision: "1".into(),
            name: "Software validation only".into(),
            coordinate_frame: PrinterCoordinateFrame::RightHandedMillimetres,
            build_envelope: AabbMm::new([-20.0, -20.0, 0.0], [200.0, 200.0, 100.0]).unwrap(),
            components: vec![],
            capabilities: PrinterCapabilities {
                motion_space: MotionSpace::CartesianXyz,
                extruders: 1,
                output_dialect: OutputDialect::CartesianAbsoluteGcodeV1,
                generated_supports: false,
                arc_moves: false,
            },
            workflow: JobWorkflow::DiagnosticBodyOnly,
            nozzle_diameter_mm: 0.4,
            motion_resolution: spiling_contracts::manufacturing::MotionResolution {
                xy_mm: 0.0125,
                z_mm: 0.0025,
            },
            deposition_limits: spiling_contracts::manufacturing::DepositionLimits {
                min_bead_width_mm: 0.3,
                max_bead_width_mm: 0.75,
                min_bead_height_mm: 0.0025,
                // Test-only envelope leaves room for actual commanded width
                // and height enclosures; this is not a process-boundary test.
                max_bead_height_mm: 0.5,
            },
            max_print_feed_mm_s: 200.0,
            max_travel_feed_mm_s: 200.0,
            max_volumetric_flow_mm3_s: 100.0,
            bed_exclusions: vec![],
        },
        recipe: PlanarPrintRecipe {
            id: "solid".into(),
            revision: "1".into(),
            material_id: "nominal".into(),
            material_revision: "1".into(),
            filament_diameter_mm: 1.75,
            layer_height_mm: 0.4,
            layer_height_policy: LayerHeightPolicy::ProtectedMaximum,
            bead_width_mm: 0.6,
            sparse_infill: spiling_contracts::manufacturing::SparseInfillPolicy::Fine,
            perimeter_count: 1,
            seam_policy: SeamPolicy::Nearest,
            rectilinear_axis: RectilinearAxisPolicy::AlternatingXY,
            top_skin_axis: RectilinearAxisPolicy::AlternatingXY,
            infill_fraction: 1.0,
            top_skin_thickness_mm: 0.8,
            bottom_skin_thickness_mm: 0.8,
            print_speed_mm_s: 20.0,
            travel_speed_mm_s: 100.0,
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
    }
}
struct Scene {
    id: ProjectId,
    definitions: BTreeMap<DefinitionId, Arc<spiling_geometry::source::SourceDefinition>>,
    stored: Vec<StoredDefinition>,
    occurrences: Vec<OccurrenceRecord>,
    surface_overlays: spiling_contracts::surface::SurfaceOverlays,
    process_document: spiling_contracts::process::ProcessDocument,
    surface_images:
        BTreeMap<spiling_contracts::geometry::SourceHash, Arc<spiling_surface_fields::HeightImage>>,
}
fn cached_step_definition(bytes: &[u8]) -> Arc<spiling_geometry::source::SourceDefinition> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<
        Mutex<HashMap<SourceHash, Arc<spiling_geometry::source::SourceDefinition>>>,
    > = OnceLock::new();
    let key = SourceHash::from_bytes(bytes);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(existing) = cache.lock().unwrap().get(&key) {
        return Arc::clone(existing);
    }
    let parsed = Arc::new(spiling_geometry::source::SourceDefinition::from(
        spiling_geometry::from_step_bytes_with_cancel(bytes, &AtomicBool::new(false)).unwrap(),
    ));
    cache.lock().unwrap().insert(key, Arc::clone(&parsed));
    parsed
}

impl Scene {
    fn new(bytes: &[u8], poses: &[RigidPoseMm]) -> Self {
        let native = cached_step_definition(bytes);
        let id = native.id().clone();
        let mut provenance = native.provenance().clone();
        provenance.source_name = "operator captured source.step".into();
        Self {
            id: ProjectId::default(),
            surface_overlays: spiling_contracts::surface::SurfaceOverlays::empty(),
            process_document: spiling_contracts::process::ProcessDocument::empty(),
            surface_images: BTreeMap::new(),
            stored: vec![StoredDefinition {
                definition_id: id.clone(),
                provenance,
            }],
            occurrences: poses
                .iter()
                .enumerate()
                .map(|(i, p)| OccurrenceRecord {
                    occurrence_id: OccurrenceId::new(i as u32 + 1).unwrap(),
                    definition_id: id.clone(),
                    pose: *p,
                })
                .collect(),
            definitions: BTreeMap::from([(id, native)]),
        }
    }
    fn set_process_fractions(&mut self, fractions: &[f64]) {
        assert_eq!(fractions.len(), self.occurrences.len());
        self.process_document.layers = self
            .occurrences
            .iter()
            .zip(fractions)
            .enumerate()
            .map(|(index, (occurrence, &fraction))| ProcessLayer {
                layer_id: ProcessLayerId::new(index as u32 + 1).unwrap(),
                scope: SurfaceScope::Occurrence {
                    occurrence_id: occurrence.occurrence_id,
                    expected_definition_id: occurrence.definition_id.clone(),
                },
                enabled: true,
                operations: vec![ProcessOperation {
                    operation_id: ProcessOperationId::new(index as u32 + 1).unwrap(),
                    selector: ProcessSelector::WholeOwnedVolume,
                    interface: None,
                    action: ProcessAction::Replace {
                        value: ProcessValue::SparseFraction { fraction },
                    },
                }],
            })
            .collect();
    }
    fn compile(
        &self,
        intent: &ManufacturingIntent,
    ) -> Result<ManufacturingResult, ManufacturingError> {
        compile(self.input(intent), &AtomicBool::new(false))
    }
    fn input<'a>(&'a self, intent: &'a ManufacturingIntent) -> CompilerInput<'a> {
        CompilerInput {
            project_id: &self.id,
            revision: ProjectRevision(7),
            definitions: &self.definitions,
            stored_definitions: &self.stored,
            occurrences: &self.occurrences,
            intent,
            surface_overlays: &self.surface_overlays,
            process_document: &self.process_document,
            surface_images: &self.surface_images,
            working_set: crate::WorkingSet::UNMEASURED,
        }
    }
}
const BOX: &[u8] = include_bytes!("../../../fixtures/geometry/box-mm.step");
const CYLINDER: &[u8] = include_bytes!("../../../fixtures/geometry/cylinder.step");
const HOLE: &[u8] = include_bytes!("../../../fixtures/geometry/through-hole.step");

#[test]
fn preferred_layer_goal_compiles_thicker_output_and_fresh_replay_preserves_the_assessment() {
    let scene = Scene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut requested = intent();
    requested.printer.deposition_limits.min_bead_height_mm = 0.1;
    requested.recipe.layer_height_mm = 0.05;
    requested.recipe.layer_height_policy = LayerHeightPolicy::Preferred;
    let limits = requested.printer.deposition_limits;
    let eligibility = preflight(&scene.input(&requested), &AtomicBool::new(false)).unwrap();
    assert_eq!(eligibility.disposition, PreflightDisposition::Admitted);
    assert!(
        eligibility
            .checks
            .iter()
            .any(|c| c.code == "layer_height_goal_adjusted" && !c.required)
    );
    let bundle = scene.compile(&requested).unwrap();
    assert_eq!(bundle.provenance.intent, requested);
    assert_eq!(bundle.provenance.intent.printer.deposition_limits, limits);
    let assessment = &bundle.verification.layer_height;
    assert_eq!(assessment.requested_mm, 0.05);
    assert_eq!(assessment.selected_mm, 0.1);
    assert_eq!(assessment.reason, LayerHeightReason::ProcessMinimum);
    assert!(
        assessment.realized_min_mm
            >= 0.1 - spiling_contracts::manufacturing::program_coordinates::LATTICE_ARITHMETIC_SLACK_MM
    );
    assert!(assessment.realized_max_mm <= limits.max_bead_height_mm);
    assert_eq!(
        assessment.differing_layer_count,
        bundle.plan.layers.len() as u32
    );
    assert_eq!(assessment.first_differing_layer, Some(0));
    assert_eq!(bundle.plan.layers[0].lower_z_mm, 0.0);
    assert!((bundle.plan.layers.last().unwrap().z_mm - 8.0).abs() < 0.000001);
    let bytes = encode(&bundle);
    let saved = reload(&bytes, &bundle.program);
    let fresh = inspect_bundle(
        &saved,
        &SourceHash::from_bytes(&bytes),
        VerificationOutput::ReportOnly,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fresh.report.layer_height, *assessment);
    let mut falsely_met = saved.clone();
    falsely_met.verification.layer_height.requested_mm = 0.1012655;
    falsely_met.verification.layer_height.selected_mm = 0.1012655;
    falsely_met.verification.layer_height.reason = LayerHeightReason::Requested;
    falsely_met.verification.layer_height.differing_layer_count = 0;
    falsely_met.verification.layer_height.first_differing_layer = None;
    falsely_met.verification.layer_height.validate().unwrap();
    assert!(falsely_met.validate().is_err());
    let mut protected = requested;
    protected.recipe.layer_height_policy = LayerHeightPolicy::ProtectedMaximum;
    assert!(protected.validate().is_err());
    assert!(scene.compile(&protected).is_err());
}

fn surface_color_intent(scene: &Scene) -> ManufacturingIntent {
    let mut intent: ManufacturingIntent = serde_json::from_str(include_str!(
        "../../../fixtures/manufacturing/fixed-dual.intent.json"
    ))
    .unwrap();
    let native = scene.definitions.values().next().unwrap().native().unwrap();
    let occurrence = &scene.occurrences[0];
    let face = native
        .faces()
        .iter()
        .find(|face| {
            native
                .vertical_wall_face(&face.face_id)
                .is_ok_and(|f| f.outward_normal[1] < -0.5)
        })
        .unwrap();
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    job.assignments.truncate(1);
    job.assignments[0].material = OccurrenceMaterial::Uniform {
        material_id: job.tools[1].material.id.clone(),
    };
    let bounds = native.bounds_mm();
    job.assignments[0].work_envelope_mm = AabbMm::new(
        std::array::from_fn(|i| bounds.min[i] + occurrence.pose.translation_mm[i] - 1.0),
        std::array::from_fn(|i| bounds.max[i] + occurrence.pose.translation_mm[i] + 1.0),
    )
    .unwrap();
    job.surface_constructions = vec![SurfaceColorConstruction {
        optical_origin: None,
        occurrence_id: occurrence.occurrence_id,
        definition_id: occurrence.definition_id.clone(),
        source_hash: native.provenance().source_hash.clone(),
        faces: vec![SurfaceColorFace {
            mask: None,
            face_id: face.face_id.clone(),
            skin_depth_mm: 1.2,
            backing_depth_mm: 1.2,
        }],
        shell: OccurrenceMaterial::Uniform {
            material_id: job.tools[0].material.id.clone(),
        },
        white_material_id: job.tools[1].material.id.clone(),
    }];
    intent
}

fn functional_material_intent(scene: &Scene) -> ManufacturingIntent {
    let mut intent = surface_color_intent(scene);
    intent.recipe.infill_fraction = 1.0;
    intent.recipe.perimeter_count = 1;
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    let color = job.surface_constructions.remove(0);
    job.functional_construction = Some(FunctionalMaterialConstruction {
        occurrence_id: color.occurrence_id,
        definition_id: color.definition_id,
        source_hash: color.source_hash,
        face_id: color.faces[0].face_id.clone(),
        material_id: job.tools[0].material.id.clone(),
        base_material_id: job.tools[1].material.id.clone(),
        interface_policy: FunctionalInterfacePolicy::DeclaredSameFamily,
        face_patch: None,
        minimum_pure_depth_mm: 5.0,
        minimum_solid_base_root_depth_mm: 0.8,
        join: PlanarTKeyJoin {
            reach_into_region_mm: 1.6,
            reach_into_base_mm: 1.6,
            pitch_mm: 6.4,
            stem_width_mm: 1.6,
            head_width_mm: 4.8,
            head_depth_mm: 1.2,
            edge_margin_mm: 1.2,
            end_collar_height_mm: 1.2,
            collar_head_width_mm: 3.2,
        },
    });
    intent
}

fn sparse_functional_intent(scene: &Scene) -> ManufacturingIntent {
    let native = scene.definitions.values().next().unwrap().native().unwrap();
    let face_id = native
        .faces()
        .iter()
        .find(|face| {
            native
                .vertical_wall_face(&face.face_id)
                .is_ok_and(|frame| frame.outward_normal[0] == -1.0)
        })
        .unwrap()
        .face_id
        .clone();
    let mut requested = functional_material_intent(scene);
    let JobWorkflow::FixedDualMarlin { job } = &mut requested.printer.workflow else {
        unreachable!()
    };
    job.functional_construction.as_mut().unwrap().face_id = face_id;
    requested.recipe.infill_fraction = 0.2;
    requested
}

#[test]
fn functional_sparse_parent_retains_solid_root_and_inherited_infill() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    let mut requested = sparse_functional_intent(&scene);
    let sparse = scene.compile(&requested).unwrap();
    let frame = sparse.plan.functional_material_frame.as_ref().unwrap();
    assert_eq!(frame.solid_base_zones.len(), 1);
    assert_eq!(
        frame.solid_base_zones[0].kind,
        FunctionalBaseSolidZoneKind::Root
    );
    assert!(sparse.plan.layers.iter().any(|layer| {
        layer
            .region_coverage
            .process_regions
            .iter()
            .any(|region| region.functional_solid_zone == Some(0) && region.fraction == 1.0)
            && layer.region_coverage.process_regions.iter().any(|region| {
                region
                    .material_domain
                    .is_some_and(|owner| owner.role == MaterialConstructionRole::FunctionalBase)
                    && region.functional_solid_zone.is_none()
                    && region.fraction == 0.2
            })
    }));
    assert!(
        sparse
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .any(|path| path.kind == DepositionKind::SparseFill)
    );
    requested.recipe.infill_fraction = 1.0;
    let solid = scene.compile(&requested).unwrap();
    let volume = |bundle: &ManufacturingBundle| {
        bundle
            .plan
            .layers
            .iter()
            .map(|layer| layer.region_coverage.nominal_deposition_volume_mm3)
            .sum::<f64>()
    };
    assert!(volume(&sparse) < volume(&solid));
}

#[test]
fn functional_sparse_parent_rejects_matched_program_and_plan_row_deletion() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    let requested = sparse_functional_intent(&scene);
    let bundle = scene.compile(&requested).unwrap();
    for role in [
        MaterialConstructionRole::FunctionalRegion,
        MaterialConstructionRole::FunctionalBase,
    ] {
        let mut changed = bundle.plan.clone();
        let layer = changed
            .layers
            .iter_mut()
            .find(|layer| {
                layer
                    .region_coverage
                    .process_regions
                    .iter()
                    .any(|region| region.functional_solid_zone == Some(0))
            })
            .unwrap();
        let mut candidates = 0;
        let mut removed = 0;
        layer.paths.retain(|path| {
            let target = path.kind == DepositionKind::SolidFill
                && path
                    .material_domain
                    .is_some_and(|domain| domain.role == role)
                && matches!(path.owner, Some(DepositionOwner::Regional { .. }))
                && !layer
                    .skin_command_fits
                    .iter()
                    .flat_map(|domain| &domain.fits)
                    .any(|fit| fit.fitted_mm.as_slice() == path.points_mm.as_slice());
            if !target {
                return true;
            }
            candidates += 1;
            if candidates % 2 == 0 {
                removed += 1;
                return false;
            }
            true
        });
        assert!(removed > 0, "no removable {role:?} rows");
        let error = assert_reemitted_interface_refuses(changed, &requested);
        assert!(
            error.message.contains("no complete common legal phase"),
            "{role:?}: {error:?}"
        );
    }
    let mut changed = bundle.plan.clone();
    let layer = changed
        .layers
        .iter_mut()
        .filter(|layer| layer.lower_z_mm > 2.0 && layer.z_mm < 6.0)
        .find(|layer| {
            layer
                .paths
                .iter()
                .any(|path| path.owner == Some(DepositionOwner::Wall))
        })
        .unwrap();
    let wall = layer
        .paths
        .iter_mut()
        .find(|path| path.owner == Some(DepositionOwner::Wall))
        .unwrap();
    let last = wall.points_mm.len() - 1;
    for axis in 0..2 {
        wall.points_mm[last][axis] +=
            (wall.points_mm[last - 1][axis] - wall.points_mm[last][axis]) * 0.01;
    }
    let error = assert_reemitted_interface_refuses(changed, &requested);
    assert!(error.message.contains("closed"), "{error:?}");

    let mut changed = bundle.plan.clone();
    let root = &mut changed
        .functional_material_frame
        .as_mut()
        .unwrap()
        .solid_base_zones[0];
    root.inward_depth_mm[0] += 0.125;
    root.inward_depth_mm[1] += 0.125;
    let error = assert_reemitted_interface_refuses(changed, &requested);
    assert!(
        error.message.contains("functional solid demand"),
        "{error:?}"
    );
}

#[test]
fn functional_sparse_parent_density_and_face_directions() {
    for (axis, sign, fraction) in [
        (0, -1.0, 0.15),
        (0, 1.0, 0.3),
        (1, -1.0, 1.0),
        (1, 1.0, 0.6),
    ] {
        let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
        let native = scene.definitions.values().next().unwrap().native().unwrap();
        let face_id = native
            .faces()
            .iter()
            .find(|face| {
                native
                    .vertical_wall_face(&face.face_id)
                    .is_ok_and(|frame| frame.outward_normal[axis] == sign)
            })
            .unwrap()
            .face_id
            .clone();
        let mut requested = sparse_functional_intent(&scene);
        requested.recipe.infill_fraction = fraction;
        let JobWorkflow::FixedDualMarlin { job } = &mut requested.printer.workflow else {
            unreachable!()
        };
        job.functional_construction.as_mut().unwrap().face_id = face_id;
        let bundle = scene.compile(&requested).unwrap_or_else(|error| {
            panic!("axis {axis}, sign {sign}, density {fraction}: {error:?}")
        });
        assert!(
            fraction == 1.0
                || bundle
                    .plan
                    .layers
                    .iter()
                    .flat_map(|layer| &layer.region_coverage.process_regions)
                    .any(|region| region.functional_solid_zone.is_some() && region.fraction == 1.0)
        );
        assert!(
            bundle
                .plan
                .layers
                .iter()
                .flat_map(|layer| &layer.region_coverage.process_regions)
                .any(|region| region
                    .material_domain
                    .is_some_and(|owner| owner.role == MaterialConstructionRole::FunctionalBase)
                    && region.functional_solid_zone.is_none()
                    && region.fraction == fraction)
        );
    }
}

#[test]
fn functional_sparse_parent_actual_bridge_recovery_preserves_protected_ownership() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    for patch in [
        None,
        Some(FunctionalFacePatch {
            horizontal_mm: [0.0, 10.0],
            source_z_mm: [1.2, 6.8],
        }),
    ] {
        let mut requested = sparse_functional_intent(&scene);
        requested.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
        requested.recipe.top_skin_axis = RectilinearAxisPolicy::X;
        requested.recipe.process.max_bridge_span_mm = 15.0;
        let JobWorkflow::FixedDualMarlin { job } = &mut requested.printer.workflow else {
            unreachable!()
        };
        job.functional_construction.as_mut().unwrap().face_patch = patch;
        let bundle = scene.compile(&requested).unwrap();
        assert!(
            bundle
                .plan
                .layers
                .iter()
                .flat_map(|layer| &layer.paths)
                .any(|path| path.kind == DepositionKind::Bridge)
        );
        assert!(
            bundle
                .plan
                .layers
                .iter()
                .flat_map(|layer| &layer.region_coverage.process_regions)
                .any(|region| region.functional_solid_zone.is_some() && region.fraction == 1.0)
        );
    }
}

#[test]
fn functional_sparse_parent_localized_landings_and_cover_preserve_density() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    for (case_index, (horizontal, heights)) in [
        ([1.0, 9.0], [1.13, 6.87]),
        ([0.0, 10.0], [0.0, 5.6]),
        ([0.0, 10.0], [2.4, 8.0]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut requested = sparse_functional_intent(&scene);
        requested.recipe.top_skin_axis = RectilinearAxisPolicy::X;
        let JobWorkflow::FixedDualMarlin { job } = &mut requested.printer.workflow else {
            unreachable!()
        };
        job.functional_construction.as_mut().unwrap().face_patch = Some(FunctionalFacePatch {
            horizontal_mm: horizontal,
            source_z_mm: heights,
        });
        let bundle = scene
            .compile(&requested)
            .unwrap_or_else(|error| panic!("U {horizontal:?}, Z {heights:?}: {error:?}"));
        assert!(bundle.verification.verified);
        let frame = bundle.plan.functional_material_frame.as_ref().unwrap();
        for layer in &bundle.plan.layers {
            let zone = frame.solid_base_zones.iter().position(|zone| {
                let snapped = zone.physical_z_mm.map(|z| {
                    spiling_contracts::units::Nm::from_mm(z)
                        .map_or(z, spiling_contracts::units::Nm::to_mm)
                });
                (zone.physical_z_mm[0] <= layer.lower_z_mm && layer.z_mm <= zone.physical_z_mm[1])
                    || (snapped[0] <= layer.lower_z_mm && layer.z_mm <= snapped[1])
            });
            for coverage in &layer.region_coverage.process_regions {
                if coverage
                    .material_domain
                    .is_some_and(|owner| owner.role == MaterialConstructionRole::FunctionalBase)
                {
                    if let Some(index) = coverage.functional_solid_zone {
                        assert_eq!(Some(index as usize), zone);
                        assert_eq!(coverage.fraction, 1.0);
                    } else {
                        assert_eq!(coverage.fraction, 0.2);
                    }
                }
            }
        }
        if case_index == 0 {
            let bytes = encode(&bundle);
            inspect_bundle(
                &reload(&bytes, &bundle.program),
                &SourceHash::from_bytes(&bytes),
                VerificationOutput::ReportOnly,
                &AtomicBool::new(false),
            )
            .unwrap();
        }
    }
}

#[test]
fn functional_region_preserves_five_mm_pure_depth_and_constructs_captive_keys() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    let intent = functional_material_intent(&scene);
    let bundle = scene.compile(&intent).unwrap();
    let frame = bundle.plan.functional_material_frame.as_ref().unwrap();
    assert!(bundle.plan.material_frames.is_empty());
    assert!(frame.key_centers_u_mm.contains(&(frame.width_mm * 0.5)));
    assert!(
        bundle.plan.material_domains.len() >= 6
            && bundle.plan.material_domains.len() <= MAX_MATERIAL_DOMAINS
    );
    assert!(bundle.plan.material_domains.iter().all(|domain| matches!(
        domain.reference.role,
        MaterialConstructionRole::FunctionalRegion | MaterialConstructionRole::FunctionalBase
    )));
    let hash = SourceHash::from_bytes(&encode(&bundle));
    let fresh = inspect_bundle(
        &bundle,
        &hash,
        VerificationOutput::ReportOnly,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(fresh.report.routing.is_some());
    let text = bundle.program_text().unwrap();
    let wrong_tool = text.replacen("T0 S1", "T1 S1", 1);
    assert_ne!(wrong_tool, text);
    assert!(
        verifier::verify(
            &chunks(&wrong_tool),
            &bundle.plan,
            &intent,
            &AtomicBool::new(false)
        )
        .is_err()
    );
}

#[test]
fn functional_localized_patches_preserve_complete_stock_and_replay() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    let native = scene.definitions.values().next().unwrap().native().unwrap();
    for (case_index, (axis, sign, horizontal, heights)) in [
        (1, -1.0, [2.0, 18.0], [1.2, 6.8]),
        (1, -1.0, [4.0, 20.0], [1.13, 6.87]),
        (1, 1.0, [0.0, 16.0], [0.0, 8.0]),
        (0, -1.0, [0.0, 10.0], [1.2, 6.8]),
        (0, 1.0, [1.0, 9.0], [0.0, 8.0]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut requested = functional_material_intent(&scene);
        let face = native
            .faces()
            .iter()
            .find(|info| {
                native
                    .vertical_wall_face(&info.face_id)
                    .is_ok_and(|face| face.outward_normal[axis] == sign)
            })
            .unwrap();
        let JobWorkflow::FixedDualMarlin { job } = &mut requested.printer.workflow else {
            unreachable!()
        };
        let request = job.functional_construction.as_mut().unwrap();
        request.face_id = face.face_id.clone();
        request.face_patch = Some(FunctionalFacePatch {
            horizontal_mm: horizontal,
            source_z_mm: heights,
        });
        let bundle = scene.compile(&requested).unwrap_or_else(|error| {
            panic!("face {axis}/{sign}, U {horizontal:?}, Z {heights:?}: {error:?}")
        });
        assert!(bundle.verification.verified);
        let frame = bundle.plan.functional_material_frame.as_ref().unwrap();
        assert_eq!(frame.selected_u_mm, horizontal);
        assert_eq!(frame.region_z_mm, heights);
        for layer in &bundle.plan.layers {
            let active = heights[0] <= layer.lower_z_mm && layer.z_mm <= heights[1];
            assert_eq!(
                layer.paths.iter().any(|path| path
                    .material_domain
                    .is_some_and(|owner| owner.role == MaterialConstructionRole::FunctionalRegion)),
                active
            );
            for stop in [heights[0], heights[0] + 1.2, heights[1] - 1.2, heights[1]] {
                assert!(!(layer.lower_z_mm < stop && stop < layer.z_mm));
            }
        }
        if case_index == 0 {
            let bytes = encode(&bundle);
            inspect_bundle(
                &reload(&bytes, &bundle.program),
                &SourceHash::from_bytes(&bytes),
                VerificationOutput::ReportOnly,
                &AtomicBool::new(false),
            )
            .unwrap();
        }
    }
}

#[test]
fn functional_patch_refuses_outside_face_small_keys_and_collapsed_collars() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    for patch in [
        FunctionalFacePatch {
            horizontal_mm: [0.0, 21.0],
            source_z_mm: [0.0, 8.0],
        },
        FunctionalFacePatch {
            horizontal_mm: [0.0, 20.0],
            source_z_mm: [-1.0, 8.0],
        },
        FunctionalFacePatch {
            horizontal_mm: [0.0, 20.0],
            source_z_mm: [0.0, 9.0],
        },
        FunctionalFacePatch {
            horizontal_mm: [8.0, 12.0],
            source_z_mm: [0.0, 8.0],
        },
        FunctionalFacePatch {
            horizontal_mm: [2.0, 18.0],
            source_z_mm: [2.0, 4.0],
        },
    ] {
        let mut requested = functional_material_intent(&scene);
        let JobWorkflow::FixedDualMarlin { job } = &mut requested.printer.workflow else {
            unreachable!()
        };
        job.functional_construction.as_mut().unwrap().face_patch = Some(patch);
        assert!(scene.compile(&requested).is_err());
    }
}

#[test]
fn uniform_mixed_material_parts_and_unused_tools_replay_without_contact_policy() {
    for tools in [vec![0], vec![1], vec![0, 1]] {
        let poses = [pose(20.0, 20.0, 0.0), pose(120.0, 20.0, 0.0)];
        let scene = Scene::new(BOX, &poses[..tools.len()]);
        let mut requested: ManufacturingIntent = serde_json::from_str(include_str!(
            "../../../fixtures/manufacturing/fixed-dual.intent.json"
        ))
        .unwrap();
        let JobWorkflow::FixedDualMarlin { job } = &mut requested.printer.workflow else {
            unreachable!()
        };
        job.tools[0].material.polymer_family = "TPU".into();
        job.tools[0].filament_diameter_mm = 2.85;
        job.tools[0].nozzle_temperature_c = 220.0;
        job.assignments.truncate(tools.len());
        for (assignment, &tool) in job.assignments.iter_mut().zip(&tools) {
            assignment.material = OccurrenceMaterial::Uniform {
                material_id: job.tools[tool].material.id.clone(),
            };
        }
        let bundle = scene.compile(&requested).unwrap();
        assert!(bundle.plan.functional_material_frame.is_none());
        assert!(bundle.plan.material_domains.is_empty());
        let bytes = encode(&bundle);
        let fresh = inspect_bundle(
            &reload(&bytes, &bundle.program),
            &SourceHash::from_bytes(&bytes),
            VerificationOutput::ReportOnly,
            &AtomicBool::new(false),
        )
        .unwrap();
        let routing = fresh.report.routing.unwrap();
        for (index, tool) in routing.tools.iter().enumerate() {
            assert_eq!(tool.model_deposition_segments > 0, tools.contains(&index));
            assert_eq!(
                tool.waste_deposition_segments as usize,
                bundle.plan.layers.len()
            );
        }
    }
}

#[test]
fn functional_region_refuses_missing_depth_holes_subresolution_keys_and_changed_source() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    for change in 0..5 {
        let mut intent = functional_material_intent(&scene);
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        let request = job.functional_construction.as_mut().unwrap();
        match change {
            0 => request.minimum_pure_depth_mm = 9.0,
            1 => request.minimum_pure_depth_mm = 5.0 + 2.0_f64.powi(-50),
            2 => request.join.stem_width_mm = 0.1,
            3 => request.source_hash = SourceHash::from_bytes(b"another source"),
            _ => job.tools[0].material.polymer_family = "TPU".into(),
        }
        let failure = scene.compile(&intent).unwrap_err();
        if change == 1 {
            assert_eq!(
                failure.code,
                ManufacturingErrorCode::ProgramCoordinateConditioningFailure
            );
        }
    }
    let hole = Scene::new(HOLE, &[pose(20.0, 20.0, 0.0)]);
    assert!(hole.compile(&functional_material_intent(&hole)).is_err());
}

#[test]
fn mechanical_capture_replays_distinct_polymers_temperatures_and_filament_diameters() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    let mut intent = functional_material_intent(&scene);
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    job.functional_construction
        .as_mut()
        .unwrap()
        .interface_policy = FunctionalInterfacePolicy::MechanicalCapture;
    job.tools[0].material.polymer_family = "TPU".into();
    job.tools[0].material.id = "software-tpu".into();
    job.functional_construction.as_mut().unwrap().material_id = job.tools[0].material.id.clone();
    job.tools[0].filament_diameter_mm = 2.85;
    job.tools[0].nozzle_temperature_c = 220.0;
    let bundle = scene.compile(&intent).unwrap();
    assert_eq!(bundle.provenance.intent, intent);
    let bytes = encode(&bundle);
    let decoded = reload(&bytes, &bundle.program);
    let fresh = inspect_bundle(
        &decoded,
        &SourceHash::from_bytes(&bytes),
        VerificationOutput::ReportOnly,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(fresh.report.routing.is_some());
    let text = decoded.program_text().unwrap();
    for (from, to) in [("M109 T0 R220", "M109 T0 R200"), ("T0 S1", "T1 S1")] {
        let mutated = text.replacen(from, to, 1);
        assert_ne!(mutated, text);
        assert!(
            verifier::verify(
                &chunks(&mutated),
                &decoded.plan,
                &intent,
                &AtomicBool::new(false)
            )
            .is_err()
        );
    }
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    job.tools[0].max_volumetric_flow_mm3_s = 2.0;
    assert!(intent.validate().is_err());
}

#[test]
fn native_face_color_constructs_owned_skin_backing_core_and_replays_protected_hole() {
    for bytes in [BOX, HOLE] {
        let scene = Scene::new(bytes, &[pose(20.0, 20.0, 0.0)]);
        let mut intent = surface_color_intent(&scene);
        intent.recipe.infill_fraction = 0.25;
        let bundle = scene.compile(&intent).unwrap();
        assert!(!bundle.plan.material_domains.is_empty());
        for role in [
            MaterialConstructionRole::Shell,
            MaterialConstructionRole::Backing,
            MaterialConstructionRole::Core,
        ] {
            assert!(
                bundle
                    .plan
                    .layers
                    .iter()
                    .flat_map(|l| &l.paths)
                    .any(|p| p.material_domain.is_some_and(|r| r.role == role))
            );
        }
        assert!(
            bundle
                .plan
                .layers
                .iter()
                .all(|l| l.paths.iter().all(|p| p.material_domain.is_some()))
        );
        if bytes == HOLE {
            assert!(
                bundle
                    .plan
                    .layers
                    .iter()
                    .all(|l| l.region_coverage.protected_hole_area_mm2 > 0.0)
            );
        }
        let saved = encode(&bundle);
        let restored = reload(&saved, &bundle.program);
        assert_eq!(bundle.program, restored.program);
        assert!(
            verify_bundle(&restored, &AtomicBool::new(false))
                .unwrap()
                .verified
        );
        let mut wrong = restored.clone();
        let path = wrong
            .plan
            .layers
            .iter_mut()
            .flat_map(|l| &mut l.paths)
            .find(|p| p.material_domain.unwrap().role == MaterialConstructionRole::Shell)
            .unwrap();
        path.material_domain.as_mut().unwrap().role = MaterialConstructionRole::Core;
        assert!(
            verify_bundle(&wrong, &AtomicBool::new(false)).is_err(),
            "matching geometry cannot authorize the wrong material"
        );
    }
}

#[test]
fn native_face_color_cycle_keeps_waste_only_groups_and_physical_partial_intervals() {
    use spiling_contracts::optical::{LayerCycle, OpticalSlot};
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    let mut intent = surface_color_intent(&scene);
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    let material_ids = job.tools.each_ref().map(|tool| tool.material.id.clone());
    job.surface_constructions[0].shell = OccurrenceMaterial::LayerCycle {
        recipe: LayerCycle {
            slots: vec![
                OpticalSlot {
                    material: 0,
                    height_mm: 0.2,
                },
                OpticalSlot {
                    material: 1,
                    height_mm: 0.2,
                },
            ],
            phase_slot: 0,
            origin_z_mm: 0.03,
        },
        material_ids,
    };
    let bundle = scene.compile(&intent).unwrap();
    let JobWorkflow::FixedDualMarlin { job } = &intent.printer.workflow else {
        unreachable!()
    };
    let mut empty_groups = 0;
    let motion = actual_motion(&bundle);
    let faces = crate::surface_inspection::inspect(&bundle, &AtomicBool::new(false)).unwrap();
    assert_eq!(faces.len(), 1);
    assert_eq!(faces[0].interval_count as usize, bundle.plan.layers.len());
    assert!((faces[0].fractions_by_tool[0] - 0.5).abs() < 1e-12);
    let mut missing = bundle.clone();
    missing.plan.layers[1].paths.retain(|path| {
        path.material_domain
            .is_none_or(|owner| owner.role != MaterialConstructionRole::Shell)
    });
    assert!(
        crate::surface_inspection::inspect(&missing, &AtomicBool::new(false))
            .unwrap_err()
            .message
            .contains("missing or overlapping")
    );

    let mut active_tool = 0;
    for layer in &bundle.plan.layers {
        let active = layer
            .paths
            .iter()
            .map(|p| job.tool_for_path(p).unwrap())
            .collect::<std::collections::BTreeSet<_>>();
        if !active.contains(&0) {
            empty_groups += 1;
        }
        let mut selections = usize::from(layer.index == 0); // setup T0 epoch
        for &tool in &bundle.plan.routing_tool_orders[layer.index as usize] {
            selections += usize::from(tool != active_tool);
            active_tool = tool;
        }
        assert_eq!(
            motion
                .iter()
                .filter(|(kind, index, _)| *kind == 14 && *index == layer.index)
                .count(),
            selections
        );
        assert_eq!(
            motion
                .iter()
                .filter(|(kind, index, _)| *kind == 15 && *index == layer.index)
                .count(),
            2
        );
        let expected = job.surface_constructions[0]
            .shell
            .material_id_for_interval([layer.lower_z_mm, layer.z_mm])
            .unwrap();
        for path in &layer.paths {
            if path.material_domain.unwrap().role == MaterialConstructionRole::Shell {
                assert_eq!(
                    job.tools[usize::from(job.tool_for_path(path).unwrap())]
                        .material
                        .id,
                    expected
                );
            } else {
                assert_eq!(job.tool_for_path(path).unwrap(), 1);
            }
        }
    }
    assert!(empty_groups > 0);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| layer.z_mm - layer.lower_z_mm < 0.19)
    );
    let routed = bundle.verification.routing.as_ref().unwrap();
    assert_eq!(
        routed.selection_count,
        bundle.plan.routing_selection_count()
    );
    assert!((routed.selection_count as usize) < bundle.plan.layers.len() * 2);
    for tool in &routed.tools {
        assert_eq!(
            tool.waste_deposition_segments as usize,
            bundle.plan.layers.len()
        );
    }
}

#[test]
fn native_face_color_rejects_lost_core_wrong_source_and_unprintable_skin() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    for kind in 0..3 {
        let mut intent = surface_color_intent(&scene);
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        match kind {
            0 => {
                job.surface_constructions[0].source_hash =
                    SourceHash::from_bytes(b"different source")
            }
            1 => job.surface_constructions[0].faces[0].backing_depth_mm = 100.0,
            _ => job.surface_constructions[0].faces[0].skin_depth_mm = 0.01,
        }
        assert!(scene.compile(&intent).is_err());
    }
}

#[test]
fn finite_surface_window_preserves_white_inheritance_hole_and_source_frame() {
    for bytes in [BOX, HOLE] {
        let scene = Scene::new(bytes, &[pose(20.0, 20.0, 0.0)]);
        let mut intent = surface_color_intent(&scene);
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        job.surface_constructions[0].faces[0].mask = Some(SurfaceColorMask {
            min_u_mm: 4.0,
            max_u_mm: 16.0,
        });
        let bundle = scene.compile(&intent).unwrap();
        assert_eq!(bundle.plan.material_frames[0].selected_u_mm, [4.0, 16.0]);
        assert_eq!(bundle.plan.material_frames[0].origin_mm, [0.0, 0.0, 0.0]);
        assert_eq!(
            bundle.plan.material_frames[0].horizontal_direction,
            [1.0, 0.0, 0.0]
        );
        let first = &bundle.plan.layers[0];
        assert!(
            first
                .paths
                .iter()
                .filter(|p| p.material_domain.unwrap().role == MaterialConstructionRole::Shell)
                .flat_map(|p| &p.points_mm)
                .all(|p| p[0] > 24.0 && p[0] < 36.0)
        );
        assert_eq!(
            first.region_coverage.source_section_area_mm2,
            first.region_coverage.section_area_mm2
        );
        assert!(
            verify_bundle(&bundle, &AtomicBool::new(false))
                .unwrap()
                .verified
        );
        if bytes == HOLE {
            assert!(
                bundle
                    .plan
                    .layers
                    .iter()
                    .all(|l| l.region_coverage.protected_hole_area_mm2 > 0.0)
            );
        }
    }
}

#[test]
fn regional_surface_cycles_resolve_opposite_phases_at_common_z_with_shared_white_backing() {
    use spiling_contracts::optical::{LayerCycle, OpticalSlot};
    for bytes in [BOX, HOLE] {
        let scene = Scene::new(bytes, &[pose(20.0, 20.0, 0.0)]);
        let mut intent = surface_color_intent(&scene);
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        let first = job.surface_constructions[0].clone();
        job.surface_constructions.push(first);
        let material_ids = job.tools.each_ref().map(|t| t.material.id.clone());
        for (index, construction) in job.surface_constructions.iter_mut().enumerate() {
            construction.faces[0].mask = Some(SurfaceColorMask {
                min_u_mm: [2.0, 12.0][index],
                max_u_mm: [8.0, 18.0][index],
            });
            construction.shell = OccurrenceMaterial::LayerCycle {
                recipe: LayerCycle {
                    slots: vec![
                        OpticalSlot {
                            material: 0,
                            height_mm: 0.2,
                        },
                        OpticalSlot {
                            material: 1,
                            height_mm: 0.2,
                        },
                    ],
                    phase_slot: index as u16,
                    origin_z_mm: 0.03,
                },
                material_ids: material_ids.clone(),
            };
        }
        let bundle = scene.compile(&intent).unwrap();
        let JobWorkflow::FixedDualMarlin { job } = &intent.printer.workflow else {
            unreachable!()
        };
        assert_eq!(bundle.plan.material_frames.len(), 2);
        for layer in &bundle.plan.layers {
            let mut tools = [None; 2];
            for path in &layer.paths {
                let owner = path.material_domain.unwrap();
                let tool = job.tool_for_path(path).unwrap();
                if owner.role == MaterialConstructionRole::Shell {
                    tools[owner.construction_index as usize] = Some(tool);
                } else {
                    assert_eq!(owner.construction_index, 0);
                    assert_eq!(tool, 1);
                }
            }
            assert!(tools[0].is_some() && tools[1].is_some());
            assert_ne!(tools[0], tools[1]);
        }
        if bytes == HOLE {
            actual_motion(&bundle);
        } else {
            assert!(bundle.verification.verified);
        }
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        job.surface_constructions[1].faces[0].mask =
            job.surface_constructions[0].faces[0].mask.clone();
        assert!(
            scene
                .compile(&intent)
                .unwrap_err()
                .message
                .contains("overlap")
        );
    }
}

#[test]
fn adjoining_equal_surface_bands_union_once_and_conflicting_depths_refuse() {
    for source in [BOX, HOLE] {
        let scene = Scene::new(source, &[pose(20.0, 20.0, 0.0)]);
        let native = scene.definitions.values().next().unwrap().native().unwrap();
        let side = native
            .faces()
            .iter()
            .find(|face| {
                native
                    .vertical_wall_face(&face.face_id)
                    .is_ok_and(|f| f.outward_normal[0] > 0.5)
            })
            .unwrap();
        let mut intent = surface_color_intent(&scene);
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        let mut next = job.surface_constructions[0].faces[0].clone();
        next.face_id = side.face_id.clone();
        job.surface_constructions[0].faces.push(next);
        let bundle = scene.compile(&intent).unwrap();
        assert_eq!(bundle.plan.material_frames.len(), 2);
        if source == HOLE {
            assert!(
                bundle
                    .plan
                    .layers
                    .iter()
                    .all(|layer| layer.region_coverage.protected_hole_area_mm2 > 0.0)
            );
        }

        assert!(bundle.verification.verified);
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        for face in &mut job.surface_constructions[0].faces {
            face.skin_depth_mm = 1.35;
        }
        let edited = scene.compile(&intent).unwrap();
        assert_ne!(bundle.program, edited.program);
        if source == HOLE {
            actual_motion(&edited);
        } else {
            assert!(edited.verification.verified);
        }
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        job.surface_constructions[0].faces[1].skin_depth_mm = 1.5;
        let failure = scene.compile(&intent).unwrap_err();
        assert!(
            failure.message.contains("intersecting face constructions"),
            "{failure}"
        );
    }
}
fn pose(x: f64, y: f64, z: f64) -> RigidPoseMm {
    RigidPoseMm {
        translation_mm: [x, y, z],
        ..RigidPoseMm::IDENTITY
    }
}

fn actual_motion(bundle: &ManufacturingResult) -> Vec<(u8, u32, [f64; 3])> {
    let bytes = encode(bundle);
    let reopened = reload(&bytes, &bundle.program);
    let inspection = inspect_bundle(
        &reopened,
        &SourceHash::from_bytes(&bytes),
        VerificationOutput::ReportAndMotion,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(inspection.report.verified);
    inspection.replay.unwrap().bytes.to_vec().unwrap()[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
        .iter()
        .map(|record| {
            let rec = ReplayRecord::decode(record);
            (rec.kind, rec.layer, rec.position_mm())
        })
        .collect()
}

/// Decoded moves that are planned connector edges: the axis rule does not
/// apply to them (replay checks them against the walls instead).
fn connector_moves(bundle: &ManufacturingResult) -> std::collections::HashSet<[u64; 4]> {
    use spiling_contracts::manufacturing::program_coordinates::project_xyz6_point_mm;
    let mut moves = std::collections::HashSet::new();
    for path in bundle.bundle.plan.layers.iter().flat_map(|l| &l.paths) {
        for run in &path.connectors {
            for edge in run.first as usize..run.last as usize {
                let a = project_xyz6_point_mm(path.points_mm[edge]).unwrap();
                let b = project_xyz6_point_mm(path.points_mm[edge + 1]).unwrap();
                moves.insert([a[0], a[1], b[0], b[1]].map(f64::to_bits));
                moves.insert([b[0], b[1], a[0], a[1]].map(f64::to_bits));
            }
        }
    }
    moves
}
fn is_connector(
    moves: &std::collections::HashSet<[u64; 4]>,
    start: [f64; 3],
    end: [f64; 3],
) -> bool {
    moves.contains(&[start[0], start[1], end[0], end[1]].map(f64::to_bits))
}

fn assert_actual_sparse_row_pitch(
    motion: &[(u8, u32, [f64; 3])],
    source_translation: [f64; 3],
    window: [[f64; 2]; 3],
    bead_width: f64,
    fraction: f64,
) {
    use std::collections::{BTreeMap, BTreeSet};
    let micrometres = |value: f64| (value * 1_000_000.0).round() as i64;
    let levels: BTreeSet<_> = motion
        .iter()
        .filter(|(kind, _, _)| matches!(kind, 1..=5 | 8 | 13))
        .map(|(_, _, end)| micrometres(end[2]))
        .collect();
    let mut rows = BTreeMap::<i64, BTreeSet<i64>>::new();
    for pair in motion.windows(2) {
        let (kind, _, end) = pair[1];
        if kind != 5 {
            continue;
        }
        let start = pair[0].2;
        let a: [f64; 3] = std::array::from_fn(|axis| start[axis] - source_translation[axis]);
        let b: [f64; 3] = std::array::from_fn(|axis| end[axis] - source_translation[axis]);
        if !(window[2][0]..=window[2][1]).contains(&b[2])
            || !(window[1][0]..=window[1][1]).contains(&b[1])
            || a[0].min(b[0]) > window[0][0]
            || a[0].max(b[0]) < window[0][1]
        {
            continue;
        }
        assert!(
            (a[1] - b[1]).abs() < 0.000002,
            "the authored X raster must remain X"
        );
        rows.entry(micrometres(end[2]))
            .or_default()
            .insert(micrometres(end[1]));
    }
    assert!(
        !rows.is_empty(),
        "the source-relative interior window must contain actual sparse rows"
    );
    for (z, coordinates) in rows {
        let lower = *levels.range(..z).next_back().unwrap();
        // Recover actual bead height from emitted deposition levels. Native
        // event-balanced layers need not have the recipe's nominal height.
        let height = (z - lower) as f64 / 1_000_000.0;
        let solid_pitch = bead_width - height + std::f64::consts::PI * height * 0.25;
        let expected = solid_pitch / fraction;
        let coordinates: Vec<_> = coordinates.into_iter().collect();
        assert!(
            coordinates.len() > 1,
            "the window must witness adjacent emitted rows"
        );
        for pair in coordinates.windows(2) {
            let actual = (pair[1] - pair[0]) as f64 / 1_000_000.0;
            // Rows are emitted on the micrometre lattice: one step of
            // rounding, plus a little from rounded layer heights.
            assert!(
                (actual - expected).abs()
                    < 1.5 * spiling_contracts::manufacturing::program_coordinates::XYZ6_QUANTUM_MM,
                "actual row pitch {actual} at Z={} must be W/rho={expected}, rho={fraction}",
                z as f64 / 1_000_000.0,
            );
        }
    }
}

fn actual_object_geometry(
    motion: &[(u8, u32, [f64; 3])],
    translation: [f64; 3],
    mut keep: impl FnMut(u8, [f64; 3], [f64; 3]) -> bool,
) -> Vec<(u8, [i64; 3], [i64; 3])> {
    let mut geometry = Vec::new();
    for pair in motion.windows(2) {
        let (kind, _, end) = pair[1];
        if !matches!(kind, 1..=5 | 8 | 13) {
            continue;
        }
        let start = std::array::from_fn(|axis| pair[0].2[axis] - translation[axis]);
        let end = std::array::from_fn(|axis| end[axis] - translation[axis]);
        if !keep(kind, start, end) {
            continue;
        }
        let xyz6 = |point: [f64; 3]| point.map(|value| (value * 1_000_000.0).round() as i64);
        let mut a = xyz6(start);
        let mut b = xyz6(end);
        if b < a {
            std::mem::swap(&mut a, &mut b);
        }
        geometry.push((kind, a, b));
    }
    geometry.sort_unstable();
    geometry
}

#[test]
fn native_process_occurrences_keep_actual_row_cadence_skins_and_protected_bore() {
    let placements = [[40.0, 40.0, 0.0], [100.0, 40.0, 0.0]];
    let mut scene = Scene::new(HOLE, &placements.map(|p| pose(p[0], p[1], p[2])));
    scene.set_process_fractions(&[0.20, 0.60]);
    let mut intent = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    intent.recipe.infill_fraction = 0.4;
    intent.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    intent.recipe.top_skin_axis = RectilinearAxisPolicy::X;
    intent.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [1.0, 0.0] };
    // Structure lowering keeps inner-wall points exact beside the connectors
    // of the fill they bound, so local fractions would legitimately change
    // which inner-wall points it drops. Pin the exact-perimeter invariant with
    // no structure budget.
    intent.recipe.road_tolerances.structure_mm =
        spiling_geometry::tolerant::TolerantPolicy::default().profile_mm;
    assert_eq!(
        preflight(&scene.input(&intent), &AtomicBool::new(false))
            .unwrap()
            .disposition,
        PreflightDisposition::Admitted,
    );
    let bundle = scene.compile(&intent).unwrap();
    let motion = actual_motion(&bundle);
    // The unchanged native source is 20x20x8 with an R3 through-bore
    // at (10,10). This source-relative window stays outside the bore
    // and the physical cap-skin horizons.
    for (translation, fraction) in placements.into_iter().zip([0.20, 0.60]) {
        assert_actual_sparse_row_pitch(
            &motion,
            translation,
            [[2.0, 6.0], [3.0, 17.0], [2.2, 3.0]],
            intent.recipe.bead_width_mm,
            fraction,
        );
    }
    // Perimeters and physical cap skins of each copy must be exactly what the
    // same scene prints without local fractions: only sparse interiors move.
    let plain = {
        let scene = Scene::new(HOLE, &placements.map(|p| pose(p[0], p[1], p[2])));
        actual_motion(&scene.compile(&intent).unwrap())
    };
    let walls_and_caps = |motion: &[(u8, u32, [f64; 3])], translation: [f64; 3]| {
        actual_object_geometry(motion, translation, |kind, a, b| {
            let in_source = |p: [f64; 3]| {
                (-0.001..=20.001).contains(&p[0]) && (-0.001..=20.001).contains(&p[1])
            };
            in_source(a)
                && in_source(b)
                && (kind == 1 || kind == 3 && b[2] <= 0.6 || kind == 4 && b[2] >= 7.6)
        })
    };
    for translation in placements {
        let with_fractions = walls_and_caps(&motion, translation);
        for role in [1, 3, 4] {
            assert!(with_fractions.iter().any(|segment| segment.0 == role));
        }
        assert_eq!(
            with_fractions,
            walls_and_caps(&plain, translation),
            "local sparse fractions must not move actual perimeters or physical cap skins",
        );
    }
    for translation in placements {
        let mut pocket_segments = 0;
        for pair in motion.windows(2) {
            let (kind, _, end) = pair[1];
            if !matches!(kind, 1..=5 | 8 | 13) {
                continue;
            }
            let a = [
                pair[0].2[0] - translation[0] - 10.0,
                pair[0].2[1] - translation[1] - 10.0,
            ];
            let b = [
                end[0] - translation[0] - 10.0,
                end[1] - translation[1] - 10.0,
            ];
            if a[0].abs().max(b[0].abs()) > 10.001 || a[1].abs().max(b[1].abs()) > 10.001 {
                continue;
            }
            let d = [b[0] - a[0], b[1] - a[1]];
            let t = (-(a[0] * d[0] + a[1] * d[1]) / (d[0] * d[0] + d[1] * d[1])).clamp(0.0, 1.0);
            let closest = (a[0] + t * d[0]).hypot(a[1] + t * d[1]);
            assert!(
                closest >= 3.0 + intent.recipe.bead_width_mm * 0.5 - 0.011,
                "actual emitted bead must preserve the unchanged native through-bore",
            );
            pocket_segments += 1;
        }
        assert!(pocket_segments > 0);
    }
}

#[test]
fn native_process_noop_intent_preserves_actual_commands_and_hatch_phase() {
    let mut scene = Scene::new(HOLE, &[pose(40.0, 40.0, 0.0), pose(100.0, 40.0, 0.0)]);
    let mut intent = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    intent.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    intent.recipe.top_skin_axis = RectilinearAxisPolicy::X;
    assert_eq!(
        preflight(&scene.input(&intent), &AtomicBool::new(false))
            .unwrap()
            .disposition,
        PreflightDisposition::Admitted,
    );
    let baseline = scene.compile(&intent).unwrap();
    let baseline_motion = actual_motion(&baseline);
    assert!(baseline_motion.iter().any(|event| event.0 == 5));
    // Retain all real commands, including E/feed/lifecycle controls and inline
    // process roles; omit only standalone provenance/header comments.
    let baseline_text = baseline.program_text().unwrap();
    let baseline_commands: Vec<_> = baseline_text
        .lines()
        .filter(|line| !line.trim_start().starts_with(';'))
        .collect();
    let occurrence_scope = SurfaceScope::Occurrence {
        occurrence_id: scene.occurrences[0].occurrence_id,
        expected_definition_id: scene.occurrences[0].definition_id.clone(),
    };
    let unchanged_fraction = ProcessAction::Replace {
        value: ProcessValue::SparseFraction {
            fraction: intent.recipe.infill_fraction,
        },
    };
    for (scope, action) in [
        (occurrence_scope.clone(), ProcessAction::Erase),
        (
            SurfaceScope::Definition {
                definition_id: scene.occurrences[0].definition_id.clone(),
            },
            unchanged_fraction,
        ),
        (occurrence_scope, unchanged_fraction),
    ] {
        scene.process_document.layers = vec![ProcessLayer {
            layer_id: ProcessLayerId::new(1).unwrap(),
            scope,
            enabled: true,
            operations: vec![ProcessOperation {
                operation_id: ProcessOperationId::new(1).unwrap(),
                selector: ProcessSelector::WholeOwnedVolume,
                interface: None,
                action,
            }],
        }];
        let unchanged = scene.compile(&intent).unwrap();
        assert_eq!(
            actual_motion(&unchanged),
            baseline_motion,
            "effective no-op process intent must preserve actual decoded motion and row phase",
        );
        assert_eq!(
            unchanged
                .program_text()
                .unwrap()
                .lines()
                .filter(|line| !line.trim_start().starts_with(';'))
                .collect::<Vec<_>>(),
            baseline_commands,
            "effective no-op intent must preserve actual machine commands",
        );
    }
}

#[test]
fn native_process_overlap_conflicts_and_admitted_compatible_union_keeps_contributors() {
    let placements = [RigidPoseMm::IDENTITY, pose(10.123456789, 0.234567891, 0.0)];
    let mut incompatible = Scene::new(BOX, &placements);
    incompatible.set_process_fractions(&[0.20, 0.60]);
    let conflict = incompatible.compile(&intent()).unwrap_err();
    assert_eq!(
        conflict.code,
        ManufacturingErrorCode::InvalidSpecification,
        "{conflict}"
    );
    // Coalescing retains the existing admitted separated material union; it
    // grants no additional contacting/overlapping-source native capability.
    let placements = [RigidPoseMm::IDENTITY, pose(40.0, 0.0, 0.0)];
    let mut duplicate = Scene::new(BOX, &placements);
    duplicate.set_process_fractions(&[0.20, 0.20]);
    let baseline = Scene::new(BOX, &placements);
    let mut recipe = intent();
    recipe.recipe.infill_fraction = 0.20;
    let one = baseline.compile(&recipe).unwrap();
    let coalesced = duplicate.compile(&recipe).unwrap();
    assert_eq!(
        actual_object_geometry(&actual_motion(&one), [0.0; 3], |_, _, _| true),
        actual_object_geometry(&actual_motion(&coalesced), [0.0; 3], |_, _, _| true),
        "compatible admitted source union must not duplicate actual fill",
    );
    assert!(coalesced.plan.layers.iter().any(|layer| {
        layer.region_coverage.process_regions.iter().any(|region| {
            region
                .contributions
                .iter()
                .all(|contribution| contribution.provenance.is_some())
                && region
                    .contributions
                    .iter()
                    .map(|contribution| contribution.occurrence_id)
                    .collect::<std::collections::BTreeSet<_>>()
                    == duplicate
                        .occurrences
                        .iter()
                        .map(|occurrence| occurrence.occurrence_id)
                        .collect()
        })
    }));
}

fn author_end_zone(scene: &mut Scene, bounds: [[f64; 3]; 2], authorized: bool) {
    let layer = scene
        .process_document
        .layers
        .iter()
        .map(|l| l.layer_id.get())
        .max()
        .unwrap_or(0)
        + 1;
    let operation = scene
        .process_document
        .layers
        .iter()
        .flat_map(|l| &l.operations)
        .map(|o| o.operation_id.get())
        .max()
        .unwrap_or(0)
        + 1;
    scene.process_document.layers.push(ProcessLayer {
        layer_id: ProcessLayerId::new(layer).unwrap(),
        scope: SurfaceScope::Definition {
            definition_id: scene.occurrences[0].definition_id.clone(),
        },
        enabled: true,
        operations: vec![ProcessOperation {
            operation_id: ProcessOperationId::new(operation).unwrap(),
            selector: ProcessSelector::SourceBoxMm {
                min: bounds[0],
                max: bounds[1],
            },
            interface: authorized
                .then_some(spiling_contracts::process::ProcessInterfacePermission::SeparatorWall),
            action: ProcessAction::Replace {
                value: ProcessValue::SparseFraction { fraction: 0.60 },
            },
        }],
    });
}

#[test]
fn housing_horizontal_plate_is_supported_permanent_construction_with_exact_actual_thickness() {
    use spiling_contracts::process::ProcessInterfacePermission;
    let placed: OccurrenceRecord = serde_json::from_slice(include_bytes!(
        "../../../fixtures/manufacturing/rounded-housing-bed-occurrence.json"
    ))
    .unwrap();
    let mut scene = Scene::new(
        include_bytes!(
            "../../../fixtures/geometry/independent-exporters/occt-rounded-housing-mm.step"
        ),
        &[placed.pose],
    );
    scene.set_process_fractions(&[0.60]);
    scene.process_document.layers[0].scope = SurfaceScope::Definition {
        definition_id: placed.definition_id,
    };
    author_end_zone(&mut scene, [[-1., -1., -1.], [25., 19., 5.03]], false);
    let operation = &mut scene.process_document.layers.last_mut().unwrap().operations[0];
    operation.action = ProcessAction::Replace {
        value: ProcessValue::SparseFraction { fraction: 0.20 },
    };
    operation.interface =
        Some(ProcessInterfacePermission::HorizontalDiaphragm { thickness_mm: 0.23 });
    let recipe = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/housing-ordinary.intent.json"
    ))
    .unwrap();
    let bundle = scene.compile(&recipe).unwrap();
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .filter(|path| matches!(path.owner, Some(DepositionOwner::RegionalSkinBridge { .. })))
            .count()
            >= 2
    );
    assert_eq!(
        recipe.recipe.rectilinear_axis,
        RectilinearAxisPolicy::AlternatingXY
    );
    let (mixed_layer, mixed_path) = bundle
        .plan
        .layers
        .iter()
        .enumerate()
        .find_map(|(index, layer)| {
            layer
                .paths
                .iter()
                .position(|path| {
                    matches!(path.owner, Some(DepositionOwner::RegionalSkinBridge { .. }))
                })
                .map(|path| (index, path))
        })
        .expect("ordinary alternating interior needs an explicit skin-terminal Bridge");
    for mutation in 0..3 {
        let mut changed = bundle.plan.clone();
        let path = &mut changed.layers[mixed_layer].paths[mixed_path];
        if mutation == 1 {
            let along = usize::from(path.points_mm[0][0] == path.points_mm[2][0]);
            path.points_mm[1][along] = (path.points_mm[1][along] + path.points_mm[0][along]) * 0.5;
        } else if mutation == 2 {
            let Some(DepositionOwner::RegionalSkinBridge { skin_first, .. }) = path.owner else {
                unreachable!()
            };
            let endpoint = if skin_first { 0 } else { 2 };
            let along = usize::from(path.points_mm[0][0] == path.points_mm[2][0]);
            path.points_mm[endpoint][along] +=
                0.05 * (path.points_mm[endpoint][along] - path.points_mm[1][along]).signum();
        } else if let Some(DepositionOwner::RegionalSkinBridge { skin_first, .. }) = &mut path.owner
        {
            *skin_first = !*skin_first;
        }
        assert_reemitted_interface_refuses(changed, &recipe);
    }
    for stripped_owner in [
        None,
        Some(DepositionOwner::Regional { region_index: 0 }),
        Some(DepositionOwner::MandatorySkin {
            skin: ProcessSkinKind::TopSkin,
        }),
    ] {
        let mut stripped = bundle.plan.clone();
        stripped.layers[mixed_layer].paths[mixed_path].owner = stripped_owner;
        assert!(
            verifier::verify_actual(
                &bundle.program,
                &stripped,
                &recipe,
                &AtomicBool::new(false),
                None
            )
            .is_err(),
            "same actual program must not lose one mixed purpose while other mixed paths retain the domain"
        );
    }
    let plates = bundle
        .plan
        .layers
        .iter()
        .filter(|layer| !layer.region_coverage.process_diaphragms.is_empty())
        .collect::<Vec<_>>();
    assert!(plates.len() > 1);
    let first = plates[0];
    let last = plates.last().unwrap();
    let requested = &first.region_coverage.process_diaphragms[0];
    assert_eq!(first.lower_z_mm, requested.physical_z_mm[0]);
    assert_eq!(last.z_mm, requested.physical_z_mm[1]);
    assert!(
        plates
            .iter()
            .all(|layer| layer.region_coverage.diaphragm_area_mm2 > 0.0
                && layer.region_coverage.solid_interior_area_mm2 == 0.0)
    );
    assert!(
        first
            .paths
            .iter()
            .any(|path| path.kind == DepositionKind::Bridge
                && path.owner
                    == Some(DepositionOwner::Regional {
                        region_index: requested.region_index
                    }))
    );
    assert!(bundle.plan.layers.iter().any(|layer| {
        layer
            .region_coverage
            .process_regions
            .iter()
            .any(|r| r.fraction == 0.20)
    }));
    assert!(bundle.plan.layers.iter().any(|layer| {
        layer
            .region_coverage
            .process_regions
            .iter()
            .any(|r| r.fraction == 0.60)
    }));
    let first_index = first.index as usize;
    let last_index = last.index as usize;
    for remove_permission in [true, false] {
        let mut changed = bundle.clone();
        if remove_permission {
            changed
                .provenance
                .process_document
                .layers
                .last_mut()
                .unwrap()
                .operations[0]
                .interface = None;
        } else {
            // Occurrence scope wins over a later definition box. A valid
            // rehashed document must not lend its old plate the former winner.
            changed.provenance.process_document.layers[0].scope = SurfaceScope::Occurrence {
                occurrence_id: scene.occurrences[0].occurrence_id,
                expected_definition_id: scene.occurrences[0].definition_id.clone(),
            };
        }
        let provenance = &mut changed.provenance;
        provenance.input_hash = input_fingerprint(
            &provenance.project_id,
            &provenance.definitions,
            &provenance.occurrences,
            &provenance.intent,
            &provenance.surface_overlays,
            &provenance.process_document,
        )
        .unwrap();
        provenance.validate().unwrap();
        assert!(changed.validate().is_err());
    }
    let mut missing_interval = bundle.plan.clone();
    let missing = &mut missing_interval.layers[first_index + 1].region_coverage;
    missing.process_diaphragms.clear();
    missing.solid_interior_area_mm2 += missing.diaphragm_area_mm2;
    missing.diaphragm_area_mm2 = 0.0;
    assert!(missing_interval.validate(&recipe).is_err());
    let mut hole_crossing = bundle.plan.clone();
    let bridge = hole_crossing.layers[first_index]
        .paths
        .iter_mut()
        .find(|path| {
            path.kind == DepositionKind::Bridge
                && path.owner
                    == Some(DepositionOwner::Regional {
                        region_index: requested.region_index,
                    })
        })
        .unwrap();
    let shift = scene.occurrences[0].pose.translation_mm;
    bridge.points_mm[0][0] = shift[0] + 12.;
    bridge.points_mm[1][0] = shift[0] + 12.;
    bridge.points_mm[0][1] = shift[1] + 1.;
    bridge.points_mm[1][1] = shift[1] + 17.;
    assert_reemitted_interface_refuses(hole_crossing, &recipe);
    let mut unowned = bundle.plan.clone();
    unowned.layers[first_index]
        .paths
        .iter_mut()
        .find(|path| {
            path.kind == DepositionKind::Bridge
                && path.owner
                    == Some(DepositionOwner::Regional {
                        region_index: requested.region_index,
                    })
        })
        .unwrap()
        .owner = None;
    assert_reemitted_interface_refuses(unowned, &recipe);
    let mut unanchored_plate = bundle.plan.clone();
    unanchored_plate.layers[first_index - 1]
        .paths
        .retain(|path| path.kind == DepositionKind::Perimeter);
    assert_reemitted_interface_refuses(unanchored_plate, &recipe);
    let mut unanchored_upper = bundle.plan.clone();
    let upper = &mut unanchored_upper.layers[last_index + 1];
    let row = upper
        .paths
        .iter_mut()
        .find(|path| {
            matches!(
                path.kind,
                DepositionKind::SparseFill | DepositionKind::Bridge
            ) && matches!(path.owner, Some(DepositionOwner::Regional { .. }))
        })
        .unwrap();
    // Keep just its first row, whatever order and connections it was given.
    row.points_mm.truncate(2);
    row.connectors.clear();
    if let WidthProfile::PerEdge { widths_mm } = &mut row.width {
        widths_mm.truncate(1);
    }
    let along = usize::from(row.points_mm[0][0] == row.points_mm[1][0]);
    let center = [shift[0] + 12., shift[1] + 9.];
    row.points_mm[0][along] = center[along] - 1.;
    row.points_mm[1][along] = center[along] + 1.;
    row.points_mm[0][1 - along] = center[1 - along];
    row.points_mm[1][1 - along] = center[1 - along];
    let error = assert_reemitted_interface_refuses(unanchored_upper, &recipe);
    assert!(
        error.message.contains("lacks direct lower anchors"),
        "{error:?}"
    );
    let mut combined_intent = recipe.clone();
    combined_intent.recipe.sparse_infill = SparseInfillPolicy::CombineEligible {
        max_height_mm: 0.30,
    };
    // Separate fixed-axis whole-width control: no optimization claim is made
    // from changing the ordinary alternating job's bridge/anchor geometry.
    combined_intent.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    let combined = scene.compile(&combined_intent).unwrap();
    let first_plate = combined
        .plan
        .layers
        .iter()
        .position(|layer| !layer.region_coverage.process_diaphragms.is_empty())
        .unwrap();
    let last_plate = combined
        .plan
        .layers
        .iter()
        .rposition(|layer| !layer.region_coverage.process_diaphragms.is_empty())
        .unwrap();
    let touching = combined
        .plan
        .sparse_bands
        .iter()
        .filter(|band| {
            band.first_layer as usize <= last_plate + 1
                && band.last_layer as usize + 1 >= first_plate
        })
        .collect::<Vec<_>>();
    assert!(!touching.is_empty());
    assert!(
        touching
            .iter()
            .all(|band| matches!(band.disposition, SparseBandDisposition::RetainedFine { .. }))
    );
    for band in touching {
        for layer in &combined.plan.layers[band.first_layer as usize..=band.last_layer as usize] {
            assert!(
                layer
                    .paths
                    .iter()
                    .filter(|path| path.owner == band.owner)
                    .all(|path| path.physical_z_mm == [layer.lower_z_mm, layer.z_mm])
            );
        }
    }
    let returned = reload(&encode(&combined), &combined.program);
    assert!(
        verify_bundle(&returned, &AtomicBool::new(false))
            .unwrap()
            .verified
    );
    let mut crossing = combined.plan.clone();
    crossing.sparse_bands.push(SparseBandDecision {
        landing_aligned: false,
        first_layer: first_plate as u32 - 1,
        last_layer: first_plate as u32,
        owner: Some(DepositionOwner::Regional {
            region_index: crossing.layers[first_plate]
                .region_coverage
                .process_diaphragms[0]
                .region_index,
        }),
        disposition: SparseBandDisposition::Combined,
    });
    assert!(crossing.validate(&combined_intent).is_err());
    scene.process_document.layers.last_mut().unwrap().operations[0].interface =
        Some(ProcessInterfacePermission::HorizontalDiaphragm {
            thickness_mm: 0.0001,
        });
    assert_eq!(
        scene.compile(&recipe).unwrap_err().code,
        ManufacturingErrorCode::UnsupportedGeometry
    );
}

#[test]
fn pocketed_housing_end_zone_emits_two_actual_cadences_and_one_bonded_open_separator() {
    // Captured actual native center-and-bed result, not a fabricated Z reserve.
    // The child-service regression independently exercises its derivation.
    let placed: OccurrenceRecord = serde_json::from_slice(include_bytes!(
        "../../../fixtures/manufacturing/rounded-housing-bed-occurrence.json"
    ))
    .unwrap();
    let translation = placed.pose.translation_mm;
    let mut scene = Scene::new(
        include_bytes!(
            "../../../fixtures/geometry/independent-exporters/occt-rounded-housing-mm.step"
        ),
        &[placed.pose],
    );
    assert_eq!(scene.occurrences[0].definition_id, placed.definition_id);
    scene.set_process_fractions(&[0.20]);
    scene.process_document.layers[0].scope = SurfaceScope::Definition {
        definition_id: placed.definition_id,
    };
    author_end_zone(&mut scene, [[-1., -1., -1.], [8., 19., 11.]], true);
    let recipe = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/housing-two-zone.intent.json"
    ))
    .unwrap();
    let bundle = scene.compile(&recipe).unwrap();
    // Attachment receipts must restore the required order even when all input
    // roles and their wall/skin/separator strokes arrive in reverse order.
    let mut permuted = bundle.plan.clone();
    for layer in &mut permuted.layers {
        layer.paths.reverse();
    }
    let cancel = AtomicBool::new(false);
    realization::canonicalize(&mut permuted, &recipe, &cancel).unwrap();
    let program = backend::emit(&permuted, &recipe, &cancel).unwrap();
    assert!(
        verifier::verify_actual(&program, &permuted, &recipe, &cancel, None)
            .unwrap()
            .verified
    );
    let motion = actual_motion(&bundle);
    for (window, fraction) in [
        ([[2., 6.], [2., 16.], [2.2, 3.]], 0.60),
        ([[17., 21.], [2., 16.], [2.2, 3.]], 0.20),
    ] {
        assert_actual_sparse_row_pitch(
            &motion,
            translation,
            window,
            recipe.recipe.bead_width_mm,
            fraction,
        );
    }
    let mut actual_separators = std::collections::BTreeSet::new();
    for pair in motion.windows(2).filter(|p| p[1].0 == 13) {
        let (_, layer, b) = pair[1];
        let a = pair[0].2;
        assert_eq!(a[0], translation[0] + 8.);
        assert_eq!(b[0], translation[0] + 8.);
        assert!(a[1] != b[1]);
        assert!(
            actual_separators.insert((
                layer,
                (a[1].min(b[1]) * 1e6).round() as i64,
                (a[1].max(b[1]) * 1e6).round() as i64
            )),
            "no duplicate separator extrusion"
        );
    }
    assert!(!actual_separators.is_empty());
    for layer in &bundle.plan.layers {
        let c = &layer.region_coverage;
        assert_eq!(
            c.separator_area_mm2,
            c.process_interfaces.iter().map(|i| i.area_mm2).sum::<f64>()
        );
        if !c.process_interfaces.is_empty() {
            assert!(c.process_regions.iter().any(|r| r.fraction == 0.20));
            assert!(c.process_regions.iter().any(|r| r.fraction == 0.60));
        }
    }
    // Actual machine motion above the blind floor must not enter the R3 pocket.
    for pair in motion
        .windows(2)
        .filter(|p| matches!(p[1].0, 1..=5 | 8 | 13) && p[1].2[2] > 4.2)
    {
        let a = [
            pair[0].2[0] - (translation[0] + 12.),
            pair[0].2[1] - (translation[1] + 9.),
        ];
        let b = [
            pair[1].2[0] - (translation[0] + 12.),
            pair[1].2[1] - (translation[1] + 9.),
        ];
        let d = [b[0] - a[0], b[1] - a[1]];
        let t = (-(a[0] * d[0] + a[1] * d[1]) / (d[0] * d[0] + d[1] * d[1])).clamp(0., 1.);
        let native_xy = if pair[1].0 == 1 {
            bundle.plan.sampling_tolerance_mm
                + bundle.plan.offset_tolerance_mm
                + 0.0005 * std::f64::consts::SQRT_2
        } else {
            0.
        };
        assert!(
            (a[0] + t * d[0]).hypot(a[1] + t * d[1])
                >= 3. + recipe.recipe.bead_width_mm * 0.5 - native_xy,
            "actual byte bead violates bounded native contour or strict regional pocket exclusion"
        );
    }
    let first = bundle
        .plan
        .layers
        .iter()
        .position(|layer| !layer.region_coverage.process_interfaces.is_empty())
        .unwrap();
    let indices = bundle.plan.layers[first].region_coverage.process_interfaces[0].region_indices;
    let mut wrong_owner = bundle.plan.clone();
    let row = wrong_owner.layers[first]
        .paths
        .iter_mut()
        .find(|p| {
            p.owner
                == Some(DepositionOwner::Regional {
                    region_index: indices[1],
                })
        })
        .unwrap();
    row.owner = Some(DepositionOwner::Regional {
        region_index: indices[0],
    });
    assert_reemitted_interface_refuses(wrong_owner, &recipe);
    let mut excessive = bundle.plan.clone();
    let row = excessive.layers[first]
        .paths
        .iter_mut()
        .find(|p| {
            p.owner
                == Some(DepositionOwner::Regional {
                    region_index: indices[1],
                })
                && p.points_mm.len() == 2
        })
        .unwrap();
    let end = usize::from(row.points_mm[0][0] > row.points_mm[1][0]);
    // Two emitted quanta past the bond allowance survive lattice rounding.
    row.points_mm[end][0] = translation[0] + 8. + recipe.recipe.bead_width_mm * 0.5
        - 2.0 * spiling_contracts::manufacturing::program_coordinates::XYZ6_QUANTUM_MM;
    assert_reemitted_interface_refuses(excessive, &recipe);
    let mut floating = bundle.plan.clone();
    floating.layers[first - 1]
        .paths
        .retain(|path| path.kind == DepositionKind::Perimeter);
    assert_reemitted_interface_refuses(floating, &recipe);
    // A skin label/witness alone is not a one-hop connection to actual wall
    // deposition. Move both skin ends off walls but keep the real rib contact.
    let mut island = bundle.plan.clone();
    let interface = &island.layers[first].region_coverage.process_interfaces[0];
    let c = interface.coordinate_mm;
    let (skin_kind, old) = interface
        .endpoint_bonds
        .iter()
        .flatten()
        .find_map(|bond| match bond {
            ProcessEndpointBond::Skin {
                skin_kind,
                skin_segment_mm,
                ..
            } => Some((*skin_kind, *skin_segment_mm)),
            _ => None,
        })
        .expect("filleted housing's initial rib has an actual mandatory skin witness");
    let kind = match skin_kind {
        ProcessSkinKind::BottomSkin => DepositionKind::BottomSkin,
        ProcessSkinKind::TopSkin => DepositionKind::TopSkin,
    };
    let path = island.layers[first]
        .paths
        .iter_mut()
        .find(|p| {
            p.kind == kind && p.points_mm.len() == 2 && {
                let xy = [
                    [p.points_mm[0][0], p.points_mm[0][1]],
                    [p.points_mm[1][0], p.points_mm[1][1]],
                ];
                xy == old || xy == [old[1], old[0]]
            }
        })
        .unwrap();
    let row_axis = usize::from(path.points_mm[0][0] == path.points_mm[1][0]);
    path.points_mm[0][row_axis] = c - 1.;
    path.points_mm[1][row_axis] = c + 1.;
    let changed = [
        [path.points_mm[0][0], path.points_mm[0][1]],
        [path.points_mm[1][0], path.points_mm[1][1]],
    ];
    for bond in island.layers[first]
        .region_coverage
        .process_interfaces
        .iter_mut()
        .flat_map(|i| i.endpoint_bonds.iter_mut().flatten())
    {
        if let ProcessEndpointBond::Skin {
            skin_segment_mm, ..
        } = bond
            && (*skin_segment_mm == old || *skin_segment_mm == [old[1], old[0]])
        {
            *skin_segment_mm = changed;
        }
    }
    assert_reemitted_interface_refuses(island, &recipe);
}

#[track_caller]
fn assert_reemitted_interface_refuses(
    plan: NormalizedPrintPlan,
    intent: &ManufacturingIntent,
) -> ManufacturingError {
    assert_emitted_refuses(plan, intent, true)
}

/// Re-emit a forged plan, optionally without canonicalization (which would
/// re-derive labels such as a supported sparse Bridge), and require replay
/// to refuse it.
fn assert_emitted_refuses(
    mut plan: NormalizedPrintPlan,
    intent: &ManufacturingIntent,
    canonicalize: bool,
) -> ManufacturingError {
    for layer in &mut plan.layers {
        // Re-emission mutations retain each actual path's explicit dimensions.
        layer.region_coverage.nominal_deposition_volume_mm3 = layer
            .paths
            .iter()
            .filter(|p| p.kind.is_model())
            .map(|p| {
                let h = p.height_mm();
                let flow = intent.recipe.flow_multiplier;
                let factor = if p.kind == DepositionKind::Bridge {
                    intent.recipe.process.bridge_flow_factor
                } else {
                    1.
                } * if layer.index == 0 {
                    intent.recipe.process.first_layer_flow_factor
                } else {
                    1.
                };
                p.checked_edges()
                    .unwrap()
                    .map(|edge| {
                        let area = ((edge.width_mm - h) * h
                            + std::f64::consts::PI * (h * 0.5).powi(2))
                            * flow;
                        (edge.points_mm[1][0] - edge.points_mm[0][0])
                            .hypot(edge.points_mm[1][1] - edge.points_mm[0][1])
                            * area
                            * factor
                    })
                    .sum::<f64>()
            })
            .sum();
    }
    plan.validate(intent).unwrap();
    if canonicalize {
        realization::canonicalize(&mut plan, intent, &AtomicBool::new(false)).unwrap();
    }
    let actual = backend::emit(&plan, intent, &AtomicBool::new(false)).unwrap();
    let error =
        verifier::verify_actual(&actual, &plan, intent, &AtomicBool::new(false), None).unwrap_err();
    assert_eq!(error.code, ManufacturingErrorCode::VerificationFailed);
    error
}

#[test]
fn through_bore_splits_actual_separator_and_replay_refuses_a_forged_hole_crossing() {
    let mut scene = Scene::new(HOLE, &[pose(40., 40., 0.)]);
    author_end_zone(&mut scene, [[-1., -1., -1.], [10., 21., 9.]], true);
    let mut intent = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    intent.recipe.infill_fraction = 0.20;
    intent.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    intent.recipe.top_skin_axis = RectilinearAxisPolicy::X;
    let bundle = scene.compile(&intent).unwrap();
    let motion = actual_motion(&bundle);
    let mut tested = 0;
    for pair in motion.windows(2).filter(|p| p[1].0 == 13) {
        let a = pair[0].2;
        let b = pair[1].2;
        assert_eq!(a[0], 50.);
        assert_eq!(b[0], 50.);
        assert!(
            a[1].max(b[1]) < 47. || a[1].min(b[1]) > 53.,
            "actual split separator must preserve the R3 through-bore"
        );
        tested += 1;
    }
    assert!(tested > 0);
    let mut forged = bundle.plan.clone();
    let layer = forged
        .layers
        .iter_mut()
        .find(|l| {
            l.region_coverage
                .process_interfaces
                .iter()
                .any(|i| i.centerlines_mm.len() == 2)
        })
        .unwrap();
    let interface = layer
        .region_coverage
        .process_interfaces
        .iter_mut()
        .find(|i| i.centerlines_mm.len() == 2)
        .unwrap();
    let joined = [
        interface.centerlines_mm[0][0],
        interface.centerlines_mm[1][1],
    ];
    let bonds = [
        interface.endpoint_bonds[0][0],
        interface.endpoint_bonds[1][1],
    ];
    interface.centerlines_mm = vec![joined];
    interface.endpoint_bonds = vec![bonds];
    layer
        .paths
        .retain(|p| p.kind != DepositionKind::SeparatorWall);
    layer.paths.push(DepositionPath {
        material_domain: None,
        kind: DepositionKind::SeparatorWall,
        owner: None,
        width: WidthProfile::Constant {
            width_mm: intent.recipe.bead_width_mm,
        },
        physical_z_mm: [layer.lower_z_mm, layer.z_mm],
        points_mm: joined.map(|p| [p[0], p[1], layer.z_mm]).to_vec(),
        arcs: Vec::new(),
        exposed: false,
        connectors: Vec::new(),
        overhangs: Vec::new(),
        ams_slot: None,
    });
    assert_reemitted_interface_refuses(forged, &intent);
}

#[test]
fn box_requirements_refuse_unauthorized_extra_face_and_positive_sliver() {
    let mut recipe = intent();
    recipe.recipe.infill_fraction = 0.20;
    recipe.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    recipe.recipe.top_skin_axis = RectilinearAxisPolicy::X;
    for (bounds, authorized) in [
        ([[-1., -1., -1.], [8., 21., 9.]], false),
        ([[-1., -1., -1.], [8., 12., 9.]], true),
        ([[-1., -1., -1.], [0.8, 21., 9.]], true),
    ] {
        let mut scene = Scene::new(HOLE, &[pose(40., 40., 0.)]);
        author_end_zone(&mut scene, bounds, authorized);
        assert_eq!(
            scene.compile(&recipe).unwrap_err().code,
            ManufacturingErrorCode::InvalidSpecification,
            "nonempty unfulfilled interface obligation must never become exported success"
        );
    }
    for axis in [
        RectilinearAxisPolicy::Y,
        RectilinearAxisPolicy::AlternatingXY,
        RectilinearAxisPolicy::AlternatingYX,
    ] {
        let mut scene = Scene::new(HOLE, &[pose(40., 40., 0.)]);
        author_end_zone(&mut scene, [[-1., -1., -1.], [8., 21., 9.]], true);
        recipe.recipe.rectilinear_axis = axis;
        recipe.recipe.top_skin_axis = axis;
        assert_eq!(
            scene.compile(&recipe).unwrap_err().code,
            ManufacturingErrorCode::InvalidSpecification
        );
    }
}

#[test]
fn native_process_support_regeneration_keeps_actual_occurrence_row_pitch() {
    let placements = [[40.0, 40.0, 2.0], [80.0, 40.0, 2.0]];
    let mut scene = Scene::new(BOX, &placements.map(|p| pose(p[0], p[1], p[2])));
    scene.set_process_fractions(&[0.20, 0.60]);
    let mut intent = intent();
    intent.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    intent.recipe.top_skin_axis = RectilinearAxisPolicy::X;
    intent.printer.capabilities.generated_supports = true;
    intent.recipe.supports = SupportPolicy::Breakaway {
        density: 0.3,
        xy_clearance_mm: 0.2,
        z_gap_mm: 0.2,
        interface_thickness_mm: 0.8,
        build_plate_only: false,
        overhang_threshold_deg: 45.0,
    };
    let bundle = scene.compile(&intent).unwrap();
    let motion = actual_motion(&bundle);
    for (translation, fraction) in placements.into_iter().zip([0.20, 0.60]) {
        assert!(motion.iter().any(|(kind, _, end)| {
            matches!(kind, 9 | 10)
                && (translation[0]..=translation[0] + 20.0).contains(&end[0])
                && (translation[1]..=translation[1] + 10.0).contains(&end[1])
                && end[2] < translation[2]
        }));
        assert_actual_sparse_row_pitch(
            &motion,
            translation,
            [[4.0, 16.0], [1.2, 8.8], [2.0, 5.0]],
            intent.recipe.bead_width_mm,
            fraction,
        );
    }
}

#[test]
fn authored_rectilinear_axes_change_actual_skin_and_interior_motion() {
    let scene = Scene::new(BOX, &[pose(30.0, 40.0, 0.0)]);
    for fraction in [0.25, 1.0] {
        for policy in [
            RectilinearAxisPolicy::X,
            RectilinearAxisPolicy::Y,
            RectilinearAxisPolicy::AlternatingXY,
            RectilinearAxisPolicy::AlternatingYX,
        ] {
            let mut intent = intent();
            intent.recipe.infill_fraction = fraction;
            intent.recipe.rectilinear_axis = policy;
            intent.recipe.top_skin_axis = policy;
            let bundle = scene.compile(&intent).unwrap();
            let motion = actual_motion(&bundle);
            let connectors = connector_moves(&bundle);
            let mut roles = std::collections::BTreeSet::new();
            for pair in motion.windows(2) {
                let (kind, index, end) = pair[1];
                if !(2..=5).contains(&kind) {
                    continue;
                }
                roles.insert(kind);
                let along_x = match policy {
                    RectilinearAxisPolicy::X => true,
                    RectilinearAxisPolicy::Y => false,
                    RectilinearAxisPolicy::AlternatingXY => index.is_multiple_of(2),
                    RectilinearAxisPolicy::AlternatingYX => !index.is_multiple_of(2),
                };
                let start = pair[0].2;
                let fixed = usize::from(along_x);
                if is_connector(&connectors, start, end) {
                    continue;
                }
                assert_eq!(
                    start[fixed], end[fixed],
                    "{policy:?}, layer {index}, role {kind}"
                );
                assert_ne!(start[1 - fixed], end[1 - fixed]);
            }
            assert!(roles.contains(&3) && roles.contains(&4));
            assert!(roles.contains(&(if fraction == 1.0 { 2 } else { 5 })));
            assert!(
                bundle
                    .plan
                    .layers
                    .iter()
                    .all(|layer| { layer.region_coverage.surface_added_area_mm2 == 0.0 })
            );
        }
    }
}

#[test]
fn independent_top_skin_axis_survives_template_reuse() {
    let scene = Scene::new(BOX, &[pose(30.0, 40.0, 0.0)]);
    for (ordinary, top) in [
        (
            RectilinearAxisPolicy::X,
            RectilinearAxisPolicy::AlternatingXY,
        ),
        (
            RectilinearAxisPolicy::Y,
            RectilinearAxisPolicy::AlternatingYX,
        ),
        (
            RectilinearAxisPolicy::AlternatingXY,
            RectilinearAxisPolicy::Y,
        ),
        (
            RectilinearAxisPolicy::AlternatingYX,
            RectilinearAxisPolicy::X,
        ),
        (
            RectilinearAxisPolicy::AlternatingXY,
            RectilinearAxisPolicy::AlternatingXY,
        ),
        (
            RectilinearAxisPolicy::AlternatingYX,
            RectilinearAxisPolicy::AlternatingXY,
        ),
    ] {
        let mut intent = intent();
        intent.recipe.layer_height_mm = 0.25;
        intent.recipe.top_skin_thickness_mm = 1.0;
        intent.recipe.bottom_skin_thickness_mm = 1.0;
        intent.recipe.rectilinear_axis = ordinary;
        intent.recipe.top_skin_axis = top;
        let bundle = scene.compile(&intent).unwrap();
        let motion = actual_motion(&bundle);
        let connectors = connector_moves(&bundle);
        let mut top_layers = std::collections::BTreeSet::new();
        let mut ordinary_layers = std::collections::BTreeSet::new();
        for pair in motion.windows(2) {
            let (kind, index, end) = pair[1];
            if !(2..=5).contains(&kind) {
                continue;
            }
            let policy = if kind == 4 {
                top_layers.insert(index);
                top
            } else {
                ordinary_layers.insert(index);
                ordinary
            };
            let along_x = match policy {
                RectilinearAxisPolicy::X => true,
                RectilinearAxisPolicy::Y => false,
                RectilinearAxisPolicy::AlternatingXY => index.is_multiple_of(2),
                RectilinearAxisPolicy::AlternatingYX => !index.is_multiple_of(2),
            };
            let start = pair[0].2;
            let fixed = usize::from(along_x);
            if is_connector(&connectors, start, end) {
                continue;
            }
            assert_eq!(
                start[fixed], end[fixed],
                "{ordinary:?}/{top:?}, layer {index}"
            );
            assert_ne!(start[1 - fixed], end[1 - fixed]);
        }
        assert!(top_layers.len() >= 4);
        assert!(ordinary_layers.len() >= 4);
        assert!(bundle.plan.layers.windows(2).any(|pair| {
            top_layers.contains(&pair[0].index)
                && top_layers.contains(&pair[1].index)
                && (pair[0].z_mm - pair[0].lower_z_mm).to_bits()
                    == (pair[1].z_mm - pair[1].lower_z_mm).to_bits()
        }));
    }
}

#[test]
fn authored_housing_bridge_recovery_keeps_supported_fill_on_its_axis() {
    let scene = Scene::new(
        include_bytes!(
            "../../../fixtures/geometry/independent-exporters/occt-rounded-housing-mm.step"
        ),
        &[pose(98.0, 101.0, 0.0)],
    );
    let mut intent = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    intent.recipe.rectilinear_axis = RectilinearAxisPolicy::Y;
    intent.recipe.top_skin_axis = RectilinearAxisPolicy::Y;
    intent.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [0.6, 0.8] };
    let bundle = scene.compile(&intent).unwrap();
    let motion = actual_motion(&bundle);
    let connectors = connector_moves(&bundle);
    let mut orthogonal_bridges = 0;
    let mut ordinary = 0;
    let mut aligned = std::collections::BTreeMap::<(u32, usize, u64), Vec<[f64; 2]>>::new();
    for pair in motion.windows(2) {
        let (kind, layer, end) = pair[1];
        let start = pair[0].2;
        if (2..=5).contains(&kind) {
            if is_connector(&connectors, start, end) {
                continue;
            }
            assert_eq!(
                start[0], end[0],
                "ordinary role {kind} ignored Y at layer {layer}"
            );
            ordinary += 1;
        } else if kind == 8 && start[1] == end[1] && start[0] != end[0] {
            orthogonal_bridges += 1;
        }
        if (1..=5).contains(&kind) || kind == 8 {
            let axis = if start[1] == end[1] {
                Some(0)
            } else if start[0] == end[0] {
                Some(1)
            } else {
                None
            };
            if let Some(axis) = axis.filter(|axis| start[*axis] != end[*axis]) {
                aligned
                    .entry((layer, axis, start[1 - axis].to_bits()))
                    .or_default()
                    .push([start[axis].min(end[axis]), start[axis].max(end[axis])]);
            }
        }
    }
    assert!(ordinary > 0 && orthogonal_bridges > 0);
    for ((layer, _, _), mut intervals) in aligned {
        intervals.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]));
        assert!(
            intervals.windows(2).all(|pair| pair[0][1] <= pair[1][0]),
            "duplicate aligned actual deposition at layer {layer}"
        );
    }
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .all(|layer| layer.region_coverage.surface_added_area_mm2 == 0.0)
    );
}

#[test]
fn preferred_seams_use_build_sides_and_keep_actual_protected_holes() {
    let scene = Scene::new(HOLE, &[pose(30.0, 40.0, 0.0)]);
    let mut programs = Vec::new();
    for x in [1.0, -1.0] {
        let mut intent = intent();
        intent.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [x, 0.0] };
        let bundle = scene.compile(&intent).unwrap();
        let motion = actual_motion(&bundle);
        for wall in bundle.plan.layers[0]
            .paths
            .iter()
            .filter(|path| path.owner == Some(DepositionOwner::Wall))
        {
            let extremum = wall
                .points_mm
                .iter()
                .map(|p| p[0] * x)
                .fold(f64::NEG_INFINITY, f64::max);
            assert!((wall.points_mm[0][0] * x - extremum).abs() <= 0.0005);
            // The first routed path need not be a wall. Find this wall's actual
            // entry, retaining the byte-derived seam assertion for both rings.
            assert!(motion.windows(2).any(|pair| {
                pair[1].0 == 1
                    && pair[1].1 == 0
                    && (pair[0].2[0] - wall.points_mm[0][0]).abs() <= 0.0005
                    && (pair[0].2[1] - wall.points_mm[0][1]).abs() <= 0.0005
            }));
        }
        for pair in motion.windows(2) {
            if !matches!(pair[1].0, 1..=5 | 8) {
                continue;
            }
            let a = [pair[0].2[0] - 40.0, pair[0].2[1] - 50.0];
            let d = [pair[1].2[0] - pair[0].2[0], pair[1].2[1] - pair[0].2[1]];
            let t = (-(a[0] * d[0] + a[1] * d[1]) / (d[0] * d[0] + d[1] * d[1])).clamp(0.0, 1.0);
            assert!((a[0] + t * d[0]).hypot(a[1] + t * d[1]) >= 3.0 - 0.01);
        }
        assert_eq!(
            bundle.plan.layers[0]
                .paths
                .iter()
                .filter(|p| p.kind == DepositionKind::Perimeter)
                .count(),
            2
        );
        programs.push(bundle.program);
    }
    assert_ne!(programs[0], programs[1]);
}

#[test]
fn build_direction_and_prime_endpoint_resolve_actual_seam_ties() {
    use spiling_contracts::manufacturing::program_coordinates::project_xyz6_point_mm;
    let scene = Scene::new(BOX, &[pose(30.0, 40.0, 0.0)]);
    let mut diagnostic = intent();
    diagnostic.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [1.0, -0.0] };
    let without_prior = scene.compile(&diagnostic).unwrap();
    // The seam is the wall vertex furthest along the preferred direction,
    // ties broken toward -Y: walls need not have a vertex at their bounding
    // box corner.
    let extreme = |wall: &DepositionPath, tie_y: f64| {
        wall.points_mm
            .iter()
            .copied()
            .max_by(|a, b| {
                a[0].total_cmp(&b[0])
                    .then((tie_y * a[1]).total_cmp(&(tie_y * b[1])))
            })
            .unwrap()
    };
    let first = &without_prior.plan.layers[0].paths[0];
    assert_eq!(
        actual_motion(&without_prior)[0].2,
        project_xyz6_point_mm(extreme(first, -1.0)).unwrap()
    );

    let mut complete = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    let JobWorkflow::CompleteMarlin { job } = &mut complete.printer.workflow else {
        panic!("complete-job fixture must declare its lifecycle");
    };
    job.prime_start_mm = [25.0, 70.0, 0.2];
    job.prime_end_mm = [50.0, 70.0, 0.2];
    complete.recipe.seam_policy = SeamPolicy::Nearest;
    let nearest = scene.compile(&complete).unwrap();
    complete.recipe.seam_policy = diagnostic.recipe.seam_policy;
    let preferred = scene.compile(&complete).unwrap();
    for bundle in [&nearest, &preferred] {
        let wall = &bundle.plan.layers[0].paths[0];
        let motion = actual_motion(bundle);
        let body_entry = motion.windows(2).find(|pair| pair[1].0 == 1).unwrap()[0].2;
        assert_eq!(
            body_entry,
            project_xyz6_point_mm(extreme(wall, 1.0)).unwrap()
        );
    }
    let rotated = Scene::new(
        BOX,
        &[RigidPoseMm {
            translation_mm: [70.0, 70.0, 0.0],
            rotation_xyzw: [0.0, 0.0, 1.0, 0.0],
        }],
    );
    let bundle = rotated.compile(&diagnostic).unwrap();
    let start = actual_motion(&bundle)[0].2;
    let wall = &bundle.plan.layers[0].paths[0];
    let expected = wall
        .points_mm
        .iter()
        .copied()
        .map(|point| project_xyz6_point_mm(point).unwrap())
        .min_by(|a, b| b[0].total_cmp(&a[0]).then_with(|| a[1].total_cmp(&b[1])))
        .unwrap();
    assert_eq!(
        start, expected,
        "the authored build direction stays in world coordinates after source rotation"
    );
}

#[test]
fn saved_verification_cannot_authorize_an_incompatible_producer() {
    let mut bundle = Scene::new(BOX, &[RigidPoseMm::IDENTITY])
        .compile(&intent())
        .unwrap();
    assert!(bundle.verification.verified);
    for (planner, kernel) in [
        (
            format!("incompatible-{PLANNER_VERSION}"),
            KERNEL_NAME.into(),
        ),
        (PLANNER_VERSION.into(), "monstertruck".into()),
    ] {
        bundle.provenance.planner_version = planner;
        bundle.provenance.kernel.name = kernel;
        let bytes = encode(&bundle);
        let decoded = reload(&bytes, &bundle.program);
        for output in [
            VerificationOutput::ReportOnly,
            VerificationOutput::ReportAndMotion,
        ] {
            assert_eq!(
                inspect_bundle(
                    &decoded,
                    &SourceHash::from_bytes(&bytes),
                    output,
                    &AtomicBool::new(false)
                )
                .err()
                .unwrap()
                .code,
                ManufacturingErrorCode::UnsupportedCapability,
            );
        }
    }
}

#[test]
fn native_box_preserves_material_and_replayed_extrusion_accounting() {
    let scene = Scene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let intent = intent();
    let bundle = scene.compile(&intent).unwrap();
    assert_eq!(bundle.plan.layers.len(), 20);
    assert_eq!(bundle.plan.layers[0].z_mm, 0.4);
    assert_eq!(bundle.plan.layers[0].section_z_mm, 0.2);
    for layer in &bundle.plan.layers {
        let walls: Vec<_> = layer
            .paths
            .iter()
            .filter(|path| path.owner == Some(DepositionOwner::Wall))
            .collect();
        assert!(!walls.is_empty());
        for wall in walls {
            assert_eq!(wall.points_mm.first(), wall.points_mm.last());
            assert!(wall.points_mm.iter().all(|point| {
                (0.0..=20.0).contains(&point[0]) && (0.0..=10.0).contains(&point[1])
            }));
        }
    }
    // The native box remains 20x10x8. Wall allocation may change, but every
    // nominal stroke must account for its own realized width and physical height.
    assert!(
        (bundle
            .plan
            .layers
            .iter()
            .map(|layer| layer.height_mm)
            .sum::<f64>()
            - 8.0)
            .abs()
            < 1e-7
    );
    let expected = bundle
        .plan
        .layers
        .iter()
        .map(|layer| {
            let coverage = &layer.region_coverage;
            assert!((coverage.source_section_area_mm2 - 200.0).abs() < 1e-7);
            assert!((coverage.section_area_mm2 - 200.0).abs() < 1e-7);
            assert_eq!(coverage.protected_hole_area_mm2, 0.0);
            assert_eq!(coverage.intentional_void_area_mm2, 0.0);
            let volume = layer
                .paths
                .iter()
                .map(|path| {
                    let height = path.height_mm();
                    let factor = intent.recipe.flow_multiplier
                        * if layer.index == 0 {
                            intent.recipe.process.first_layer_flow_factor
                        } else {
                            1.0
                        }
                        * if path.kind == DepositionKind::Bridge {
                            intent.recipe.process.bridge_flow_factor
                        } else {
                            1.0
                        };
                    path.checked_edges()
                        .unwrap()
                        .map(|edge| {
                            let area = (edge.width_mm - height) * height
                                + std::f64::consts::PI * (height * 0.5).powi(2);
                            (edge.points_mm[1][0] - edge.points_mm[0][0])
                                .hypot(edge.points_mm[1][1] - edge.points_mm[0][1])
                                * area
                                * factor
                        })
                        .sum::<f64>()
                })
                .sum::<f64>();
            assert!((coverage.nominal_deposition_volume_mm3 - volume).abs() < 1e-7);
            volume
        })
        .sum::<f64>();
    // Micrometre coordinates and five-decimal E: compare to 0.01%.
    assert!((bundle.verification.deposited_volume_mm3 - expected).abs() < expected * 1e-4);
    assert!(
        (bundle.verification.filament_length_mm
            - expected / (std::f64::consts::PI * 0.875f64.powi(2)))
        .abs()
            < expected / (std::f64::consts::PI * 0.875f64.powi(2)) * 1e-4
    );
    assert!(
        verify_bundle(&bundle, &AtomicBool::new(false))
            .unwrap()
            .verified
    );
    assert_eq!(bundle.provenance.definitions, scene.stored);
}

#[test]
fn native_cylinder_and_through_hole_replay_keep_nominal_material_and_voids() {
    for (bytes, expected_volume) in [
        (CYLINDER, 200.0 * std::f64::consts::PI),
        (HOLE, 8.0 * (400.0 - 9.0 * std::f64::consts::PI)),
    ] {
        let scene = Scene::new(bytes, &[RigidPoseMm::IDENTITY]);
        let bundle = scene.compile(&intent()).unwrap();
        assert!(
            (bundle.verification.deposited_volume_mm3 - expected_volume).abs() / expected_volume
                < 0.05
        );
        if bytes == HOLE {
            assert_eq!(
                bundle.plan.layers[0]
                    .paths
                    .iter()
                    .filter(|p| p.kind == DepositionKind::Perimeter)
                    .count(),
                2
            );
            for layer in &bundle.plan.layers {
                for path in &layer.paths {
                    for edge in path.points_mm.windows(2) {
                        let a = [edge[0][0] - 10.0, edge[0][1] - 10.0];
                        let d = [edge[1][0] - edge[0][0], edge[1][1] - edge[0][1]];
                        let t = (-(a[0] * d[0] + a[1] * d[1]) / (d[0] * d[0] + d[1] * d[1]))
                            .clamp(0.0, 1.0);
                        assert!((a[0] + t * d[0]).hypot(a[1] + t * d[1]) >= 3.0 - 0.01);
                    }
                }
            }
        }
    }
}

#[test]
fn compilation_preserves_authored_occurrence_order_through_fresh_replay() {
    let mut scene = Scene::new(BOX, &[RigidPoseMm::IDENTITY, pose(30.0, 0.0, 0.0)]);
    scene.occurrences.reverse();
    let bundle = scene.compile(&intent()).unwrap();
    assert_eq!(bundle.provenance.occurrences, scene.occurrences);
    bundle.validate().unwrap();
    let encoded = encode(&bundle);
    let reopened = reload(&encoded, &bundle.program);
    let inspection = inspect_bundle(
        &reopened,
        &SourceHash::from_bytes(&encoded),
        VerificationOutput::ReportOnly,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(reopened.provenance.occurrences, scene.occurrences);
    assert_eq!(
        inspection.provenance.input_hash,
        bundle.provenance.input_hash
    );
    assert!(inspection.report.deposited_volume_mm3 > 0.0);
}

#[test]
fn repeated_definition_placements_and_overlap_union_are_material_not_duplicates() {
    let data = intent();
    let one = Scene::new(BOX, &[RigidPoseMm::IDENTITY])
        .compile(&data)
        .unwrap();
    let separated = Scene::new(
        BOX,
        &[
            pose(0.0, 0.0, 0.0),
            pose(30.0, 0.0, 0.0),
            pose(60.0, 0.0, 0.0),
        ],
    )
    .compile(&data)
    .unwrap();
    assert_eq!(separated.provenance.definitions.len(), 1);
    assert_eq!(separated.provenance.occurrences.len(), 3);
    assert!(
        (separated.verification.deposited_volume_mm3 - 3.0 * one.verification.deposited_volume_mm3)
            .abs()
            < 0.001
    );
    let duplicate = Scene::new(BOX, &[RigidPoseMm::IDENTITY, RigidPoseMm::IDENTITY])
        .compile(&data)
        .unwrap();
    assert!(
        (duplicate.verification.deposited_volume_mm3 - one.verification.deposited_volume_mm3).abs()
            < 0.001
    );
    let overlap = Scene::new(BOX, &[RigidPoseMm::IDENTITY, pose(10.0, 0.0, 0.0)])
        .compile(&data)
        .unwrap();
    // The overlap is one 30 x 10 mm union on every layer, not two summed boxes.
    let coverage = &overlap.plan.native_geometry;
    assert_eq!(coverage.evidence, PreflightEvidence::Tolerant);
    assert_eq!(
        coverage.certified_layer_count,
        overlap.plan.layers.len() as u32
    );
    assert_eq!(
        coverage.source_feature_coverage.disjoint_source_layer_count,
        0
    );
    assert_eq!(
        coverage
            .source_feature_coverage
            .invariant_source_union_layer_count,
        0
    );
    assert!(
        overlap
            .plan
            .layers
            .iter()
            .all(|layer| { (layer.region_coverage.source_section_area_mm2 - 300.0).abs() < 1e-6 })
    );
    assert!(overlap.verification.deposited_volume_mm3 > one.verification.deposited_volume_mm3);
    assert!(
        overlap.verification.deposited_volume_mm3 < 2.0 * one.verification.deposited_volume_mm3
    );
}

#[test]
fn rigid_rotated_sections_and_nonzero_bed_use_declared_world_frame() {
    let mut data = intent();
    let original = Scene::new(BOX, &[RigidPoseMm::IDENTITY])
        .compile(&data)
        .unwrap();
    data.printer.build_envelope.min[2] = 5.0;
    let angle = std::f64::consts::FRAC_PI_4;
    let rotated = RigidPoseMm {
        translation_mm: [30.0, 0.0, 5.0],
        rotation_xyzw: [0.0, 0.0, angle.sin(), angle.cos()],
    };
    let scene = Scene::new(BOX, &[rotated]);
    let bundle = scene.compile(&data).unwrap();
    assert!((bundle.plan.layers[0].z_mm - 5.4).abs() < 1e-12);
    assert!((bundle.plan.layers[0].section_z_mm - 5.2).abs() < 1e-12);
    assert!(
        (bundle.verification.deposited_volume_mm3 - original.verification.deposited_volume_mm3)
            .abs()
            < 0.001
    );
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|l| &l.paths)
            .flat_map(|p| &p.points_mm)
            .all(|p| p[0] >= 20.0 - 1e-6
                && p[0] <= 30.0 + 1e-6
                && p[1] >= -1e-6
                && p[1] <= 20.0 + 1e-6)
    );
}

#[test]
fn unsupported_thin_support_envelope_and_invalid_profiles_are_errors() {
    let scene = Scene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut data = intent();
    data.recipe.bead_width_mm = 12.0;
    data.printer.deposition_limits.min_bead_width_mm = 12.0;
    data.printer.deposition_limits.max_bead_width_mm = 12.0;
    data.recipe.print_speed_mm_s = 1.0;
    assert_eq!(
        scene.compile(&data).err().unwrap().code,
        ManufacturingErrorCode::UnsupportedGeometry
    );
    // Supports off: the cantilever is printed and its overhang reported.
    let elevated = Scene::new(BOX, &[pose(0.0, 0.0, 0.0), pose(10.0, 0.0, 8.0)]);
    let cantilever = elevated.compile(&intent()).unwrap();
    assert!(
        cantilever
            .plan
            .layers
            .iter()
            .any(|layer| layer.region_coverage.unsupported_overhang_mm > 0.0)
    );
    data = intent();
    data.recipe.layer_height_mm = 0.3;
    let variable = scene.compile(&data).unwrap();
    let last = variable.plan.layers.last().unwrap();
    assert!((last.z_mm - 8.0).abs() < 1e-6);
    assert!(last.height_mm > 0.0 && last.height_mm < data.recipe.layer_height_mm);
    assert!(variable.verification.verified);
    data = intent();
    data.printer.build_envelope.max[0] = 19.0;
    assert_eq!(
        scene.compile(&data).err().unwrap().code,
        ManufacturingErrorCode::UnsupportedGeometry
    );
    for case in 0..4 {
        data = intent();
        match case {
            0 => data.recipe.print_speed_mm_s = 201.0,
            1 => data.printer.max_volumetric_flow_mm3_s = 0.0,
            2 => data.recipe.flow_multiplier = f64::NAN,
            _ => data.recipe.infill_fraction = -0.01,
        }
        assert!(scene.compile(&data).is_err());
    }
    // A low flow ceiling slows deposition to it instead of refusing.
    data = intent();
    data.printer.max_volumetric_flow_mm3_s = 0.5;
    let slowed = scene.compile(&data).unwrap();
    assert!(slowed.verification.flow_limited_segments > 0);
    data = intent();
    // A layer thinner than the printer's Z step is outside the process
    // envelope; the layer budget itself is covered by the schedule tests.
    data.recipe.layer_height_mm = 0.001;
    assert_eq!(
        scene.compile(&data).err().unwrap().code,
        ManufacturingErrorCode::InvalidSpecification
    );
    assert_eq!(
        compile(scene.input(&intent()), &AtomicBool::new(true))
            .err()
            .unwrap()
            .code,
        ManufacturingErrorCode::Cancelled
    );
}

#[test]
fn replay_rejects_tampered_program_and_fingerprint_even_with_verified_flag() {
    let scene = Scene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut bundle = scene.compile(&intent()).unwrap();
    let appended = format!("{}G28\n", bundle.program_text().unwrap());
    // Changed bytes without a matching descriptor refuse before replay.
    let unbound = {
        let mut unbound = bundle.clone();
        unbound.program = chunks(&appended);
        unbound
    };
    assert_eq!(
        verify_bundle(&unbound, &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::CorruptArtifact
    );
    // A consistently described edit is still rejected by independent replay.
    bundle = with_program(&bundle, &appended);
    assert!(verify_bundle(&bundle, &AtomicBool::new(false)).is_err());
    let mut bundle = scene.compile(&intent()).unwrap();
    bundle.provenance.intent.recipe.material_revision = "changed".into();
    assert!(verify_bundle(&bundle, &AtomicBool::new(false)).is_err());
}

#[test]
fn vertical_slab_transition_keeps_upper_material_inside_fresh_native_sections() {
    use geo::{Contains, LineString, Point, Polygon};
    use spiling_contracts::geometry::PlaneMm;

    let mut scene = Scene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let upper = Arc::new(spiling_geometry::source::SourceDefinition::from(
        spiling_geometry::from_step_bytes_with_cancel(CYLINDER, &AtomicBool::new(false)).unwrap(),
    ));
    let upper_id = upper.id().clone();
    scene.stored.push(StoredDefinition {
        definition_id: upper_id.clone(),
        provenance: upper.provenance().clone(),
    });
    scene.occurrences.push(OccurrenceRecord {
        occurrence_id: OccurrenceId::new(2).unwrap(),
        definition_id: upper_id.clone(),
        pose: pose(10.0, 5.0, 8.0),
    });
    scene.definitions.insert(upper_id, upper.clone());
    let bundle = scene.compile(&intent()).unwrap();
    assert_eq!(bundle.plan.layers.len(), 40);
    for layer in &bundle.plan.layers[20..] {
        for point in layer.paths.iter().flat_map(|path| &path.points_mm) {
            assert!((point[0] - 10.0).hypot(point[1] - 5.0) <= 4.71);
            assert_eq!(point[2], layer.z_mm);
        }
    }
    for index in [20, 39] {
        let layer = &bundle.plan.layers[index];
        let native = spiling_geometry::section_with_byte_limit(
            upper.native().unwrap(),
            PlaneMm {
                origin_mm: [0.0, 0.0, layer.section_z_mm - 8.0],
                normal: [0.0, 0.0, 1.0],
            },
            &AtomicBool::new(false),
            4 * 1024 * 1024,
        )
        .unwrap();
        let boundary = native
            .into_loops()
            .into_iter()
            .find(|boundary| !boundary.is_hole)
            .unwrap();
        let polygon = Polygon::new(
            LineString::from(
                boundary
                    .points_mm
                    .into_iter()
                    .map(|p| (p[0], p[1]))
                    .collect::<Vec<_>>(),
            ),
            Vec::new(),
        );
        for edge in layer
            .paths
            .iter()
            .flat_map(|path| path.points_mm.windows(2))
        {
            let midpoint = Point::new(
                (edge[0][0] + edge[1][0]) * 0.5 - 10.0,
                (edge[0][1] + edge[1][1]) * 0.5 - 5.0,
            );
            assert!(polygon.contains(&midpoint));
        }
    }
}

#[test]
fn actual_motion_inspection_rounding_coincident_travel_and_fixture() {
    let mut scene = Scene::new(BOX, &[RigidPoseMm::IDENTITY]);
    scene.id = ProjectId::parse("550e8400-e29b-41d4-a716-446655440000").unwrap();
    let intent = intent();
    let cancel = AtomicBool::new(false);
    let mut bundle = scene.compile(&intent).unwrap();
    // A supported two-path plan retains actual source provenance; only the first
    // endpoint has an intentionally visible serialization-rounding deviation.
    bundle.plan.layers.truncate(1);
    bundle.plan.native_geometry.certified_layer_count = 1;
    bundle.plan.layers[0].z_mm = 0.4;
    bundle.plan.layers[0].paths = vec![
        DepositionPath {
            material_domain: None,
            kind: DepositionKind::SolidFill,
            owner: None,
            width: WidthProfile::Constant {
                width_mm: intent.recipe.bead_width_mm,
            },
            physical_z_mm: [0.0, 0.4],
            points_mm: vec![[1.000_000_4, 1.0, 0.4], [5.0, 1.0, 0.4]],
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
            width: WidthProfile::Constant {
                width_mm: intent.recipe.bead_width_mm,
            },
            physical_z_mm: [0.0, 0.4],
            points_mm: vec![[5.0, 1.0, 0.4], [9.0, 1.0, 0.4]],
            arcs: Vec::new(),
            exposed: false,
            connectors: Vec::new(),
            overhangs: Vec::new(),
            ams_slot: None,
        },
    ];
    let recipe = &intent.recipe;
    let bead_area = ((recipe.bead_width_mm - recipe.layer_height_mm) * recipe.layer_height_mm
        + std::f64::consts::PI * (recipe.layer_height_mm * 0.5).powi(2))
        * recipe.flow_multiplier;
    bundle.plan.layers[0]
        .region_coverage
        .nominal_deposition_volume_mm3 = bundle.plan.layers[0]
        .paths
        .iter()
        .flat_map(|path| path.points_mm.windows(2))
        .map(|edge| {
            (edge[1][0] - edge[0][0])
                .hypot(edge[1][1] - edge[0][1])
                .hypot(edge[1][2] - edge[0][2])
                * bead_area
        })
        .sum();
    bundle.program = backend::emit(&bundle.plan, &intent, &cancel).unwrap();
    bundle.bundle.program = crate::program_descriptor(&bundle.program);
    bundle.verification =
        verifier::verify(&bundle.program, &bundle.plan, &intent, &cancel).unwrap();
    let bundle_bytes = encode(&bundle);
    let hash = SourceHash::from_bytes(&bundle_bytes);
    let inspection =
        inspect_bundle(&bundle, &hash, VerificationOutput::ReportAndMotion, &cancel).unwrap();
    assert!(inspection.report.max_position_error_mm > 0.0);
    assert_eq!(
        inspection.provenance,
        ManufacturingInspectionProvenance::from(&bundle.provenance)
    );
    let replay = inspection.replay.unwrap();
    let replay_bytes = replay.bytes.to_vec().unwrap();
    assert_eq!(replay.info.event_count, 4);
    assert_eq!(replay.info.travel_count, 2);
    assert_eq!(replay_bytes[REPLAY_HEADER_BYTES + REPLAY_FLAGS_OFFSET], 0);
    assert_eq!(
        replay_bytes[REPLAY_HEADER_BYTES + 2 * REPLAY_RECORD_BYTES + REPLAY_FLAGS_OFFSET],
        1
    );
    let positions: Vec<[f64; 3]> = replay_bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
        .iter()
        .map(|r| ReplayRecord::decode(r).position_mm())
        .collect();
    assert_eq!(positions[0], [1.0, 1.0, 0.4]);
    assert_ne!(positions[0], bundle.plan.layers[0].paths[0].points_mm[0]);
    assert_eq!(positions[1], positions[2]);
    // Dose follows the actual XYZ6 chord, including the first endpoint's visible
    // rounding, and replay preserves the emitted eight-decimal absolute E.
    let filament_area = std::f64::consts::PI * (recipe.filament_diameter_mm * 0.5).powi(2);
    let mut expected_extrusion = 0.0;
    for (index, record) in replay_bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
        .iter()
        .enumerate()
    {
        let rec = ReplayRecord::decode(record);
        if rec.kind != 0 {
            let a = positions[index - 1];
            let b = positions[index];
            expected_extrusion +=
                (b[0] - a[0]).hypot(b[1] - a[1]).hypot(b[2] - a[2]) * bead_area / filament_area;
        }
        assert_eq!(
            rec.e_mm(),
            (expected_extrusion
                * spiling_contracts::manufacturing::program_coordinates::PROGRAM_E_SCALE)
                .round()
                / spiling_contracts::manufacturing::program_coordinates::PROGRAM_E_SCALE
        );
    }
    let replay_hash = SourceHash::from_bytes(&replay_bytes);
    let descriptor = ReplayDisplayDescriptor {
        pages: replay.pages.clone(),
        info: replay.info,
        resource: spiling_contracts::ArtifactView {
            name: format!("artifacts/{}", replay_hash.as_str()),
            size_bytes: replay_bytes.len().to_string(),
            sha256: replay_hash.as_str().into(),
            media_type: REPLAY_MEDIA_TYPE.into(),
        },
    };
    descriptor
        .validate_for_record(&ManufacturingArtifactRecord {
            hash: hash.clone(),
            input_hash: bundle.provenance.input_hash.clone(),
            byte_count: bundle_bytes.len() as u32,
            summary: bundle.summary(),
            program: bundle.bundle.program.clone(),
        })
        .unwrap();
    validate_replay_display(&replay_bytes, &descriptor).unwrap();
    let mut corrupted = replay_bytes.clone();
    corrupted[REPLAY_HEADER_BYTES + REPLAY_FLAGS_OFFSET] = 1;
    let changed_hash = SourceHash::from_bytes(&corrupted);
    let mut corrupted_descriptor = descriptor.clone();
    corrupted_descriptor.resource.name = format!("artifacts/{}", changed_hash.as_str());
    corrupted_descriptor.resource.sha256 = changed_hash.as_str().into();
    assert!(validate_replay_display(&corrupted, &corrupted_descriptor).is_err());
    assert!(
        inspect_bundle(&bundle, &hash, VerificationOutput::ReportOnly, &cancel)
            .unwrap()
            .replay
            .is_none()
    );
    let invalid_bundle = with_program(
        &bundle,
        &bundle.program_text().unwrap().replacen("G1 ", "G0 ", 1),
    );
    assert!(
        inspect_bundle(
            &invalid_bundle,
            &hash,
            VerificationOutput::ReportAndMotion,
            &cancel
        )
        .is_err()
    );
    assert_eq!(
        inspect_bundle(
            &bundle,
            &hash,
            VerificationOutput::ReportAndMotion,
            &AtomicBool::new(true)
        )
        .err()
        .unwrap()
        .code,
        ManufacturingErrorCode::Cancelled
    );
    // The ABI golden owns decoded layout and motion, not producer-dependent identity.
    use std::fmt::Write;
    let mut hex = String::with_capacity(replay_bytes.len() * 2);
    for byte in &replay_bytes {
        write!(&mut hex, "{byte:02x}").unwrap();
    }
    let mut fixture = serde_json::json!({ "encoding":"hex", "descriptor":descriptor,
        "data":hex, "actual_positions":positions, "program":bundle.program_text().unwrap() });
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/protocol/replay.json"
    );
    if std::env::var_os("SPILING_UPDATE_REPLAY_FIXTURE").is_some() {
        std::fs::write(path, serde_json::to_vec_pretty(&fixture).unwrap()).unwrap();
    } else {
        let mut committed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        for value in [&mut committed, &mut fixture] {
            // Producer freshness is checked against the captured bundle above.
            // As with the sparse ABI golden, changing a producer must not
            // require replacing unchanged motion bytes or decoded dimensions.
            let info = value["descriptor"]["info"].as_object_mut().unwrap();
            info.remove("bundle_hash");
            info.remove("verifier_version");
        }
        assert_eq!(committed, fixture, "native replay ABI golden drift");
    }
}

#[test]
fn native_grid_infill_emits_both_half_density_families_and_replays() {
    let scene = Scene::new(BOX, &[pose(30.0, 40.0, 0.0)]);
    let mut requested = intent();
    requested.recipe.infill_fraction = 0.3;
    requested.recipe.sparse_infill = SparseInfillPolicy::Grid;
    requested.recipe.layer_height_mm = 0.2;
    requested.recipe.bead_width_mm = 0.45;
    requested.recipe.perimeter_count = 2;
    requested.recipe.process.max_bridge_span_mm = 10.0;
    let bundle = scene.compile(&requested).unwrap();
    assert!(bundle.verification.verified);
    let motion = actual_motion(&bundle);
    let connectors = connector_moves(&bundle);
    let mut families = std::collections::BTreeMap::<u32, u8>::new();
    for pair in motion.windows(2) {
        let (kind, layer, end) = pair[1];
        if kind != 5 {
            continue;
        }
        let start = pair[0].2;
        if is_connector(&connectors, start, end) {
            continue;
        }
        let family = if start[0] == end[0] && start[1] != end[1] {
            1
        } else if start[1] == end[1] && start[0] != end[0] {
            2
        } else {
            panic!("noncardinal grid row")
        };
        *families.entry(layer).or_default() |= family;
    }
    assert!(!families.is_empty());
    assert!(families.values().all(|bits| *bits == 3));
    assert!(bundle.plan.sparse_bands.is_empty());
    let height: f64 = 0.2;
    let expected_pitch =
        ((0.45 - height) * height + std::f64::consts::PI * (height / 2.0).powi(2)) / height / 0.15;
    for layer in &bundle.plan.layers {
        for fixed in [0, 1] {
            // Every road between wall connectors is one grid row.
            let mut coordinates: Vec<_> = layer
                .paths
                .iter()
                .filter(|p| p.kind == DepositionKind::SparseFill)
                .flat_map(|p| {
                    p.road_ranges()
                        .map(|(first, last)| (p.points_mm[first], p.points_mm[last]))
                })
                .filter(|(a, b)| a[fixed] == b[fixed])
                .map(|(a, _)| a[fixed])
                .collect();
            coordinates.sort_by(f64::total_cmp);
            coordinates.dedup();
            for pair in coordinates.windows(2) {
                assert!((pair[1] - pair[0] - expected_pitch).abs() <= 1.1e-6);
            }
        }
    }
    // Remove an entire family from plan AND emitted bytes, and reconcile dose.
    // Fresh replay must reject this self-consistent but incomplete grid.
    let mut missing = bundle.plan.clone();
    for layer in &mut missing.layers {
        layer.paths.retain(|p| {
            p.kind != DepositionKind::SparseFill
                || p.road_ranges()
                    .all(|(first, last)| p.points_mm[first][0] != p.points_mm[last][0])
        });
    }
    let error = assert_reemitted_interface_refuses(missing, &requested);
    assert!(error.message.contains("orthogonal line family"));
    // Changing only the captured policy cannot bless a different pattern.
    let mut wrong = bundle.clone();
    wrong.provenance.intent.recipe.sparse_infill = SparseInfillPolicy::Fine;
    assert!(
        inspect_bundle(
            &wrong,
            &SourceHash::from_bytes(&encode(&wrong)),
            VerificationOutput::ReportOnly,
            &AtomicBool::new(false)
        )
        .is_err()
    );
}

#[test]
fn fresh_report_retains_recorded_overhangs_without_inventing_locations() {
    let scene = Scene::new(BOX, &[pose(30.0, 40.0, 0.0)]);
    let mut requested = intent();
    requested.recipe.infill_fraction = 1.0;
    requested.recipe.supports = SupportPolicy::Disabled;
    let bundle = scene.compile(&requested).unwrap();
    let original = verify_bundle(&bundle, &AtomicBool::new(false)).unwrap();
    assert!(
        !original
            .limitations
            .iter()
            .any(|message| message.starts_with("Unsupported deposition reported"))
    );
    let mut changed = bundle.plan.clone();
    changed.layers[2].region_coverage.unsupported_overhang_mm = 2.5;
    changed.layers[4].region_coverage.unsupported_overhang_mm = 1.5;
    let actual = backend::emit(&changed, &requested, &AtomicBool::new(false)).unwrap();
    let report =
        verifier::verify_actual(&actual, &changed, &requested, &AtomicBool::new(false), None)
            .unwrap();
    assert!(report.verified);
    assert_eq!(report.limitations.len(), original.limitations.len() + 1);
    assert!(report.limitations[0].contains("2 layers"));
    assert!(report.limitations[0].contains("2.500 mm"));
    assert!(report.limitations[0].contains("not an exact-location inventory"));
}

fn cathedral_intent(fraction: f64) -> ManufacturingIntent {
    let mut requested = intent();
    requested.recipe.infill_fraction = fraction;
    requested.recipe.sparse_infill = SparseInfillPolicy::web_roof();
    requested.recipe.layer_height_mm = 0.2;
    requested.recipe.bead_width_mm = 0.45;
    requested.recipe.perimeter_count = 2;
    requested
}

fn cathedral_roads(layer: &PrintLayer) -> impl Iterator<Item = (usize, &DepositionPath)> {
    layer.paths.iter().enumerate().filter(|(_, p)| {
        p.kind == DepositionKind::SparseFill
            && matches!(p.owner, Some(DepositionOwner::Regional { .. }))
    })
}

#[test]
fn cathedral_rooms_are_closed_loops_with_roof_teeth_and_replay_rejects_damage() {
    let scene = Scene::new(BOX, &[pose(30.0, 40.0, 0.0)]);
    let mut requested = cathedral_intent(0.1);
    // Rooms wider than the roof spacing need teeth.
    requested.recipe.process.max_bridge_span_mm = 4.0;
    let bundle = scene.compile(&requested).unwrap();
    assert!(bundle.verification.verified);
    let plan = &bundle.plan;
    let sparse: Vec<usize> = (0..plan.layers.len())
        .filter(|&i| cathedral_roads(&plan.layers[i]).next().is_some())
        .collect();
    assert!(!sparse.is_empty());
    for &i in &sparse {
        for (_, road) in cathedral_roads(&plan.layers[i]) {
            assert_eq!(
                road.points_mm.first(),
                road.points_mm.last(),
                "rooms are closed loops"
            );
        }
    }
    // Under the roof, rooms carry teeth: more points than a pinned room.
    let low = sparse[1];
    let high = *sparse.last().unwrap();
    let points = |i: usize| -> usize {
        cathedral_roads(&plan.layers[i])
            .map(|(_, p)| p.points_mm.len())
            .sum()
    };
    assert!(points(high) > points(low), "roof teeth grow under the roof");
    verify_bundle(&bundle, &AtomicBool::new(false)).unwrap();
    let restored = ManufacturingResult::new(
        decode_bundle(&encode(&bundle)).unwrap(),
        bundle.program.clone(),
    )
    .unwrap();
    verify_bundle(&restored, &AtomicBool::new(false)).unwrap();

    let middle = sparse[sparse.len() / 2];
    // A missing room loop leaves its walls single.
    let mut missing = plan.clone();
    let (road, _) = cathedral_roads(&missing.layers[middle])
        .max_by_key(|(_, p)| p.points_mm.len())
        .unwrap();
    missing.layers[middle].paths.remove(road);
    let error = assert_emitted_refuses(missing, &requested, false);
    assert!(error.message.contains("bonded bead"), "{error:?}");
    // A road outside its room domain.
    let mut outside = plan.clone();
    let (road, _) = cathedral_roads(&outside.layers[middle])
        .max_by_key(|(_, p)| p.points_mm.len())
        .unwrap();
    for point in &mut outside.layers[middle].paths[road].points_mm {
        point[1] += 0.3;
    }
    let error = assert_emitted_refuses(outside, &requested, false);
    assert!(error.message.contains("Cathedral"), "{error:?}");
    // Teeth removed under the roof: the roof is no longer carried.
    let mut toothless = plan.clone();
    let below = high;
    let (template, _) = cathedral_roads(&plan.layers[low]).next().unwrap();
    let _ = template;
    let bare: Vec<DepositionPath> = cathedral_roads(&plan.layers[low])
        .map(|(_, p)| {
            let mut p = p.clone();
            for point in &mut p.points_mm {
                point[2] = plan.layers[below].z_mm;
            }
            p.physical_z_mm = plan.layers[below].paths
                [cathedral_roads(&plan.layers[below]).next().unwrap().0]
                .physical_z_mm;
            p
        })
        .collect();
    toothless.layers[below].paths.retain(|p| {
        !(p.kind == DepositionKind::SparseFill
            && matches!(p.owner, Some(DepositionOwner::Regional { .. })))
    });
    toothless.layers[below].paths.extend(bare);
    let error = assert_emitted_refuses(toothless, &requested, false);
    assert!(error.message.contains("Cathedral"), "{error:?}");
}

#[test]
fn cathedral_replay_rejects_a_floating_loop_however_it_is_tessellated() {
    let scene = Scene::new(BOX, &[pose(30.0, 40.0, 0.0)]);
    let requested = cathedral_intent(0.1);
    let bundle = scene.compile(&requested).unwrap();
    let plan = &bundle.plan;
    let sparse: Vec<usize> = (0..plan.layers.len())
        .filter(|&i| cathedral_roads(&plan.layers[i]).next().is_some())
        .collect();
    let middle = sparse[1];
    // The center of a room near the middle of the part, on a layer below any
    // teeth: halfway between neighbouring lattice lines (or a line and the
    // frame) on each axis.
    let domain = &plan.layers[middle].region_coverage.web_roof_domains[0];
    let pitch = crate::planner::cathedral::cell_pitch(
        requested.recipe.bead_width_mm,
        requested.recipe.layer_height_mm,
        requested.recipe.infill_fraction,
    );
    let lines = crate::planner::cathedral::lattice(domain.frame_mm, pitch);
    let center = |axis: usize| {
        let mid = 0.5 * (domain.frame_mm[0][axis] + domain.frame_mm[1][axis]);
        let mut l = vec![domain.frame_mm[0][axis]];
        l.extend(&lines[axis]);
        l.push(domain.frame_mm[1][axis]);
        let k = l.iter().rposition(|&c| c < mid).unwrap().min(l.len() - 2);
        assert!(l[k + 1] - l[k] > 3.0);
        0.5 * (l[k] + l[k + 1])
    };
    let (x, y) = (center(0), center(1));
    let (at, template) = cathedral_roads(&plan.layers[middle]).next().unwrap();
    let z = plan.layers[middle].z_mm;
    for subdivisions in [1usize, 8] {
        let mut floating = plan.clone();
        let mut loop_points = Vec::new();
        let corners = [
            [x - 0.6, y - 0.6],
            [x + 0.6, y - 0.6],
            [x + 0.6, y + 0.6],
            [x - 0.6, y + 0.6],
            [x - 0.6, y - 0.6],
        ];
        for pair in corners.windows(2) {
            for k in 0..subdivisions {
                let t = k as f64 / subdivisions as f64;
                loop_points.push([
                    pair[0][0] + t * (pair[1][0] - pair[0][0]),
                    pair[0][1] + t * (pair[1][1] - pair[0][1]),
                    z,
                ]);
            }
        }
        loop_points.push([corners[0][0], corners[0][1], z]);
        let mut road = template.clone();
        road.points_mm = loop_points;
        // Just before a sparse road, so no later wall seam follows its end.
        floating.layers[middle].paths.insert(at, road);
        let error = assert_emitted_refuses(floating, &requested, false);
        assert!(
            error.message.contains("Cathedral"),
            "{subdivisions}: {error:?}"
        );
    }
}

#[test]
fn cathedral_builds_each_part_of_a_plate_on_one_lattice() {
    let requested = cathedral_intent(0.08);
    let scene = Scene::new(BOX, &[pose(30.0, 40.0, 0.0), pose(60.0, 40.0, 0.0)]);
    let bundle = scene.compile(&requested).unwrap();
    assert!(bundle.verification.verified);
    assert!(bundle.plan.layers.iter().any(|layer| {
        layer
            .region_coverage
            .web_roof_domains
            .iter()
            .any(|domain| domain.extent.len() == 2)
    }));
}

#[test]
fn cathedral_replay_rejects_a_road_crossing_a_bore_between_legal_samples() {
    let scene = Scene::new(HOLE, &[pose(40.0, 40.0, 0.0)]);
    let mut requested = cathedral_intent(0.12);
    requested.recipe.process.max_bridge_span_mm = 4.0;
    let bundle = scene.compile(&requested).unwrap();
    let plan = &bundle.plan;
    let index = (0..plan.layers.len())
        .filter(|&i| {
            cathedral_roads(&plan.layers[i]).next().is_some()
                && plan.layers[i].region_coverage.web_roof_domains[0]
                    .extent
                    .iter()
                    .any(|p| !p.holes.is_empty())
        })
        .nth(2)
        .unwrap();
    let layer = &plan.layers[index];
    let hole = &layer.region_coverage.web_roof_domains[0]
        .extent
        .iter()
        .find(|p| !p.holes.is_empty())
        .unwrap()
        .holes[0];
    let n = (hole.len() - 1) as f64;
    let (cx, cy) = (
        hole[..hole.len() - 1].iter().map(|p| p[0]).sum::<f64>() / n,
        hole[..hole.len() - 1].iter().map(|p| p[1]).sum::<f64>() / n,
    );
    let r = hole
        .iter()
        .map(|p| (p[0] - cx).hypot(p[1] - cy))
        .fold(0.0, f64::max);
    // A chord of the bore, crossed by the first edge well before its middle:
    // both ends and the midpoint of every edge lie in legal material.
    let d = r - 0.6;
    let half = (r * r - d * d).sqrt();
    let (x0, x1, y0) = (cx - half - 1.0, cx + 3.0 * half + 3.0, cy + d);
    let z = layer.z_mm;
    let corners = [[x0, y0], [x1, y0], [x1, y0 + 0.8], [x0, y0 + 0.8], [x0, y0]];
    for p in [[x0, y0], [x1, y0], [0.5 * (x0 + x1), y0]] {
        assert!((p[0] - cx).hypot(p[1] - cy) > r + 0.5, "{p:?}");
    }
    // Inserted before an existing Cathedral road, after the walls, so the
    // walls' deposition order and seams stay as planned.
    let (at, template) = cathedral_roads(layer).next().unwrap();
    let mut road = template.clone();
    road.points_mm = corners.iter().map(|p| [p[0], p[1], z]).collect();
    let mut crossing = plan.clone();
    crossing.layers[index].paths.insert(at, road);
    let error = assert_emitted_refuses(crossing, &requested, false);
    assert!(
        error.message.contains("leaves its room domain"),
        "{error:?}"
    );
}

#[test]
fn cathedral_curved_holed_and_concave_rooms_freshly_replay() {
    for (label, source) in [("cylinder", CYLINDER), ("through-hole", HOLE)] {
        let scene = Scene::new(source, &[pose(40.0, 40.0, 0.0)]);
        let mut requested = cathedral_intent(0.12);
        requested.recipe.process.max_bridge_span_mm = 4.0;
        let bundle = scene
            .compile(&requested)
            .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        assert!(bundle.verification.verified, "{label}");
        verify_bundle(&bundle, &AtomicBool::new(false)).unwrap();
    }
    let input = include_bytes!("../../../fixtures/manufacturing/web-roof.intent.json");
    for (label, source, fraction) in [
        (
            "annulus",
            include_bytes!("../../../fixtures/manufacturing/web-roof/annulus.step").as_slice(),
            0.08,
        ),
        (
            "concave",
            include_bytes!("../../../fixtures/manufacturing/web-roof/u-shape.step").as_slice(),
            0.16,
        ),
    ] {
        let scene = Scene::new(source, &[pose(30., 30., 0.)]);
        let mut requested = decode_intent(input).unwrap();
        requested.recipe.infill_fraction = fraction;
        let bundle = scene
            .compile(&requested)
            .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        assert!(bundle.verification.verified, "{label}");
    }
}

#[test]
fn arc_printers_receive_exact_wall_arcs_that_replay_checks_independently() {
    let cancel = AtomicBool::new(false);
    let scene = Scene::new(HOLE, &[pose(20.0, 20.0, 0.0)]);
    let mut lines = intent();
    lines.printer.capabilities.arc_moves = false;
    let mut arcs = lines.clone();
    arcs.printer.capabilities.arc_moves = true;
    let chords = scene.compile(&lines).unwrap();
    let curved = scene.compile(&arcs).unwrap();
    // The plan is the printer's either way; its wall runs sit on the hole's
    // exact circle, centred on the placed axis.
    let runs: Vec<&ArcRun> = curved
        .bundle
        .plan
        .layers
        .iter()
        .flat_map(|layer| layer.paths.iter().flat_map(|path| &path.arcs))
        .collect();
    assert!(!runs.is_empty());
    let mut centers: Vec<[f64; 2]> = runs.iter().map(|run| run.center_mm).collect();
    centers.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    centers.dedup();
    assert_eq!(centers.len(), 1, "{centers:?}");
    let text =
        |result: &ManufacturingResult| String::from_utf8(result.program.to_vec().unwrap()).unwrap();
    let (line_program, arc_program) = (text(&chords), text(&curved));
    let moves = |program: &str, code: &str| {
        program
            .lines()
            .filter(|line| line.starts_with(code))
            .count()
    };
    assert_eq!(moves(&line_program, "G2 ") + moves(&line_program, "G3 "), 0);
    assert_eq!(
        moves(&arc_program, "G2 ") + moves(&arc_program, "G3 "),
        runs.len()
    );
    assert!(moves(&arc_program, "G1 ") < moves(&line_program, "G1 "));
    assert!(curved.bundle.verification.verified);
    // An arc follows the circle, so it deposits slightly more than chords.
    let total = |program: &str| {
        program
            .lines()
            .filter_map(|line| line.split(" E").nth(1))
            .filter_map(|rest| rest.split(' ').next()?.parse::<f64>().ok())
            .fold(0.0f64, f64::max)
    };
    assert!(total(&arc_program) > total(&line_program));

    // Replay owns the arc semantics: each mutation is refused.
    let plan = &curved.bundle.plan;
    let replay = |program: String, intent: &ManufacturingIntent| {
        crate::verifier::verify(
            &ChunkSource::from_slice(program.as_bytes(), u64::MAX).unwrap(),
            plan,
            intent,
            &cancel,
        )
    };
    replay(arc_program.clone(), &arcs).unwrap();
    let first_arc = arc_program
        .lines()
        .find(|line| line.starts_with("G2 ") || line.starts_with("G3 "))
        .unwrap()
        .to_string();
    let field = |name: char| -> f64 {
        first_arc
            .split(' ')
            .find_map(|word| word.strip_prefix(name)?.parse().ok())
            .unwrap()
    };
    let swap = |from: String, to: String| arc_program.replacen(&from, &to, 1);
    let i = field('I');
    let e = field('E');
    let mutations = [
        // Another center.
        swap(format!("I{i:.3}"), format!("I{:.3}", i + 0.01)),
        // The other direction.
        swap(
            first_arc.clone(),
            if first_arc.starts_with("G2") {
                first_arc.replacen("G2", "G3", 1)
            } else {
                first_arc.replacen("G3", "G2", 1)
            },
        ),
        // Material that does not match the arc's length.
        swap(format!("E{e:.6}"), format!("E{:.6}", e + 0.001)),
        // The arc cut short: its chords would be skipped.
        swap(first_arc.clone(), String::new()),
    ];
    for (k, program) in mutations.into_iter().enumerate() {
        assert!(replay(program, &arcs).is_err(), "mutation {k}");
    }
    // A printer without arc moves never accepts one.
    assert!(replay(arc_program, &lines).is_err());
}

#[test]
fn bambu_arc_header_matches_independently_decoded_filament() {
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let setup = catalog.find_setup("bambulab.a1-mini.04").unwrap();
    let intent = crate::create_default_intent(
        Arc::new(catalog.stock_capture(setup).unwrap()),
        crate::generic_selection(setup, "pla").unwrap(),
        crate::QualityPreset::Draft,
        crate::SupportChoice::Off,
    )
    .unwrap();
    let built = Scene::new(HOLE, &[pose(80.0, 80.0, 0.0)])
        .compile(&intent)
        .unwrap();
    let program = built.program_text().unwrap();
    assert!(
        program
            .lines()
            .any(|line| line.starts_with("G2 ") || line.starts_with("G3 "))
    );
    let filament_mm: f64 = program
        .lines()
        .find_map(|line| line.strip_prefix("; total filament length [mm] : "))
        .unwrap()
        .parse()
        .unwrap();
    let replay = verify_bundle(&built, &AtomicBool::new(false)).unwrap();
    let decoded_mm = replay.filament_length_mm
        + replay.priming_filament_length_mm
        + replay.adhesion_filament_length_mm
        + replay.support_filament_length_mm;
    assert!((filament_mm - decoded_mm).abs() <= 0.0051);
}

#[test]
fn bambu_inspection_writes_and_independently_rereads_a_deterministic_package() {
    use spiling_contracts::hardware::builtin_catalog;
    let catalog = builtin_catalog().unwrap();
    let setup = catalog.find_setup("bambulab.a1-mini.04").unwrap();
    let mut selection = crate::generic_selection(setup, "pla").unwrap();
    selection.display_srgb = Some([0x1A, 0x73, 0xE8]);
    let hardware = std::sync::Arc::new(catalog.stock_capture(setup).unwrap());
    let requested = crate::create_default_intent(
        hardware,
        selection,
        crate::QualityPreset::Draft,
        crate::SupportChoice::Off,
    )
    .unwrap();
    let mut pose = RigidPoseMm::IDENTITY;
    pose.translation_mm = [80.0, 80.0, 0.0];
    let scene = Scene::new(BOX, &[pose]);
    let bundle = scene.compile(&requested).unwrap();
    let bytes = encode(&bundle);
    let hash = SourceHash::from_bytes(&bytes);
    let cancel = AtomicBool::new(false);
    let report = inspect_bundle(&bundle, &hash, VerificationOutput::ReportOnly, &cancel)
        .unwrap()
        .report;
    let cube = delivery::PackageObject {
        name: "box".into(),
        vertices: vec![
            [80.0, 80.0, 0.0],
            [90.0, 80.0, 0.0],
            [80.0, 90.0, 0.0],
            [80.0, 80.0, 8.0],
        ],
        triangles: vec![[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]],
    };
    let objects = [cube];
    let inspect = || {
        delivery_package(&bundle, &hash, &report, &objects, &cancel)
            .unwrap()
            .unwrap()
    };
    let first = inspect();
    let package = &first;
    assert_eq!(package.info.format, DeliveryPackageFormat::BambuGcode3mfV1);
    assert_eq!(package.info.bundle_hash, hash);
    assert_eq!(package.info.members.len(), 13);
    // Deterministic bytes for one bundle.
    assert_eq!(inspect().bytes, package.bytes);
    // Tampering with any member is caught by the independent reader.
    let original = package.bytes.to_vec().unwrap();
    let rewrite = |name: &str, edit: &dyn Fn(Vec<u8>) -> Vec<u8>| {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&original)).unwrap();
        let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for i in 0..archive.len() {
            let mut file = archive.by_index(i).unwrap();
            let member = file.name().to_string();
            let mut data = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut data).unwrap();
            if member == name {
                data = edit(data);
            }
            out.start_file(member, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut out, &data).unwrap();
        }
        let bytes = out.finish().unwrap().into_inner();
        ChunkSource::from_slice(&bytes, MAX_DELIVERY_PACKAGE_BYTES).unwrap()
    };
    let reread = |package: &ChunkSource| {
        verifier::package::verify_bambu_package(
            package,
            &bundle.program,
            &bundle.bundle,
            &hash,
            &report,
            1,
            &cancel,
        )
    };
    reread(&rewrite("none", &|d| d)).unwrap();
    let replace = |from: &'static str, to: &'static str| {
        move |d: Vec<u8>| {
            String::from_utf8(d)
                .unwrap()
                .replacen(from, to, 1)
                .into_bytes()
        }
    };
    for (member, edit) in [
        (
            "Metadata/plate_1.gcode.md5",
            &(|_| b"00000000000000000000000000000000".to_vec()) as &dyn Fn(Vec<u8>) -> Vec<u8>,
        ),
        ("Metadata/plate_1.gcode", &replace("M73 L1\n", "M73 L1 \n")),
        (
            "Metadata/slice_info.config",
            &replace("value=\"N1\"", "value=\"N2S\""),
        ),
        (
            "Metadata/plate_1.json",
            &replace("textured_plate", "cool_plate"),
        ),
        (
            "Metadata/project_settings.config",
            &replace("A1 mini", "A1"),
        ),
        (
            "Metadata/model_settings.config",
            &replace("plate_1.gcode", "plate_2.gcode"),
        ),
        (
            "Metadata/slice_info.config",
            &replace("color=\"#1A73E8\"", "color=\"#FFFFFF\""),
        ),
        (
            "Metadata/plate_1.json",
            &replace("\"#1A73E8\"", "\"#FFFFFF\""),
        ),
        (
            "Metadata/project_settings.config",
            &replace("\"#1A73E8\"", "\"#FFFFFF\""),
        ),
        ("3D/3dmodel.model", &replace("v3=\"1\"", "v3=\"9\"")),
        ("3D/3dmodel.model", &replace("x=\"90\"", "x=\"900\"")),
    ] {
        assert!(reread(&rewrite(member, edit)).is_err(), "{member}");
    }
}

#[test]
fn bed_exclusion_keeps_parts_and_adhesion_out_and_the_verifier_checks_it_independently() {
    use spiling_contracts::hardware::builtin_catalog;
    let catalog = builtin_catalog().unwrap();
    let setup = catalog.find_setup("bambulab.p1s.04").unwrap();
    let corner = &setup.printer.bed_exclusions;
    assert_eq!(corner.len(), 1);
    assert_eq!(
        (
            corner[0].min_xy_mm,
            corner[0].max_xy_mm,
            corner[0].max_material_z_mm
        ),
        ([0.0, 0.0], [18.0, 28.0], 0.0)
    );
    let selection = crate::generic_selection(setup, "pla").unwrap();
    let hardware = std::sync::Arc::new(catalog.stock_capture(setup).unwrap());
    let requested = crate::create_default_intent(
        hardware,
        selection,
        crate::QualityPreset::Draft,
        crate::SupportChoice::Off,
    )
    .unwrap();
    let at = |x: f64, y: f64| {
        let mut pose = RigidPoseMm::IDENTITY;
        pose.translation_mm = [x, y, 0.0];
        Scene::new(BOX, &[pose])
    };
    // A part over the region refuses with the region named.
    let refused = at(5.0, 5.0).compile(&requested).unwrap_err();
    assert!(refused.message.contains("cutter-corner"), "{refused:?}");
    // Beside it the part compiles; skirt loops that would enter it are left
    // out and reported.
    let beside = at(19.0, 2.0).compile(&requested).unwrap();
    assert!(beside.plan.adhesion.skirt_loops_outside_envelope > 0);
    let cancel = AtomicBool::new(false);
    verifier::verify(&beside.program, &beside.plan, &requested, &cancel).unwrap();
    // The verifier decodes the same program against a region it would
    // violate and refuses on its own.
    let clear = at(60.0, 60.0).compile(&requested).unwrap();
    verifier::verify(&clear.program, &clear.plan, &requested, &cancel).unwrap();
    let mut stricter = requested.clone();
    let mut printer = stricter.printer.clone();
    printer.bed_exclusions.push(BedExclusion {
        id: "test-region".into(),
        min_xy_mm: [62.0, 62.0],
        max_xy_mm: [64.0, 64.0],
        max_material_z_mm: 3.0,
    });
    stricter.printer = printer;
    stricter.hardware = None;
    let error = verifier::verify(&clear.program, &clear.plan, &stricter, &cancel).unwrap_err();
    assert!(error.message.contains("bed exclusion"), "{error:?}");
    // Below the ceiling the same program is admitted.
    stricter.printer.bed_exclusions[1].max_material_z_mm = 9.0;
    verifier::verify(&clear.program, &clear.plan, &stricter, &cancel).unwrap();
}

#[test]
fn straight_sparse_patterns_connect_each_row_along_walls() {
    // Rectilinear (whose rows span the rows beneath as sparse-region
    // Bridges) and Grid roads join at the walls, and every road between
    // connectors stays one exact straight row. Cathedral rooms are closed
    // loops and need no connectors.
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    for policy in [SparseInfillPolicy::Fine, SparseInfillPolicy::Grid] {
        let mut requested = intent();
        requested.recipe.sparse_infill = policy;
        requested.recipe.infill_fraction = 0.15;
        let bundle = scene.compile(&requested).unwrap();
        assert!(bundle.verification.verified);
        let plan = &bundle.bundle.plan;
        let mut sparse_connected = 0;
        for layer in &plan.layers {
            for path in layer.paths.iter().filter(|p| !p.connectors.is_empty()) {
                if path.kind == DepositionKind::SparseFill
                    || speeds::is_sparse_region_bridge(layer, path.kind, path.owner)
                {
                    sparse_connected += 1;
                    for (first, last) in path.road_ranges() {
                        assert_eq!(last, first + 1, "{policy:?}: a road range is one row");
                    }
                }
            }
        }
        assert!(sparse_connected > 0, "{policy:?}: sparse rows connect");
        assert!(!actual_motion(&bundle).is_empty());
    }
}

#[test]
fn clipped_roads_connect_along_walls_and_replay_checks_every_connector() {
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    let intent = intent();
    let bundle = scene.compile(&intent).unwrap();
    let plan = &bundle.bundle.plan;
    let connected: Vec<&DepositionPath> = plan
        .layers
        .iter()
        .flat_map(|layer| &layer.paths)
        .filter(|p| !p.connectors.is_empty())
        .collect();
    assert!(
        connected
            .iter()
            .any(|p| matches!(p.owner, Some(DepositionOwner::MandatorySkin { .. }))),
        "skin rows connect"
    );
    for path in &connected {
        path.validate_connectors().unwrap();
        // Roads keep their exact rows: every road range is one straight row.
        if path.kind != DepositionKind::SparseFill
            || !matches!(intent.recipe.sparse_infill, SparseInfillPolicy::Gyroid)
        {
            for (first, last) in path.road_ranges() {
                assert_eq!(last, first + 1, "a road range is one row");
            }
        }
    }
    // Replay verifies the program independently (asserted inside).
    assert!(!actual_motion(&bundle).is_empty());
    // A connector moved off the wall band, or across a wall, is refused.
    let mut moved = bundle.clone();
    let (layer, path) = moved
        .bundle
        .plan
        .layers
        .iter()
        .enumerate()
        .find_map(|(l, layer)| {
            layer
                .paths
                .iter()
                .position(|p| !p.connectors.is_empty())
                .map(|p| (l, p))
        })
        .unwrap();
    let target = &mut moved.bundle.plan.layers[layer].paths[path];
    let run = target.connectors[0];
    let a = target.points_mm[run.first as usize];
    let b = target.points_mm[run.last as usize];
    // Bow the connector far inward through a new midpoint.
    let mid = [(a[0] + b[0]) * 0.5 + 3.0, (a[1] + b[1]) * 0.5 + 3.0, a[2]];
    let at = run.first as usize + 1;
    target.points_mm.insert(at, mid);
    target.connectors[0].last += 1;
    for later in &mut target.connectors[1..] {
        later.first += 1;
        later.last += 1;
    }
    assert!(target.validate_connectors().is_ok());
    let error = crate::verifier::connectors_for_tests(&moved.bundle.plan).unwrap_err();
    assert!(error.message.contains("connector"), "{}", error.message);
}

#[test]
fn bambu_ams_support_interface_compiles_verifies_packages_and_rejects_tampering() {
    use spiling_contracts::hardware::builtin_catalog;
    let catalog = builtin_catalog().unwrap();
    let cancel = AtomicBool::new(false);
    // Two-box cantilever: box 1 on bed [80..90, 80..100, 0..8], box 2 cantilevered
    // at [90..100, 80..100, 8..16], generating real Breakaway supports + SupportInterface.
    let scene = Scene::new(BOX, &[pose(80.0, 80.0, 0.0), pose(90.0, 80.0, 8.0)]);
    let cube = delivery::PackageObject {
        name: "cantilever".into(),
        vertices: vec![
            [80.0, 80.0, 0.0],
            [100.0, 80.0, 0.0],
            [80.0, 100.0, 0.0],
            [80.0, 80.0, 16.0],
        ],
        triangles: vec![[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]],
    };
    let objects = [cube];

    for (setup_id, series_staging) in [
        ("bambulab.a1.04", "G1 X267 F18000\nG1 X-48.2 F18000\n"),
        (
            "bambulab.p1s.04",
            "G1 X70 F21000\nG1 Y245 F18000\nG1 Y265 F3000\n",
        ),
    ] {
        let setup = catalog.find_setup(setup_id).unwrap();
        let mut pla = crate::generic_selection(setup, "pla").unwrap();
        pla.display_srgb = Some([0x1F, 0x4E, 0x79]);
        let mut petg = crate::generic_selection(setup, "petg").unwrap();
        petg.display_srgb = Some([0xFF, 0x66, 0x00]);
        let hardware = Arc::new(catalog.stock_capture(setup).unwrap());
        let base = crate::create_default_intent(
            hardware,
            pla,
            crate::QualityPreset::Draft,
            crate::SupportChoice::Automatic,
        )
        .unwrap();
        let intent = crate::configure_bambu_ams_support_interface(
            &base,
            petg,
            &[([80.0, 80.0], [100.0, 100.0])],
        )
        .unwrap();
        intent.validate().unwrap();

        let built = scene.compile(&intent).unwrap();
        let program = built.program_text().unwrap();
        assert!(
            program.contains("M620 M\nM620 S0A\nT0\nM621 S0A\n"),
            "{setup_id}"
        );
        assert!(program.contains("M620 S1A\n"), "{setup_id}");
        assert!(program.contains(series_staging), "{setup_id}");
        assert!(program.contains("; FLUSH_START\n"), "{setup_id}");
        assert!(program.contains("; FLUSH_END\n"), "{setup_id}");
        assert!(program.contains("M621 S1A\n"), "{setup_id}");
        assert!(program.contains("; WIPE_TOWER_START\n"), "{setup_id}");
        assert!(program.contains("; WIPE_TOWER_END\n"), "{setup_id}");
        assert!(
            program.contains("M620 S255\nT255\nM621 S255\n"),
            "{setup_id}"
        );
        assert!(program.contains("; filament: 1,2\n"), "{setup_id}");

        let bytes = encode(&built);
        let hash = SourceHash::from_bytes(&bytes);
        let report = inspect_bundle(&built, &hash, VerificationOutput::ReportOnly, &cancel)
            .unwrap()
            .report;
        assert!(report.verified);
        let ams_rep = report.ams.as_ref().expect("AMS verification report");
        assert!(
            ams_rep.change_count >= 2,
            "{setup_id}: expected >= 2 switches, got {}",
            ams_rep.change_count
        );
        assert_eq!(ams_rep.sequence.first(), Some(&0));
        assert!(ams_rep.slots[0].used_for_object);
        assert!(ams_rep.slots[1].used_for_support);
        assert!(ams_rep.slots[1].support_filament_length_mm > 0.0);
        assert!(ams_rep.slots[1].flush_filament_length_mm > 0.0);
        assert!(ams_rep.total_flush_filament_length_mm > 0.0);
        assert!(ams_rep.tower_layers > 0);
        assert!(ams_rep.total_tower_filament_length_mm > 0.0);

        // Delivery package writes 14 deterministic members and passes independent re-read.
        let pkg = delivery_package(&built, &hash, &report, &objects, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(pkg.info.members.len(), 14, "{setup_id}");
        assert!(
            pkg.info
                .members
                .contains(&"Metadata/filament_sequence.json".to_string())
        );
        let pkg2 = delivery_package(&built, &hash, &report, &objects, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(pkg.bytes, pkg2.bytes, "{setup_id}: deterministic 3MF bytes");
        {
            let mut archive =
                zip::ZipArchive::new(std::io::Cursor::new(pkg.bytes.to_vec().unwrap())).unwrap();
            let mut slice_xml = String::new();
            std::io::Read::read_to_string(
                &mut archive.by_name("Metadata/slice_info.config").unwrap(),
                &mut slice_xml,
            )
            .unwrap();
            assert!(
                slice_xml.contains(r#"tray_info_idx="GFL99" type="PLA""#),
                "{setup_id}: {slice_xml}"
            );
            assert!(
                slice_xml.contains(r#"tray_info_idx="GFG99" type="PETG""#),
                "{setup_id}: {slice_xml}"
            );
            assert!(
                !slice_xml.contains(r#"used_g="0.00""#),
                "{setup_id}: expected positive gram weights: {slice_xml}"
            );
        }

        // Independent program tamper rejections.
        if setup_id == "bambulab.a1.04" {
            for (label, tampered) in [
                (
                    "shortened flush",
                    program.replacen("G1 E50.000000 ", "G1 E1.000000 ", 1),
                ),
                ("missing M621", program.replacen("M621 S1A\n", "", 1)),
                (
                    "wrong switch slot",
                    program.replacen("M620 S1A\n", "M620 S0A\n", 1),
                ),
                ("missing end unload", program.replacen("M620 S255\n", "", 1)),
                ("empty wipe tower", {
                    let start = program.find("; WIPE_TOWER_START\n").unwrap();
                    let end = program[start..].find("; WIPE_TOWER_END\n").unwrap() + start;
                    format!(
                        "{}; WIPE_TOWER_START\nG92 E0\n{}",
                        &program[..start],
                        &program[end..]
                    )
                }),
            ] {
                assert_ne!(tampered, program, "{label}");
                assert!(
                    verify_bundle(&with_program(&built, &tampered), &cancel).is_err(),
                    "tampered AMS program ({label}) must be rejected"
                );
            }

            // Independent 3MF package tamper rejections.
            let original = pkg.bytes.to_vec().unwrap();
            let rewrite = |name: &str, drop_member: bool, edit: &dyn Fn(Vec<u8>) -> Vec<u8>| {
                let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&original)).unwrap();
                let mut out = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
                for i in 0..archive.len() {
                    let mut file = archive.by_index(i).unwrap();
                    let member = file.name().to_string();
                    if drop_member && member == name {
                        continue;
                    }
                    let mut data = Vec::new();
                    std::io::Read::read_to_end(&mut file, &mut data).unwrap();
                    if member == name {
                        data = edit(data);
                    }
                    out.start_file(member, zip::write::SimpleFileOptions::default())
                        .unwrap();
                    std::io::Write::write_all(&mut out, &data).unwrap();
                }
                let raw = out.finish().unwrap().into_inner();
                ChunkSource::from_slice(&raw, MAX_DELIVERY_PACKAGE_BYTES).unwrap()
            };
            let replace = |from: &'static str, to: &'static str| {
                move |d: Vec<u8>| {
                    String::from_utf8(d)
                        .unwrap()
                        .replacen(from, to, 1)
                        .into_bytes()
                }
            };
            for (label, member, drop_member, edit) in [
                (
                    "missing filament_sequence.json",
                    "Metadata/filament_sequence.json",
                    true,
                    &(|d| d) as &dyn Fn(Vec<u8>) -> Vec<u8>,
                ),
                (
                    "mutated filament_sequence",
                    "Metadata/filament_sequence.json",
                    false,
                    &replace("[1,2", "[1,1"),
                ),
                (
                    "mutated slot2 colour",
                    "Metadata/slice_info.config",
                    false,
                    &replace("color=\"#FF6600\"", "color=\"#000000\""),
                ),
                (
                    "mutated multi-material flag",
                    "Metadata/project_settings.config",
                    false,
                    &replace(
                        "\"single_extruder_multi_material\": \"1\"",
                        "\"single_extruder_multi_material\": \"0\"",
                    ),
                ),
                (
                    "mutated wipe_tower bbox",
                    "Metadata/plate_1.json",
                    false,
                    &replace("\"wipe_tower\"", "\"other_tower\""),
                ),
            ] {
                let mutated = rewrite(member, drop_member, edit);
                assert!(
                    verifier::package::verify_bambu_package(
                        &mutated,
                        &built.program,
                        &built.bundle,
                        &hash,
                        &report,
                        1,
                        &cancel,
                    )
                    .is_err(),
                    "tampered AMS package ({label}) must be rejected"
                );
            }

            // Prime tower overlapping part geometry is refused before emitting.
            let mut colliding = intent.clone();
            if let JobWorkflow::CompleteMarlin { job } = &mut colliding.printer.workflow
                && let Some(DeliveryPackage::BambuGcode3mf { ams: Some(ams), .. }) =
                    &mut job.delivery
            {
                ams.prime_tower.as_mut().unwrap().origin_xy_mm = [75.0, 75.0];
            }
            colliding.hardware = None;
            assert!(scene.compile(&colliding).is_err());
        }
    }
}

#[test]
fn independent_verifier_rejects_tampered_m204_ironing_scarf_and_cosmetic_seam() {
    use spiling_contracts::manufacturing::{
        FaceRuleKind, IroningPolicy, RoleAccelerations, ScarfSeamPolicy, SemanticFaceRule,
    };
    let cancel = AtomicBool::new(false);
    let scene = Scene::new(BOX, &[pose(20.0, 20.0, 0.0)]);
    let native = scene.definitions.values().next().unwrap().native().unwrap();
    let occ_id = scene.occurrences[0].occurrence_id;
    let side_face = native
        .faces()
        .iter()
        .find(|face| {
            native
                .vertical_wall_face(&face.face_id)
                .is_ok_and(|f| f.outward_normal[1] < -0.5)
        })
        .unwrap()
        .face_id
        .clone();

    // 1. Role accelerations (M204) + Nozzle ironing + CosmeticNoSeam:
    // verify clean pass, then tamper M204 and ironing extrusion and confirm rejection.
    let mut req = intent();
    req.recipe.layer_height_mm = 0.4;
    req.recipe.infill_fraction = 0.25;
    let mut accel = RoleAccelerations::derive(PrintPriority::Balanced, false, 6000.0);
    accel.outer_wall_mm_s2 = 2000.0;
    req.recipe.role_accelerations = Some(accel);
    req.recipe.top_surface.ironing = Some(IroningPolicy::default());
    req.recipe.face_rules.push(SemanticFaceRule {
        occurrence_id: occ_id,
        face_id: side_face,
        kind: FaceRuleKind::CosmeticNoSeam,
    });
    let built = scene.compile(&req).unwrap();
    assert!(built.verification.verified);
    let text = built.program_text().unwrap();

    // 1a. Tamper an emitted M204 acceleration command.
    assert!(
        text.contains("M204 S2000"),
        "expected M204 S2000 in program"
    );
    let bad_accel = text.replacen("M204 S2000", "M204 S9999", 1);
    assert!(
        verifier::verify(&chunks(&bad_accel), &built.plan, &req, &cancel).is_err(),
        "verifier must reject tampered M204 role acceleration"
    );

    // 1b. Delete an ironing micro-flow pass line from the top layer.
    let lines: Vec<&str> = text.lines().collect();
    let ironing_idx = lines
        .iter()
        .enumerate()
        .rev()
        .find(|(_, line)| line.starts_with("G1 ") && line.contains(" E"))
        .map(|(idx, _)| idx)
        .expect("top ironing extrusion line");
    let missing_ironing: String = lines
        .iter()
        .enumerate()
        .filter(|(idx, _)| *idx != ironing_idx)
        .map(|(_, l)| format!("{l}\n"))
        .collect();
    assert!(
        verifier::verify(&chunks(&missing_ironing), &built.plan, &req, &cancel).is_err(),
        "verifier must reject dropped top-surface ironing pass"
    );

    // 1c. Shift an outer-wall seam start to another vertex inside the plan while
    // keeping the emitted bytes unchanged — verifier must catch the seam mismatch.
    let mut bad_plan = built.plan.clone();
    let wall = bad_plan.layers[2]
        .paths
        .iter_mut()
        .find(|p| p.kind == DepositionKind::Perimeter && p.points_mm.len() >= 5)
        .expect("closed outer wall");
    wall.points_mm.pop();
    wall.points_mm.rotate_left(1);
    let first = wall.points_mm[0];
    wall.points_mm.push(first);
    assert!(
        verifier::verify(&built.program, &bad_plan, &req, &cancel).is_err(),
        "verifier must reject outer-wall seam shifted from CosmeticNoSeam expected start"
    );

    // 2. ScarfSeamPolicy::SmoothContours: tampering scarf ramp Z/E must be rejected.
    let mut scarf_req = intent();
    scarf_req.recipe.layer_height_mm = 0.4;
    scarf_req.recipe.scarf_seam = ScarfSeamPolicy::SmoothContours {
        length_mm: 6.0,
        start_height_fraction: 0.1,
    };
    let scarf_built = scene.compile(&scarf_req).unwrap();
    assert!(scarf_built.verification.verified);
    let scarf_text = scarf_built.program_text().unwrap();
    let bad_scarf = scarf_text
        .lines()
        .map(|line| {
            if line.starts_with("G1 ") && line.contains(" Z") && line.contains(" E") {
                line.replacen(" E", " E9", 1)
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert_ne!(bad_scarf, scarf_text);
    assert!(
        verifier::verify(&chunks(&bad_scarf), &scarf_built.plan, &scarf_req, &cancel).is_err(),
        "verifier must reject corrupted scarf-seam ramp extrusion volume"
    );
}
