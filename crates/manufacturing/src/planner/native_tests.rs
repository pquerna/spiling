// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
use super::*;
use crate::{ChunkSource, CompilerInput, ManufacturingResult, compile, decode_bundle};
use geo::{BooleanOps, polygon};
use spiling_contracts::geometry::{AabbMm, DefinitionId, OccurrenceId, OccurrenceRecord, PlaneMm};
use spiling_contracts::project::{ProjectId, ProjectRevision, StoredDefinition};
use std::collections::BTreeMap;

mod direct_bed;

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

struct NativeScene {
    project: ProjectId,
    definitions: BTreeMap<DefinitionId, Arc<spiling_geometry::source::SourceDefinition>>,
    stored: Vec<StoredDefinition>,
    occurrences: Vec<OccurrenceRecord>,
    surface_overlays: spiling_contracts::surface::SurfaceOverlays,
    process_document: spiling_contracts::process::ProcessDocument,
    surface_images:
        BTreeMap<spiling_contracts::geometry::SourceHash, Arc<spiling_surface_fields::HeightImage>>,
}
fn cached_native_step(bytes: &[u8]) -> Arc<spiling_geometry::source::SourceDefinition> {
    use spiling_contracts::geometry::SourceHash;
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

impl NativeScene {
    fn new(bytes: &[u8], poses: &[RigidPoseMm]) -> Self {
        let native = cached_native_step(bytes);
        let id = native.id().clone();
        Self {
            project: ProjectId::default(),
            surface_overlays: spiling_contracts::surface::SurfaceOverlays::empty(),
            process_document: spiling_contracts::process::ProcessDocument::empty(),
            surface_images: BTreeMap::new(),
            stored: vec![StoredDefinition {
                definition_id: id.clone(),
                provenance: native.provenance().clone(),
            }],
            definitions: BTreeMap::from([(id.clone(), native)]),
            occurrences: poses
                .iter()
                .enumerate()
                .map(|(i, pose)| OccurrenceRecord {
                    occurrence_id: OccurrenceId::new(i as u32 + 1).unwrap(),
                    definition_id: id.clone(),
                    pose: *pose,
                })
                .collect(),
        }
    }
    fn add(&mut self, bytes: &[u8], poses: &[RigidPoseMm]) {
        let native = cached_native_step(bytes);
        let id = native.id().clone();
        if !self.definitions.contains_key(&id) {
            self.stored.push(StoredDefinition {
                definition_id: id.clone(),
                provenance: native.provenance().clone(),
            });
            self.definitions.insert(id.clone(), native);
        }
        for pose in poses {
            self.occurrences.push(OccurrenceRecord {
                occurrence_id: OccurrenceId::new(self.occurrences.len() as u32 + 1).unwrap(),
                definition_id: id.clone(),
                pose: *pose,
            });
        }
    }
    fn input<'a>(&'a self, intent: &'a ManufacturingIntent) -> CompilerInput<'a> {
        CompilerInput {
            project_id: &self.project,
            revision: ProjectRevision(19),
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
// Provenance is canonical by immutable definition identity, independently of
// import order. Compare every captured source field and reject missing/duplicate
// records without turning a source hash's incidental sort order into the oracle.
fn assert_definition_provenance(actual: &[StoredDefinition], expected: &[StoredDefinition]) {
    assert_eq!(actual.len(), expected.len());
    assert!(
        actual
            .windows(2)
            .all(|pair| pair[0].definition_id < pair[1].definition_id)
    );
    let keyed = |values: &[StoredDefinition]| {
        values
            .iter()
            .map(|record| (record.definition_id.clone(), record.provenance.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(keyed(actual), keyed(expected));
}

fn intent(supports: bool) -> ManufacturingIntent {
    let mut recipe = super::tests::recipe(1.0);
    recipe.top_skin_thickness_mm = 0.8;
    recipe.bottom_skin_thickness_mm = 0.8;
    recipe.supports = if supports {
        SupportPolicy::Breakaway {
            density: 0.3,
            xy_clearance_mm: 0.2,
            z_gap_mm: 0.2,
            interface_thickness_mm: 0.8,
            build_plate_only: false,
            overhang_threshold_deg: 45.0,
        }
    } else {
        SupportPolicy::Disabled
    };
    ManufacturingIntent {
        hardware: None,
        material_profile: None,
        recipe,
        printer: PrinterSpecification {
            schema_version: MANUFACTURING_SCHEMA_VERSION,
            id: "native-operator-software-only".into(),
            revision: "3".into(),
            name: "Unqualified native operator regression".into(),
            coordinate_frame: PrinterCoordinateFrame::RightHandedMillimetres,
            build_envelope: AabbMm::new([-30.0, -30.0, 0.0], [100.0, 100.0, 100.0]).unwrap(),
            components: vec![],
            capabilities: PrinterCapabilities {
                motion_space: MotionSpace::CartesianXyz,
                extruders: 1,
                output_dialect: OutputDialect::CartesianAbsoluteGcodeV1,
                generated_supports: supports,
                arc_moves: false,
            },
            workflow: JobWorkflow::DiagnosticBodyOnly,
            nozzle_diameter_mm: 0.4,
            motion_resolution: spiling_contracts::manufacturing::MotionResolution {
                xy_mm: 0.0125,
                z_mm: 0.0025,
            },
            deposition_limits: DepositionLimits {
                min_bead_width_mm: 0.01,
                max_bead_width_mm: 2.0,
                min_bead_height_mm: 0.0025,
                max_bead_height_mm: 0.6,
            },
            max_print_feed_mm_s: 200.0,
            max_travel_feed_mm_s: 200.0,
            max_volumetric_flow_mm3_s: 100.0,
            bed_exclusions: vec![],
        },
    }
}
fn generated(name: &str) -> Vec<u8> {
    std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../fixtures/manufacturing/native/{name}.step")),
    )
    .expect("frozen native operator source must be present in fixtures/manufacturing/native")
}
const BOX: &[u8] = include_bytes!("../../../../fixtures/geometry/box-mm.step");
const HOLE: &[u8] = include_bytes!("../../../../fixtures/geometry/through-hole.step");

#[test]
fn resident_preparation_reuse_preserves_plan_program_and_fresh_replay() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(HOLE, &[RigidPoseMm::IDENTITY]);
    let intent = intent(false);
    let cold = compile(scene.input(&intent), &cancel).unwrap();
    let source = scene.definitions.values().next().unwrap();
    let (first, outcome) = source
        .prepare_with_budget(Default::default(), 0, &cancel)
        .unwrap();
    assert_eq!(outcome, spiling_geometry::tolerant::PreparationOutcome::Hit);
    let warm = compile(scene.input(&intent), &cancel).unwrap();
    let (again, outcome) = source
        .prepare_with_budget(Default::default(), 0, &cancel)
        .unwrap();
    assert_eq!(outcome, spiling_geometry::tolerant::PreparationOutcome::Hit);
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(cold.plan, warm.plan);
    assert_eq!(
        cold.program.to_vec().unwrap(),
        warm.program.to_vec().unwrap()
    );
    let reloaded = reload(&encode(&warm), &warm.program);
    assert!(crate::verify_bundle(&reloaded, &cancel).unwrap().verified);
}

#[test]
fn stepped_wall_cache_retention_preserves_schedule_program_and_fresh_replay() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(
        include_bytes!("../../../../fixtures/manufacturing/native/source-sphere-belt.step"),
        &[translated(0., 0., 3.)],
    );
    let intent = intent(true);
    let retained = compile(scene.input(&intent), &cancel).unwrap();
    let uncached = slopes::without_cache(|| compile(scene.input(&intent), &cancel)).unwrap();
    assert_eq!(retained.plan, uncached.plan);
    assert_eq!(
        retained.program.to_vec().unwrap(),
        uncached.program.to_vec().unwrap()
    );
    let returned = reload(&encode(&uncached), &uncached.program);
    assert!(crate::verify_bundle(&returned, &cancel).unwrap().verified);
}

#[test]
fn compiled_inspection_binds_exact_bundle_and_program() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(
        include_bytes!("../../../../fixtures/manufacturing/native/source-nurbs-box.step"),
        &[RigidPoseMm::IDENTITY],
    );
    let intent = intent(false);
    let compiled = crate::compile_artifact(scene.input(&intent), u32::MAX, true, &cancel).unwrap();
    let bundle_bytes = compiled.bundle.to_vec().unwrap();
    let reopened = reload(&bundle_bytes, &compiled.program);
    let fresh = crate::inspect_bundle(
        &reopened,
        &compiled.record.hash,
        VerificationOutput::ReportAndMotion,
        &cancel,
    )
    .unwrap();
    let captured = compiled.inspection.unwrap().inspection;
    assert_eq!(captured.report, fresh.report);
    assert_eq!(captured.provenance, fresh.provenance);
    let captured_replay = captured.replay.unwrap();
    let fresh_replay = fresh.replay.unwrap();
    assert_eq!(captured_replay.info, fresh_replay.info);
    assert_eq!(captured_replay.bytes.digest(), fresh_replay.bytes.digest());

    let (reused, occurrences) = compiled
        .receipt
        .inspect_report(&compiled.bundle, &compiled.program, &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(reused.report, fresh.report);
    assert_eq!(reused.provenance, fresh.provenance);
    assert_eq!(occurrences, scene.occurrences);
    assert!(reused.replay.is_none());

    let mut changed_bundle = bundle_bytes;
    changed_bundle.push(b' ');
    let changed_bundle = ChunkSource::from_slice(&changed_bundle, u64::MAX).unwrap();
    assert!(
        compiled
            .receipt
            .inspect_report(&changed_bundle, &compiled.program, &cancel)
            .unwrap()
            .is_none()
    );
    let changed_program = chunks("G21\n");
    assert!(
        compiled
            .receipt
            .inspect_report(&compiled.bundle, &changed_program, &cancel)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        compiled
            .receipt
            .inspect_report(&compiled.bundle, &compiled.program, &AtomicBool::new(true))
            .err()
            .unwrap()
            .code,
        ManufacturingErrorCode::Cancelled,
    );
}

fn translated(x: f64, y: f64, z: f64) -> RigidPoseMm {
    RigidPoseMm {
        translation_mm: [x, y, z],
        ..RigidPoseMm::IDENTITY
    }
}

fn original_section_polygons(scene: &NativeScene, z: f64) -> MultiPolygon<f64> {
    assert_eq!(scene.definitions.len(), 1);
    assert_eq!(scene.occurrences[0].pose, RigidPoseMm::IDENTITY);
    let cancel = AtomicBool::new(false);
    let model = scene
        .definitions
        .values()
        .next()
        .unwrap()
        .prepare(
            spiling_geometry::tolerant::TolerantPolicy::default(),
            &cancel,
        )
        .unwrap();
    let mut polygons = super::tolerant::polygons(&model.section(z).unwrap());
    region::canonicalize(&mut polygons);
    polygons
}

/// The planner's own source M for one placed occurrence at `z`.
fn tolerant_material(
    admitted: &preflight::Admission,
    occurrence: OccurrenceId,
    z: f64,
) -> MultiPolygon<f64> {
    let mut material = super::tolerant::section_at(&admitted.models[&occurrence], z).unwrap();
    region::canonicalize(&mut material);
    material
}

fn visit_fresh_replayed_object_segments(
    bundle: &ManufacturingResult,
    mut visit: impl FnMut([f64; 3], [f64; 3]),
) {
    let encoded = encode(bundle);
    let reopened = reload(&encoded, &bundle.program);
    let hash = spiling_contracts::geometry::SourceHash::from_bytes(&encoded);
    let inspection = crate::inspect_bundle(
        &reopened,
        &hash,
        VerificationOutput::ReportAndMotion,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(inspection.report.verified && inspection.report.deposition_segments > 0);
    let replay = inspection.replay.unwrap();
    let replay_bytes = replay.bytes.to_vec().unwrap();
    let mut previous: Option<([f64; 3], f64)> = None;
    let mut object_segments = 0;
    for record in replay_bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
    {
        let rec = ReplayRecord::decode(record);
        let end = rec.position_mm();
        let extrusion = rec.e_mm();
        if matches!(rec.kind, 1..=5 | 8) {
            let (start, prior_e) = previous.expect("deposition has a preceding emitted endpoint");
            assert!(
                extrusion > prior_e,
                "serialized object extrusion must remain positive"
            );
            visit(start, end);
            object_segments += 1;
        }
        previous = Some((end, extrusion));
    }
    assert!(object_segments > 0);
}

// These fixtures have one actual contact height. Read the declared program
// representation, not an assumed nominal/native floor or an exact stop value.
fn actual_fixture_contact_gap(bundle: &ManufacturingBundle, source_floor: f64) -> f64 {
    let xyz6 = |z: f64| format!("{z:.3}").parse::<f64>().unwrap();
    let first_object = bundle
        .plan
        .layers
        .iter()
        .find(|layer| {
            layer.section_z_mm > source_floor && layer.paths.iter().any(|path| path.kind.is_model())
        })
        .unwrap();
    let object_bottom = first_object
        .paths
        .iter()
        .filter(|path| path.kind.is_model())
        .flat_map(|path| &path.points_mm)
        .map(|point| xyz6(point[2]) - first_object.height_mm)
        .fold(f64::INFINITY, f64::min);
    let support_top = bundle
        .plan
        .layers
        .iter()
        .filter(|layer| layer.z_mm < source_floor)
        .flat_map(|layer| &layer.paths)
        .filter(|path| path.kind == DepositionKind::SupportInterface)
        .flat_map(|path| &path.points_mm)
        .map(|point| xyz6(point[2]))
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(object_bottom.is_finite() && support_top.is_finite());
    object_bottom - support_top
}

/// The single ordinary lane (ADR012) binds every scheduled layer to tolerant
/// source evidence and records no exact-lane height analyses, slab captures or
/// native feature classifications.
fn assert_single_lane_coverage(bundle: &ManufacturingBundle) {
    let coverage = &bundle.plan.native_geometry;
    assert_eq!(coverage.evidence, PreflightEvidence::Tolerant);
    assert_eq!(
        coverage.certified_layer_count,
        bundle.plan.layers.len() as u32
    );
    assert_eq!(coverage.height_analysis_count, 0);
    assert_eq!(coverage.slab_count, 0);
    let features = &coverage.source_feature_coverage;
    assert_eq!(features.disjoint_source_layer_count, 0);
    assert_eq!(features.invariant_source_union_layer_count, 0);
    assert_eq!(features.native_interface_complex_layer_count, 0);
    assert_eq!(features.owned_critical_slab_count, 0);
    assert_eq!(
        coverage.achieved_shape_error_mm,
        spiling_geometry::tolerant::TolerantPolicy::default()
            .profile_mm
            .min(coverage.requested_shape_error_mm)
    );
}

#[test]
fn supported_box_schedules_no_support_stops_under_its_top() {
    // A box's top face ends material facing up: nothing above it needs
    // support, so supports-on scheduling adds no stop beneath it and the
    // layers stay on the requested 0.2 mm grid.
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(BOX, &[translated(100.0, 105.0, 0.0)]);
    let mut intent = intent(true);
    intent.printer.build_envelope = AabbMm::new([0.0, 0.0, 0.0], [220.0, 220.0, 100.0]).unwrap();
    intent.recipe.layer_height_mm = 0.2;
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    let layers = &bundle.plan.layers;
    assert_eq!(layers.len(), 40);
    for layer in layers {
        assert!(
            (layer.height_mm - 0.2).abs() < 1e-6,
            "{} at {}",
            layer.height_mm,
            layer.z_mm
        );
    }
    assert_eq!(bundle.verification.support_deposition_segments, 0);
}

#[test]
fn original_box_binds_every_layer_to_single_lane_evidence_without_native_captures() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(BOX, &[translated(100.0, 105.0, 0.0)]);
    let mut intent = intent(true);
    intent.printer.build_envelope = AabbMm::new([0.0, 0.0, 0.0], [220.0, 220.0, 100.0]).unwrap();
    intent.recipe.layer_height_mm = 0.2;
    intent.recipe.infill_fraction = 0.25;
    let metadata = preflight(&scene.input(&intent), &cancel).unwrap();
    assert_eq!(metadata.disposition, PreflightDisposition::Admitted);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    let coverage = &bundle.plan.native_geometry;
    assert_eq!(coverage.requested_shape_error_mm, PROFILE_TOLERANCE_MM);
    assert_single_lane_coverage(&bundle);
    assert!((0.0..=PROFILE_TOLERANCE_MM).contains(&coverage.achieved_shape_error_mm));
    let layers = &bundle.plan.layers;
    assert_eq!(layers[0].lower_z_mm, 0.0);
    assert!((layers.last().unwrap().z_mm - 8.0).abs() < 1e-6);
    for (index, layer) in layers.iter().enumerate() {
        assert!(0.0 < layer.height_mm && layer.height_mm <= 0.2 + 1e-9);
        if index > 0 {
            assert_eq!(layer.lower_z_mm, layers[index - 1].z_mm);
        }
    }
    assert_eq!(bundle.summary().native_geometry, *coverage);
    assert_eq!(bundle.provenance.occurrences, scene.occurrences);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .all(|layer| { (layer.region_coverage.source_section_area_mm2 - 200.0).abs() < 1e-6 })
    );
    let reopened = reload(&encode(&bundle), &bundle.program);
    assert_eq!(reopened.plan.native_geometry, *coverage);
    assert!(crate::verify_bundle(&reopened, &cancel).unwrap().verified);
}

#[test]
fn disjoint_mixed_height_sources_bind_actual_birth_and_terminal_contributors() {
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    scene.add(FULL_CYLINDER, &[translated(50.0, 0.0, 4.0)]);
    let intent = intent(true);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    assert!((bundle.plan.layers.last().unwrap().z_mm - 12.0).abs() < 1e-6);
    assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
    assert_eq!(bundle.provenance.occurrences, scene.occurrences);
    for layer in &bundle.plan.layers {
        let box_area = if layer.section_z_mm < 8.0 { 200.0 } else { 0.0 };
        let cylinder_area = if layer.section_z_mm > 4.0 {
            25.0 * std::f64::consts::PI
        } else {
            0.0
        };
        assert!(
            (layer.region_coverage.source_section_area_mm2 - box_area - cylinder_area).abs() < 0.2
        );
    }
    // The cylinder's birth and the box's terminal face are actual layer
    // boundaries of the one schedule.
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| (layer.lower_z_mm - 4.0).abs() < 1e-6)
    );
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| (layer.z_mm - 8.0).abs() < 1e-6)
    );
    assert_single_lane_coverage(&bundle);
    let reopened = reload(&encode(&bundle), &bundle.program);
    assert!(crate::verify_bundle(&reopened, &cancel).unwrap().verified);
}

#[test]
fn native_birth_within_height_tolerance_of_the_bed_is_bed_contact() {
    // ADR012: a half-micrometre gap is below the 1 um feature-height
    // tolerance, so the part sits on the bed and is sliced within tolerance.
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(BOX, &[translated(0.0, 0.0, LAYER_QUANTIZATION_MM * 0.5)]);
    let intent = intent(false);
    let report = preflight(&scene.input(&intent), &cancel).unwrap();
    assert_eq!(report.disposition, PreflightDisposition::Admitted);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    assert_eq!(
        bundle.plan.native_geometry.evidence,
        PreflightEvidence::Tolerant
    );
    assert_eq!(bundle.plan.layers[0].lower_z_mm, 0.0);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .all(|layer| layer.region_coverage.unsupported_overhang_mm == 0.0)
    );
    assert!(bundle.verification.verified);
}

#[test]
fn native_nonintegral_top_and_non_grid_shelf_preserve_every_event() {
    for name in ["nonintegral-top", "non-grid-shelf"] {
        let scene = NativeScene::new(&generated(name), &[RigidPoseMm::IDENTITY]);
        let intent = intent(false);
        let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
        assert!(bundle.verification.verified);
        assert!((bundle.plan.layers.last().unwrap().z_mm - 7.85).abs() < 1e-9);
        assert!(
            bundle
                .plan
                .layers
                .iter()
                .all(|layer| layer.height_mm > 0.0
                    && layer.height_mm <= intent.recipe.layer_height_mm)
        );
        if name == "non-grid-shelf" {
            assert!(
                bundle
                    .plan
                    .layers
                    .iter()
                    .any(|layer| (layer.z_mm - 3.15).abs() < 1e-9)
            );
            let before = bundle
                .plan
                .layers
                .iter()
                .find(|layer| (layer.z_mm - 3.15).abs() < 1e-9)
                .unwrap();
            let after = bundle
                .plan
                .layers
                .iter()
                .find(|layer| layer.z_mm > 3.15 + 1e-9)
                .unwrap();
            assert!((before.region_coverage.section_area_mm2 - 200.0).abs() < 1e-6);
            assert!((after.region_coverage.section_area_mm2 - 120.0).abs() < 1e-6);
            assert!(after.height_mm > 0.0 && after.height_mm <= intent.recipe.layer_height_mm);
        }
        assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
    }
}

#[test]
fn off_grid_native_tunnel_split_merge_and_near_tangency_preserve_replayed_material() {
    use spiling_geometry::tolerant::{TolerantModel, TolerantPolicy};

    let cancel = AtomicBool::new(false);
    let baseline = NativeScene::new(&generated("nonintegral-top"), &[RigidPoseMm::IDENTITY]);
    let changed = NativeScene::new(
        &generated("off-grid-circular-tunnel"),
        &[RigidPoseMm::IDENTITY],
    );
    let policy = TolerantPolicy::default();
    let baseline_model = TolerantModel::build(
        baseline
            .definitions
            .values()
            .next()
            .unwrap()
            .native()
            .unwrap(),
        policy,
        &cancel,
    )
    .unwrap();
    let changed_model = TolerantModel::build(
        changed
            .definitions
            .values()
            .next()
            .unwrap()
            .native()
            .unwrap(),
        policy,
        &cancel,
    )
    .unwrap();
    assert_eq!(baseline_model.failed_faces, 0);
    assert_eq!(changed_model.failed_faces, 0);
    let product_section = |model: &TolerantModel, height_mm: f64| {
        let section = model.section(height_mm).unwrap();
        assert_eq!(section.dropped_slivers, 0, "Z {height_mm}");
        assert!(section.max_gap_mm <= policy.join_mm, "Z {height_mm}");
        MultiPolygon(
            section
                .loops
                .iter()
                .map(|ring| {
                    assert!(
                        ring.area > 0.0,
                        "the tunnel opens through Y at Z {height_mm}"
                    );
                    let points = ring
                        .points
                        .iter()
                        .map(|point| (point[0], point[1]))
                        .collect::<Vec<_>>();
                    geo::Polygon::new(geo::LineString::from(points), Vec::new())
                })
                .collect(),
        )
    };
    let area_bound = |gap: f64, error: f64| {
        let (perimeter, components) = if gap > 0.0 {
            (80.0 - 2.0 * gap, 2.0)
        } else {
            (60.0, 1.0)
        };
        perimeter * error + components * std::f64::consts::PI * error * error
    };
    // Both native sources have exactly the same ordinary selected sections.
    // The changed original has a through-Y cylindrical void between them:
    // gap(z) = 2*sqrt(0.24^2 - (z-1.37)^2), with real split/merge at
    // 1.13/1.61. This is neither a component birth nor a static overlapping union.
    for z in [1.0, 2.0] {
        let a = product_section(&baseline_model, z);
        let b = product_section(&changed_model, z);
        assert_eq!(a.0.len(), 1);
        assert_eq!(b.0.len(), 1);
        assert!((a.unsigned_area() - 200.0).abs() <= area_bound(0.0, policy.profile_mm));
        assert!((b.unsigned_area() - 200.0).abs() <= area_bound(0.0, policy.profile_mm));
        assert!(a.xor(&b).unsigned_area() <= 2.0 * area_bound(0.0, policy.profile_mm));
    }
    let middle = product_section(&changed_model, 1.37);
    assert_eq!(middle.0.len(), 2);
    assert!((middle.unsigned_area() - 195.2).abs() <= area_bound(0.48, policy.profile_mm));
    // Approach each smooth cylindrical tangency from the split side. The
    // smallest true gap is below the manufacturing shape-error budget, but
    // that budget never licenses epsilon-merging the two native components.
    for event in [1.13, 1.61] {
        for delta in [0.06, 0.012, 0.003] {
            let z = if event < 1.37 {
                event + delta
            } else {
                event - delta
            };
            let section = product_section(&changed_model, z);
            let gap = 2.0 * (0.24f64.powi(2) - (z - 1.37).powi(2)).sqrt();
            assert!(gap > 2.0 * policy.profile_mm);
            assert_eq!(section.0.len(), 2, "event {event}, distance {delta}");
            assert!(
                (section.unsigned_area() - (200.0 - 10.0 * gap)).abs()
                    <= area_bound(gap, policy.profile_mm),
                "event {event}, distance {delta}: analytic material exceeds the profile boundary tube"
            );
            let mut bounds = section
                .0
                .iter()
                .map(|polygon| geo::BoundingRect::bounding_rect(polygon).unwrap())
                .collect::<Vec<_>>();
            bounds.sort_by(|left, right| left.min().x.total_cmp(&right.min().x));
            assert!(
                bounds[1].min().x - bounds[0].max().x > 2.0 * policy.profile_mm,
                "event {event}, distance {delta}: the resolvable native gap must remain open"
            );
        }
        let outside = if event < 1.37 {
            event - 0.003
        } else {
            event + 0.003
        };
        assert_eq!(product_section(&changed_model, outside).0.len(), 1);
        let failure = spiling_geometry::section(
            changed
                .definitions
                .values()
                .next()
                .unwrap()
                .native()
                .unwrap(),
            PlaneMm {
                origin_mm: [0.0, 0.0, event],
                normal: [0.0, 0.0, 1.0],
            },
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(
            failure.code,
            GeometryErrorCode::DegenerateSection | GeometryErrorCode::AnalysisIndeterminate
        ));
    }

    let intent = intent(false);
    let unchanged = compile(baseline.input(&intent), &cancel).unwrap();
    let bundle = compile(changed.input(&intent), &cancel).unwrap();
    assert_eq!(unchanged.provenance.definitions, baseline.stored);
    assert_eq!(bundle.provenance.definitions, changed.stored);
    for result in [&unchanged, &bundle] {
        assert_eq!(result.provenance.intent, intent);
        let coverage = &result.plan.native_geometry;
        let features = &coverage.source_feature_coverage;
        match coverage.evidence {
            PreflightEvidence::Certified => assert_eq!(
                features.disjoint_source_layer_count
                    + features.invariant_source_union_layer_count
                    + features.native_interface_complex_layer_count,
                coverage.certified_layer_count
            ),
            PreflightEvidence::Tolerant => {
                assert_eq!(coverage.height_analysis_count, 0);
                assert_eq!(coverage.slab_count, 0);
                assert_eq!(features.disjoint_source_layer_count, 0);
                assert_eq!(features.invariant_source_union_layer_count, 0);
                assert_eq!(features.native_interface_complex_layer_count, 0);
                assert_eq!(features.owned_critical_slab_count, 0);
                assert_eq!(
                    coverage.achieved_shape_error_mm,
                    policy.profile_mm.min(intent.recipe.native_shape_error_mm())
                );
            }
            evidence => panic!("unexpected tunnel material evidence: {evidence:?}"),
        }
        assert!(coverage.achieved_shape_error_mm <= intent.recipe.native_shape_error_mm());
        assert_eq!(
            coverage.certified_layer_count,
            result.plan.layers.len() as u32
        );
        assert!((result.plan.layers.last().unwrap().z_mm - 7.85).abs() < 1e-6);
    }
    let section_error = match bundle.plan.native_geometry.evidence {
        PreflightEvidence::Certified => {
            bundle.plan.native_geometry.achieved_shape_error_mm + bundle.plan.sampling_tolerance_mm
        }
        PreflightEvidence::Tolerant => policy.profile_mm,
        evidence => panic!("unexpected tunnel material evidence: {evidence:?}"),
    };
    let mut split_layers = 0;
    for layer in &bundle.plan.layers {
        let half_gap = if (1.13..1.61).contains(&layer.section_z_mm) {
            split_layers += 1;
            (0.24f64.powi(2) - (layer.section_z_mm - 1.37).powi(2)).sqrt()
        } else {
            0.0
        };
        assert!(
            (layer.region_coverage.source_section_area_mm2 - (200.0 - 20.0 * half_gap)).abs()
                <= area_bound(2.0 * half_gap, section_error)
        );
    }
    assert!(
        split_layers > 0,
        "matching endpoint samples cannot hide the native tunnel"
    );
    let mut witnessed = [false; 4];
    visit_fresh_replayed_object_segments(&bundle, |start, end| {
        let layer = bundle
            .plan
            .layers
            .iter()
            .find(|layer| {
                spiling_contracts::manufacturing::program_coordinates::project_xyz6_coordinate_mm(
                    layer.z_mm,
                )
                .unwrap()
                    == end[2]
            })
            .expect("emitted object stroke belongs to a scheduled layer");
        let sample = layer.section_z_mm;
        if (1.13..1.61).contains(&sample) {
            let half_gap = (0.24f64.powi(2) - (sample - 1.37).powi(2)).sqrt();
            let left = start[0] <= 10.0 - half_gap && end[0] <= 10.0 - half_gap;
            let right = start[0] >= 10.0 + half_gap && end[0] >= 10.0 + half_gap;
            assert!(
                left || right,
                "actual emitted segment crosses the native split void"
            );
            witnessed[1] |= left;
            witnessed[2] |= right;
        } else if start[0].min(end[0]) < 10.0 && start[0].max(end[0]) > 10.0 {
            witnessed[if sample < 1.13 { 0 } else { 3 }] = true;
        }
    });
    assert!(
        witnessed.into_iter().all(|present| present),
        "fresh replay must retain connected→split→connected material"
    );
    visit_fresh_replayed_object_segments(&unchanged, |start, end| {
        for point in [start, end] {
            assert!((0.0..=20.0).contains(&point[0]));
            assert!((0.0..=10.0).contains(&point[1]));
        }
    });
}

#[test]
fn genuine_inward_sloped_planar_ramp_passes_native_compile_and_replay() {
    let scene = NativeScene::new(&generated("inward-planar-ramp"), &[RigidPoseMm::IDENTITY]);
    let intent = intent(false);
    let report = preflight(&scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert_eq!(report.input_revision, ProjectRevision(19));
    assert!(report.disposition == PreflightDisposition::Admitted && report.software_only);
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.face_id.is_some() && check.occurrence_id.is_some())
    );
    let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
    for layer in &bundle.plan.layers {
        let expected = (20.0 - 4.0 * layer.section_z_mm / 7.85) * 10.0;
        assert!(
            (layer.region_coverage.section_area_mm2 - expected).abs() < 1e-5,
            "native ramp layer {} sample {:.12} height {:.12}: actual area {:.12}, analytic {:.12}, delta {:.12}; perimeter {:?}",
            layer.index,
            layer.section_z_mm,
            layer.height_mm,
            layer.region_coverage.section_area_mm2,
            expected,
            layer.region_coverage.section_area_mm2 - expected,
            layer.paths.first()
        );
    }
    assert!(bundle.verification.verified);
    assert_eq!(bundle.verification.support_deposited_volume_mm3, 0.0);
    assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
}

#[test]
fn tilted_native_cylinder_uses_analytic_extrema_and_native_sections() {
    let bytes = include_bytes!("../../../../fixtures/geometry/cylinder.step");
    let native =
        spiling_geometry::from_step_bytes_with_cancel(bytes, &AtomicBool::new(false)).unwrap();
    let angle = 1.0f64.to_radians();
    let component = (angle * 0.5).sin() / 2.0f64.sqrt();
    let mut pose = RigidPoseMm {
        translation_mm: [0.0; 3],
        rotation_xyzw: [component, component, 0.0, (angle * 0.5).cos()],
    };
    let mut work = spiling_geometry::GeometryWorkBudget::new(20_000_000);
    let bounds = spiling_geometry::material_projected_bounds(
        &native,
        rotate_inverse(&pose, [0.0, 0.0, 1.0]),
        spiling_geometry::BoundsPolicy {
            maximum_endpoint_uncertainty_mm: 0.000001,
        },
        &mut work,
        &AtomicBool::new(false),
    )
    .unwrap()
    .bounds();
    let expected_min = -5.0 * angle.sin();
    let expected_max = 8.0 * angle.cos() + 5.0 * angle.sin();
    assert!(bounds.minimum[0] <= expected_min + 1e-12 && bounds.minimum[1] >= expected_min - 1e-12);
    assert!(bounds.maximum[0] <= expected_max + 1e-12 && bounds.maximum[1] >= expected_max - 1e-12);
    assert!(bounds.achieved_uncertainty_mm <= 0.000001);
    assert!(work.consumed() > 0);
    let extent = [bounds.minimum[0], bounds.maximum[1]];
    // Bed placement uses the safe lower bracket, never an assumed exact contact.
    pose.translation_mm[2] = -extent[0];
    let scene = NativeScene::new(bytes, &[pose]);
    let mut intent = intent(false);
    intent.recipe.layer_height_mm = (extent[1] - extent[0]) / 20.0;
    let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert!(
        (bundle.plan.layers.last().unwrap().z_mm - (expected_max - extent[0])).abs() <= 0.000001
    );
    assert!(bundle.verification.verified);
    assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
}

#[test]
fn sparse_native_roof_is_a_bounded_bridge_not_full_material_support() {
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut intent = intent(false);
    intent.recipe.infill_fraction = 0.2;
    intent.recipe.process.max_bridge_span_mm = 6.0;
    let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert!(bundle.plan.layers.iter().any(|layer| {
        layer.region_coverage.top_skin_area_mm2 > 0.0
            && layer
                .paths
                .iter()
                .any(|path| path.kind == DepositionKind::Bridge)
    }));
    assert_eq!(bundle.verification.support_deposited_volume_mm3, 0.0);
    intent.recipe.process.max_bridge_span_mm = 0.5;
    assert_overhang_reported(compile(scene.input(&intent), &AtomicBool::new(false)));
}

#[test]
fn preferred_height_outside_process_limits_keeps_resolved_support_hatches() {
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(10.0, 0.0, 8.0)]);
    let mut intent = intent(true);
    intent.recipe.bead_width_mm = 0.4;
    intent.recipe.layer_height_mm = 2.0;
    intent.recipe.layer_height_policy = LayerHeightPolicy::Preferred;
    intent.printer.deposition_limits.max_bead_height_mm = 0.3;
    let selected = intent.select_layer_height().unwrap().height_mm;
    assert_eq!(selected, 0.3);
    let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert!(bundle.verification.verified);
    assert!(bundle.verification.support_deposited_volume_mm3 > 0.0);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .any(|path| path.kind == DepositionKind::Support && path.points_mm.len() == 2)
    );
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .all(|layer| layer.height_mm <= selected)
    );
    assert!(actual_fixture_contact_gap(&bundle, 8.0) >= 0.2);
}

#[test]
fn native_cantilever_emits_bed_anchored_support_and_separate_volume() {
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(10.0, 0.0, 8.0)]);
    let intent = intent(true);
    let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert!(bundle.verification.support_deposited_volume_mm3 > 0.0);
    assert!(bundle.verification.support_deposition_segments > 0);
    let top = bundle
        .plan
        .layers
        .iter()
        .filter(|layer| {
            layer
                .paths
                .iter()
                .any(|path| path.kind == DepositionKind::SupportInterface)
        })
        .map(|layer| layer.z_mm)
        .fold(0.0f64, f64::max);
    assert!(top < 8.0);
    assert!(actual_fixture_contact_gap(&bundle, 8.0) >= 0.2);
    let interface_height: f64 = bundle
        .plan
        .layers
        .iter()
        .filter(|layer| {
            layer
                .paths
                .iter()
                .any(|path| path.kind == DepositionKind::SupportInterface)
        })
        .map(|layer| layer.height_mm)
        .sum();
    assert!((interface_height - 0.8).abs() < 1e-8);
    for layer in bundle.plan.layers.iter().filter(|layer| layer.z_mm <= 8.0) {
        for point in layer
            .paths
            .iter()
            .filter(|path| {
                matches!(
                    path.kind,
                    DepositionKind::Support | DepositionKind::SupportInterface
                )
            })
            .flat_map(|path| &path.points_mm)
        {
            // Nominal support bead is excluded from lower object plus XY gap.
            assert!(point[0] - intent.recipe.bead_width_mm * 0.5 >= 20.2 - 0.011);
        }
    }
    let support_nominal: f64 = bundle
        .plan
        .layers
        .iter()
        .map(|layer| layer.region_coverage.support_nominal_deposition_volume_mm3)
        .sum();
    assert!((bundle.verification.support_deposited_volume_mm3 - support_nominal).abs() < 0.02);
    let object_nominal: f64 = bundle
        .plan
        .layers
        .iter()
        .map(|layer| layer.region_coverage.nominal_deposition_volume_mm3)
        .sum();
    assert!((bundle.verification.deposited_volume_mm3 - object_nominal).abs() < 0.02);
    assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
    let disabled = self::intent(false);
    assert_overhang_reported(compile(scene.input(&disabled), &AtomicBool::new(false)));
}

#[test]
fn authored_sparse_cantilever_partial_skin_uses_actual_endpoint_footprints() {
    let scene = NativeScene::new(
        BOX,
        &[translated(40.0, 40.0, 0.0), translated(50.0, 40.0, 8.0)],
    );
    let mut intent: ManufacturingIntent = serde_json::from_slice(include_bytes!(
        "../../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert!(bundle.verification.verified);
    assert!(bundle.plan.layers.iter().any(|layer| {
        layer.z_mm < 8.0
            && layer.region_coverage.top_skin_area_mm2 > 0.0
            && layer
                .paths
                .iter()
                .any(|path| path.kind == DepositionKind::Bridge)
    }));
    assert!(bundle.verification.support_deposited_volume_mm3 > 0.0);
    let interface: Vec<_> = bundle
        .plan
        .layers
        .iter()
        .filter(|layer| {
            layer
                .paths
                .iter()
                .any(|path| path.kind == DepositionKind::SupportInterface)
        })
        .collect();
    assert!(interface.last().unwrap().z_mm < 8.0);
    assert!(actual_fixture_contact_gap(&bundle, 8.0) >= 0.2);
    assert!((interface.iter().map(|layer| layer.height_mm).sum::<f64>() - 0.4).abs() < 1e-8);
    for point in bundle
        .plan
        .layers
        .iter()
        .flat_map(|layer| &layer.paths)
        .filter(|path| {
            matches!(
                path.kind,
                DepositionKind::Support | DepositionKind::SupportInterface
            )
        })
        .flat_map(|path| &path.points_mm)
    {
        assert!(point[0] - intent.recipe.bead_width_mm * 0.5 >= 60.3 - 0.011);
    }
    let nominal: f64 = bundle
        .plan
        .layers
        .iter()
        .map(|layer| layer.region_coverage.support_nominal_deposition_volume_mm3)
        .sum();
    assert!((bundle.verification.support_deposited_volume_mm3 - nominal).abs() < 0.02);
    assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
    intent.recipe.supports = SupportPolicy::Disabled;
    assert_overhang_reported(compile(scene.input(&intent), &AtomicBool::new(false)));
}

#[test]
fn floating_native_body_has_real_support_only_layers_and_conservative_minimum_contact_gap() {
    let scene = NativeScene::new(BOX, &[translated(0.0, 0.0, 2.0)]);
    let enabled = intent(true);
    let bundle = compile(scene.input(&enabled), &AtomicBool::new(false)).unwrap();
    let first = &bundle.plan.layers[0];
    assert_eq!(first.region_coverage.section_area_mm2, 0.0);
    assert_eq!(first.region_coverage.nominal_deposition_volume_mm3, 0.0);
    assert!(first.region_coverage.support_nominal_deposition_volume_mm3 > 0.0);
    let interface_height: f64 = bundle
        .plan
        .layers
        .iter()
        .filter(|layer| {
            layer
                .paths
                .iter()
                .any(|path| path.kind == DepositionKind::SupportInterface)
        })
        .map(|layer| layer.height_mm)
        .sum();
    assert!((interface_height - 0.8).abs() < 1e-8);
    let empty: Vec<_> = bundle
        .plan
        .layers
        .iter()
        .filter(|layer| layer.paths.is_empty())
        .collect();
    assert!(empty.iter().map(|layer| layer.height_mm).sum::<f64>() >= 0.2);
    assert!(actual_fixture_contact_gap(&bundle, 2.0) >= 0.2);
    let report = preflight(&scene.input(&intent(false)), &AtomicBool::new(false)).unwrap();
    assert_eq!(report.disposition, PreflightDisposition::Refused);
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.code == "floating_without_support")
    );
}

#[test]
fn fractional_native_contact_preserves_minimum_gap_in_fresh_actual_xyz6_replay() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(BOX, &[translated(0.0, 0.0, 2.0000004)]);
    let mut enabled = intent(true);
    enabled.recipe.layer_height_mm = 0.2;
    let SupportPolicy::Breakaway { z_gap_mm, .. } = &mut enabled.recipe.supports else {
        panic!()
    };
    // Preserve a non-micrometre minimum across independently rounded endpoints.
    *z_gap_mm = 0.2000006;
    let z_gap_mm = *z_gap_mm;
    let bundle = compile(scene.input(&enabled), &cancel).unwrap();
    let hash = spiling_contracts::geometry::SourceHash::from_bytes(&encode(&bundle));
    let inspection =
        crate::inspect_bundle(&bundle, &hash, VerificationOutput::ReportAndMotion, &cancel)
            .unwrap();
    assert!(inspection.report.verified);
    let replay = inspection.replay.unwrap();
    let replay_bytes = replay.bytes.to_vec().unwrap();
    let mut object_bottom = f64::INFINITY;
    let mut support_top = f64::NEG_INFINITY;
    let mut interface_segments = 0usize;
    for record in replay_bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
    {
        let rec = ReplayRecord::decode(record);
        let z = rec.position_mm()[2];
        let role = rec.kind;
        if matches!(role, 9 | 10) {
            support_top = support_top.max(z);
            interface_segments += usize::from(role == 10);
        } else if matches!(role, 1..=5 | 8) {
            let layer = rec.layer as usize;
            object_bottom = object_bottom.min(z - bundle.plan.layers[layer].height_mm);
        }
    }
    assert!(interface_segments > 0);
    assert!(object_bottom.is_finite() && support_top.is_finite());
    let actual_gap = object_bottom - support_top;
    assert!(
        actual_gap >= z_gap_mm,
        "actual XYZ6 gap {actual_gap:.12} must not undershoot minimum {z_gap_mm:.12}"
    );
    assert!(
        actual_gap - z_gap_mm < 4.0 * LAYER_QUANTIZATION_MM,
        "emitter-aware mandatory contact must not unnecessarily lose a whole scheduled layer: gap {actual_gap} vs {z_gap_mm}, support top {support_top}, object bottom {object_bottom}"
    );
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| layer.paths.is_empty())
    );
    assert!(bundle.plan.layers[0].paths.iter().any(|path| matches!(
        path.kind,
        DepositionKind::Support | DepositionKind::SupportInterface
    )));
}

#[test]
fn native_floating_through_hole_keeps_actual_emitted_capsules_outside_the_unchanged_gap() {
    let cancel = AtomicBool::new(false);
    let shift = [0.00000037, 0.00000019];
    let mut scene = NativeScene::new(HOLE, &[translated(shift[0], shift[1], 2.0)]);
    // Another source really reaches the bed: global scene Z bounds cannot
    // stand in for this floating source's endpoint-sheet occupancy scope.
    scene.add(BOX, &[translated(30.0, 0.0, 0.0)]);
    let enabled = intent(true);
    let bundle = compile(scene.input(&enabled), &cancel).unwrap();
    assert!(bundle.verification.support_deposition_segments > 0);
    let hash = spiling_contracts::geometry::SourceHash::from_bytes(&encode(&bundle));
    let inspection =
        crate::inspect_bundle(&bundle, &hash, VerificationOutput::ReportAndMotion, &cancel)
            .unwrap();
    assert!(inspection.report.verified);
    let replay = inspection.replay.unwrap();
    let replay_bytes = replay.bytes.to_vec().unwrap();
    let SupportPolicy::Breakaway {
        xy_clearance_mm,
        z_gap_mm,
        ..
    } = enabled.recipe.supports
    else {
        panic!()
    };
    let required = 3.0 + enabled.recipe.bead_width_mm * 0.5 + xy_clearance_mm;
    let mut previous: Option<[f64; 3]> = None;
    let mut checked = 0usize;
    let mut near_edge = 0usize;
    let mut supports = Vec::new();
    let mut objects = Vec::new();
    for record in replay_bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
    {
        let rec = ReplayRecord::decode(record);
        let end: [f64; 3] = rec.position_mm();
        let role = rec.kind;
        let layer = rec.layer as usize;
        if matches!(role, 9 | 10) {
            let start =
                previous.expect("actual support deposition has an actual preceding endpoint");
            supports.push((start, end, layer));
            let a = [start[0] - 10.0 - shift[0], start[1] - 10.0 - shift[1]];
            let d = [end[0] - start[0], end[1] - start[1]];
            let squared_length = d[0] * d[0] + d[1] * d[1];
            let t = if squared_length == 0.0 {
                0.0
            } else {
                (-(a[0] * d[0] + a[1] * d[1]) / squared_length).clamp(0.0, 1.0)
            };
            let distance = (a[0] + t * d[0]).hypot(a[1] + t * d[1]);
            // Below its open rim (the plate's floor at z = 2) the hole bounds
            // nothing: support stands under the plate up to the hole's edge,
            // but never rises into the hole.
            assert!(
                start[2].max(end[2]) <= 2.0 - z_gap_mm + 1e-9,
                "actual XYZ6 support rises into the floating plate's open hole"
            );
            near_edge += usize::from(distance < required - 1e-10);
            checked += 1;
        }
        if matches!(role, 1..=5 | 8) {
            objects.push((
                previous.expect("actual object deposition has an actual preceding endpoint"),
                end,
                layer,
            ));
        }
        previous = Some(end);
    }
    assert!(checked > 0);
    assert!(
        near_edge > 0,
        "support reaches under the plate's first layer at the open hole's edge"
    );
    let mut checked_pairs = 0usize;
    for (a, b, support_layer) in supports {
        let support_bottom = a[2].min(b[2]) - bundle.plan.layers[support_layer].height_mm;
        for &(c, d, object_layer) in &objects {
            let object_bottom = c[2].min(d[2]) - bundle.plan.layers[object_layer].height_mm;
            if object_bottom - a[2].max(b[2]) >= z_gap_mm
                || support_bottom - c[2].max(d[2]) >= z_gap_mm
            {
                continue;
            }
            // This fixture's object inside the required Z-gap neighborhood is
            // the separate bed box, including non-overlapping bead intervals.
            // Prove segment disjointness independently before using the four
            // endpoint-to-segment minima as an exact full-segment oracle.
            assert!(a[0].max(b[0]) < c[0].min(d[0]) || c[0].max(d[0]) < a[0].min(b[0]));
            let point_segment = |p: [f64; 3], a: [f64; 3], b: [f64; 3]| {
                let delta = [b[0] - a[0], b[1] - a[1]];
                let length = delta[0] * delta[0] + delta[1] * delta[1];
                let t = if length == 0.0 {
                    0.0
                } else {
                    (((p[0] - a[0]) * delta[0] + (p[1] - a[1]) * delta[1]) / length).clamp(0.0, 1.0)
                };
                (p[0] - a[0] - t * delta[0]).hypot(p[1] - a[1] - t * delta[1])
            };
            let distance = point_segment(a, c, d)
                .min(point_segment(b, c, d))
                .min(point_segment(c, a, b))
                .min(point_segment(d, a, b));
            assert!(
                distance >= enabled.recipe.bead_width_mm + xy_clearance_mm - 1e-10,
                "actual emitted support/object nominal capsules violate both radii + unchanged XY gap"
            );
            checked_pairs += 1;
        }
    }
    assert!(checked_pairs > 0);
}

#[test]
fn preflight_has_bounded_actionable_refs_pending_native_status_and_cancellation() {
    let scene = NativeScene::new(BOX, &[translated(1000.0, 0.0, 0.0)]);
    let intent = intent(false);
    let report = preflight(&scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert!(report.disposition == PreflightDisposition::Refused && report.software_only);
    assert!(report.checks.len() <= 256);
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.code == "outside_envelope" && check.occurrence_id.is_some())
    );
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.code == "native_analysis_pending")
    );
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.code == "physical_qualification_absent")
    );
    assert_eq!(
        preflight(&scene.input(&intent), &AtomicBool::new(true))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::Cancelled
    );
}

#[test]
fn mixed_anchor_native_perimeter_remains_closed_under_bridge_process() {
    let scene = NativeScene::new(
        BOX,
        &[
            RigidPoseMm::IDENTITY,
            translated(23.0, 0.0, 0.0),
            translated(11.0, 0.0, 8.0),
        ],
    );
    let bundle = compile(scene.input(&intent(true)), &AtomicBool::new(false)).unwrap();
    assert_eq!(bundle.verification.support_deposited_volume_mm3, 0.0);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .any(|path| path.kind == DepositionKind::Bridge
                && path.points_mm.first() == path.points_mm.last()),
        "first upper-layer object contours: {:?}",
        bundle
            .plan
            .layers
            .iter()
            .filter(|layer| layer.z_mm > 8.0 && layer.z_mm <= 8.5)
            .flat_map(|layer| layer
                .paths
                .iter()
                .filter(|path| path.kind.is_model())
                .filter(|path| path.points_mm.first() == path.points_mm.last())
                .map(move |path| (
                    layer.index,
                    path.kind,
                    &path.points_mm[..path.points_mm.len().min(12)]
                )))
            .take(12)
            .collect::<Vec<_>>()
    );
    for path in bundle
        .plan
        .layers
        .iter()
        .flat_map(|layer| &layer.paths)
        .filter(|path| path.kind == DepositionKind::Perimeter)
    {
        assert_eq!(path.points_mm.first(), path.points_mm.last());
    }
}

#[test]
fn on_part_supports_land_on_deposited_floor_when_bed_corridor_is_blocked() {
    let cancel = AtomicBool::new(false);
    for bytes in [BOX, HOLE] {
        let scene = NativeScene::new(bytes, &[RigidPoseMm::IDENTITY, translated(0.0, 0.0, 12.0)]);
        let enabled = intent(true);
        let bundle = compile(scene.input(&enabled), &cancel).unwrap();
        let support = bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .filter(|path| {
                matches!(
                    path.kind,
                    DepositionKind::Support | DepositionKind::SupportInterface
                )
            })
            .collect::<Vec<_>>();
        assert!(
            !support.is_empty(),
            "a blocked bed corridor needs a real on-part scaffold"
        );
        assert!(support.iter().all(|path| path.physical_z_mm[0] > 8.0));
        assert!(
            support
                .iter()
                .any(|path| path.kind == DepositionKind::SupportInterface)
        );
        assert!(
            bundle
                .plan
                .layers
                .iter()
                .filter(|layer| layer.lower_z_mm >= 12.0)
                .all(|layer| layer.region_coverage.unsupported_overhang_mm == 0.0)
        );
        assert!(crate::verify_bundle(&bundle, &cancel).unwrap().verified);
        if bytes == HOLE {
            for path in support {
                for edge in path.checked_edges().unwrap() {
                    let start = [edge.points_mm[0][0] - 10.0, edge.points_mm[0][1] - 10.0];
                    let delta = [
                        edge.points_mm[1][0] - edge.points_mm[0][0],
                        edge.points_mm[1][1] - edge.points_mm[0][1],
                    ];
                    let fraction = (-(start[0] * delta[0] + start[1] * delta[1])
                        / (delta[0] * delta[0] + delta[1] * delta[1]))
                        .clamp(0.0, 1.0);
                    // Both holes' walls end below or start above this
                    // scaffold, so it may reach the upper hole's edge; it
                    // still stands only on the lower floor, never over the
                    // lower hole's open column.
                    assert!(
                        (start[0] + fraction * delta[0]).hypot(start[1] + fraction * delta[1])
                            >= 3.0
                    );
                }
            }
        }
    }
}

#[test]
fn whole_hook_on_part_supports_preserve_off_and_fresh_saved_replay() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(
        include_bytes!("../../../../fixtures/geometry/analysis-hook.step"),
        &[RigidPoseMm {
            translation_mm: [100.0, 80.0, 0.0],
            rotation_xyzw: [
                0.0,
                -std::f64::consts::FRAC_1_SQRT_2,
                0.0,
                std::f64::consts::FRAC_1_SQRT_2,
            ],
        }],
    );
    let enabled_intent: ManufacturingIntent = serde_json::from_slice(include_bytes!(
        "../../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    let mut disabled_intent = enabled_intent.clone();
    disabled_intent.recipe.supports = SupportPolicy::Disabled;
    let off = compile(scene.input(&disabled_intent), &cancel).unwrap();
    assert!(off.plan.layers.iter().all(|layer| {
        layer.paths.iter().all(|path| {
            !matches!(
                path.kind,
                DepositionKind::Support | DepositionKind::SupportInterface
            )
        })
    }));
    assert!(
        off.plan
            .layers
            .iter()
            .any(|layer| { layer.region_coverage.unsupported_overhang_mm > 0.0 })
    );
    let enabled = compile(scene.input(&enabled_intent), &cancel).unwrap();
    let supports = enabled
        .plan
        .layers
        .iter()
        .flat_map(|layer| &layer.paths)
        .filter(|path| {
            matches!(
                path.kind,
                DepositionKind::Support | DepositionKind::SupportInterface
            )
        })
        .collect::<Vec<_>>();
    assert!(!supports.is_empty());
    assert!(supports.iter().all(|path| path.physical_z_mm[0] > 10.0));
    assert!(
        supports
            .iter()
            .any(|path| path.kind == DepositionKind::SupportInterface)
    );
    assert!(
        enabled
            .plan
            .layers
            .iter()
            .all(|layer| { layer.region_coverage.unsupported_overhang_mm == 0.0 })
    );
    let returned = reload(&encode(&enabled), &enabled.program);
    assert!(crate::verify_bundle(&returned, &cancel).unwrap().verified);
}

#[test]
fn on_part_roots_follow_deposited_dependencies_across_multiple_floors() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(
        BOX,
        &[
            RigidPoseMm::IDENTITY,
            translated(0.0, 0.0, 12.0),
            translated(0.0, 0.0, 24.0),
        ],
    );
    let bundle = compile(scene.input(&intent(true)), &cancel).unwrap();
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .filter(|layer| layer.lower_z_mm >= 24.0)
            .all(|layer| layer.region_coverage.unsupported_overhang_mm == 0.0)
    );
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .any(|path| path.kind == DepositionKind::SupportInterface
                && path.physical_z_mm[0] > 20.0)
    );
    assert!(crate::verify_bundle(&bundle, &cancel).unwrap().verified);
}

#[test]
fn mixed_bed_and_on_part_roots_each_anchor_their_actual_component() {
    let mut scene = NativeScene::new(HOLE, &[RigidPoseMm::IDENTITY]);
    scene.add(
        BOX,
        &[translated(0.0, 0.0, 10.0), translated(30.0, 0.0, 10.0)],
    );
    // The box bridges the 6 mm through-hole between support standing on the
    // hole's rim; the support grid keeps that support up to a few cells
    // inside the rim, so the bridge allowance carries that tolerance.
    let mut intent = intent(true);
    intent.recipe.process.max_bridge_span_mm = 6.5;
    let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .all(|layer| layer.region_coverage.unsupported_overhang_mm == 0.0)
    );
    let supports = || {
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .filter(|path| {
                matches!(
                    path.kind,
                    DepositionKind::Support | DepositionKind::SupportInterface
                )
            })
    };
    assert!(
        supports().any(|path| path.physical_z_mm[0] > 8.0
            && path.points_mm.iter().all(|point| point[0] < 25.0))
    );
    assert!(
        supports().any(|path| path.physical_z_mm[0] == 0.0
            && path.points_mm.iter().all(|point| point[0] > 25.0))
    );
    assert!(bundle.verification.verified);
}

#[test]
fn affine_rational_native_source_is_admitted_and_replayed_without_family_fallback() {
    use spiling_contracts::geometry::SurfaceFamily;
    let bytes = include_bytes!("../../../../fixtures/geometry/unsupported-nurbs.step");
    let scene = NativeScene::new(bytes, &[RigidPoseMm::IDENTITY]);
    assert!(
        scene
            .definitions
            .values()
            .flat_map(|native| native.faces())
            .any(|face| face.geometry.family == SurfaceFamily::Nurbs)
    );
    let intent = intent(false);
    let cancel = AtomicBool::new(false);
    assert_eq!(
        preflight(&scene.input(&intent), &cancel)
            .unwrap()
            .disposition,
        PreflightDisposition::Admitted
    );
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
    assert!(!bundle.plan.layers.is_empty());
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| !layer.paths.is_empty())
    );
    assert!(crate::verify_bundle(&bundle, &cancel).unwrap().verified);
}

#[test]
fn balanced_native_top_is_preserved_and_only_the_working_set_bounds_layers() {
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut intent = intent(false);
    intent.recipe.layer_height_mm = 0.399;
    let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert_eq!(bundle.plan.layers.last().unwrap().z_mm, 8.0);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .all(|layer| layer.height_mm <= 0.399)
    );
    // Below the reference printer's Z step a layer is outside the process.
    intent.recipe.layer_height_mm = 0.0001;
    assert_eq!(
        compile(scene.input(&intent), &AtomicBool::new(false))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::InvalidSpecification
    );
    // On a printer that resolves it, there is no layer cap: only the host's
    // working-set allowance refuses, typed, before the schedule grows.
    intent.printer.motion_resolution.z_mm = 0.001;
    intent.printer.deposition_limits.min_bead_height_mm = 0.001;
    intent.recipe.layer_height_mm = 0.001;
    let mut input = scene.input(&intent);
    input.working_set = crate::WorkingSet::new(1 << 20).unwrap();
    assert_eq!(
        compile(input, &AtomicBool::new(false)).unwrap_err().code,
        ManufacturingErrorCode::ResourceLimit
    );
}

/// Stress: a fine-resolution printer slices the 8 mm box into more than the
/// former 4096-layer ceiling, and the independent verifier accepts it.
#[test]
#[ignore = "oversized layer-count stress; run node tools/run.mjs test:manufacturing-stress"]
fn fine_layers_beyond_the_former_layer_ceiling_compile_and_verify() {
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut intent = intent(false);
    intent.printer.motion_resolution.z_mm = 0.001;
    intent.printer.deposition_limits.min_bead_height_mm = 0.001;
    intent.recipe.layer_height_mm = 0.0019;
    let cancel = AtomicBool::new(false);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    assert!(
        bundle.plan.layers.len() > 4096,
        "{} layers",
        bundle.plan.layers.len()
    );
    assert_eq!(bundle.plan.layers.last().unwrap().z_mm, 8.0);
    assert!(bundle.verification.verified);
}

#[test]
fn native_cantilever_clearance_is_reported_and_floating_gap_limits_are_explicit() {
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(10.0, 0.0, 8.0)]);
    let mut enabled = intent(true);
    enabled.recipe.supports = SupportPolicy::Breakaway {
        density: 0.3,
        xy_clearance_mm: 10.0,
        z_gap_mm: 0.2,
        interface_thickness_mm: 0.8,
        build_plate_only: false,
        overhang_threshold_deg: 45.0,
    };
    let bundle = compile(scene.input(&enabled), &AtomicBool::new(false)).unwrap();
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| layer.region_coverage.unsupported_overhang_mm > 0.0)
    );
    assert!(
        crate::verify_bundle(&bundle, &AtomicBool::new(false))
            .unwrap()
            .verified
    );
    let floating = NativeScene::new(BOX, &[translated(0.0, 0.0, 2.0)]);
    enabled.recipe.supports = SupportPolicy::Breakaway {
        density: 0.3,
        xy_clearance_mm: 0.2,
        z_gap_mm: 3.0,
        interface_thickness_mm: 0.8,
        build_plate_only: false,
        overhang_threshold_deg: 45.0,
    };
    assert!(compile(floating.input(&enabled), &AtomicBool::new(false)).is_err());
}

fn rib_layer(scene: &NativeScene, id: u32) -> spiling_contracts::surface::SurfaceLayer {
    use spiling_contracts::surface::{SurfaceFinish, SurfaceLayer, SurfaceLayerId, SurfaceScope};
    let occurrence = &scene.occurrences[0];
    let native = scene.definitions[&occurrence.definition_id]
        .native()
        .unwrap();
    let face = native
        .faces()
        .iter()
        .find(|face| {
            native
                .vertical_wall_face(&face.face_id)
                .is_ok_and(|cert| cert.width_mm >= 8.0)
        })
        .expect("fixture must contain a genuinely certified full-height rectangular exterior face");
    SurfaceLayer {
        layer_id: SurfaceLayerId::new(id).unwrap(),
        enabled: true,
        scope: SurfaceScope::Definition {
            definition_id: occurrence.definition_id.clone(),
        },
        face_id: face.face_id.clone(),
        finish: SurfaceFinish::VerticalRibs {
            depth_mm: 0.1,
            pitch_mm: 2.4,
            edge_margin_mm: 1.2,
            phase_mm: 0.0,
        },
    }
}

fn assert_native_surface_retention(
    source: &MultiPolygon<f64>,
    derived: &MultiPolygon<f64>,
    native: &spiling_geometry::Definition,
    pose: &RigidPoseMm,
    sample: f64,
    layers: &[spiling_contracts::surface::SurfaceLayer],
) {
    use geo::{Intersects, Point};
    use spiling_contracts::surface::SurfaceFinish;
    let certificates = layers
        .iter()
        .map(|layer| {
            (
                native.vertical_wall_face(&layer.face_id).unwrap(),
                &layer.finish,
            )
        })
        .collect::<Vec<_>>();
    let mut profile_vertices = 0usize;
    for (original, finished) in source.0.iter().zip(&derived.0) {
        assert_eq!(
            original.interiors(),
            finished.interiors(),
            "native hole coordinates changed"
        );
        for point in &original.exterior().0 {
            assert!(
                finished.intersects(&Point(*point)),
                "original native material point was excluded"
            );
            let local = inverse(pose, [point.x, point.y, sample]);
            let active = certificates.iter().any(|(cert, finish)| {
                let SurfaceFinish::VerticalRibs { edge_margin_mm, .. } = finish else {
                    return false;
                };
                let delta = [local[0] - cert.origin_mm[0], local[1] - cert.origin_mm[1]];
                let s = delta[0] * cert.horizontal_direction[0]
                    + delta[1] * cert.horizontal_direction[1];
                let outward = delta[0] * cert.outward_normal[0] + delta[1] * cert.outward_normal[1];
                outward.abs() <= 1e-7 && s > *edge_margin_mm && s < cert.width_mm - edge_margin_mm
            });
            if !active {
                assert!(
                    finished.exterior().0.contains(point),
                    "untargeted/protected native vertex changed"
                );
            }
        }
        for point in &finished.exterior().0 {
            if original.exterior().0.contains(point) {
                continue;
            }
            let local = inverse(pose, [point.x, point.y, sample]);
            assert!(
                certificates.iter().any(|(cert, finish)| {
                    let SurfaceFinish::VerticalRibs {
                        depth_mm,
                        pitch_mm,
                        edge_margin_mm,
                        phase_mm,
                    } = finish
                    else {
                        return false;
                    };
                    let delta = [local[0] - cert.origin_mm[0], local[1] - cert.origin_mm[1]];
                    let s = delta[0] * cert.horizontal_direction[0]
                        + delta[1] * cert.horizontal_direction[1];
                    let outward =
                        delta[0] * cert.outward_normal[0] + delta[1] * cert.outward_normal[1];
                    let edge = (s - edge_margin_mm).min(cert.width_mm - edge_margin_mm - s);
                    let taper = if edge <= 0.0 {
                        0.0
                    } else if edge >= pitch_mm / 2.0 {
                        1.0
                    } else {
                        0.5 * (1.0 - (std::f64::consts::TAU * edge / pitch_mm).cos())
                    };
                    let expected = depth_mm
                        * 0.5
                        * (1.0 - (std::f64::consts::TAU * (s - phase_mm) / pitch_mm).cos())
                        * taper;
                    s >= edge_margin_mm - 1e-5
                        && s <= cert.width_mm - edge_margin_mm + 1e-5
                        && outward >= -1e-5
                        && (outward - expected).abs() <= 1e-5
                }),
                "constructed chain sample changed the source-local waveform/phase"
            );
            profile_vertices += 1;
        }
        // Vertex agreement alone cannot detect an under-sampled curve. Check
        // the manufactured polygon's chords between samples against the
        // requested source-local relief, including both taper transitions.
        for edge in finished.exterior().0.windows(2) {
            for (cert, finish) in &certificates {
                let SurfaceFinish::VerticalRibs {
                    depth_mm,
                    pitch_mm,
                    edge_margin_mm,
                    phase_mm,
                } = finish
                else {
                    continue;
                };
                let local_edge = [edge[0], edge[1]].map(|point| {
                    let local = inverse(pose, [point.x, point.y, sample]);
                    let delta = [local[0] - cert.origin_mm[0], local[1] - cert.origin_mm[1]];
                    (
                        delta[0] * cert.horizontal_direction[0]
                            + delta[1] * cert.horizontal_direction[1],
                        delta[0] * cert.outward_normal[0] + delta[1] * cert.outward_normal[1],
                    )
                });
                if local_edge.iter().any(|(s, outward)| {
                    *s < -1e-5
                        || *s > cert.width_mm + 1e-5
                        || *outward < -1e-5
                        || *outward > depth_mm + 1e-5
                }) {
                    continue;
                }
                for fraction in [0.125, 0.25, 0.375, 0.5, 0.625, 0.75, 0.875] {
                    let s = local_edge[0].0 + fraction * (local_edge[1].0 - local_edge[0].0);
                    let outward = local_edge[0].1 + fraction * (local_edge[1].1 - local_edge[0].1);
                    let end_distance = (s - edge_margin_mm).min(cert.width_mm - edge_margin_mm - s);
                    let taper = if end_distance <= 0.0 {
                        0.0
                    } else if end_distance >= pitch_mm / 2.0 {
                        1.0
                    } else {
                        0.5 * (1.0 - (std::f64::consts::TAU * end_distance / pitch_mm).cos())
                    };
                    let requested = depth_mm
                        * 0.5
                        * (1.0 - (std::f64::consts::TAU * (s - phase_mm) / pitch_mm).cos())
                        * taper;
                    assert!(
                        (outward - requested).abs() <= 0.001,
                        "realized rib chord exceeds its declared 0.001 mm approximation budget"
                    );
                }
            }
        }
    }
    assert!(profile_vertices > 8, "no genuine sampled rib profile");
}

#[test]
fn native_ribs_share_bed_birth_resolution_without_accepting_penetration_or_large_gaps() {
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let intent = intent(false);
    let layer = rib_layer(&scene, 1);
    scene.surface_overlays.layers.push(layer);
    for (gap_mm, admitted) in [
        (intent.printer.motion_resolution.z_mm * 0.5, true),
        (intent.printer.motion_resolution.z_mm * 2.0, false),
        (-super::LAYER_QUANTIZATION_MM * 2.0, false),
    ] {
        scene.occurrences[0].pose.translation_mm[2] = gap_mm;
        let mut work = spiling_geometry::GeometryWorkBudget::compile();
        let admission = preflight::admit(&scene.input(&intent), &cancel, &mut work).unwrap();
        assert_eq!(
            admission.report.disposition == PreflightDisposition::Admitted,
            admitted,
            "gap_mm={gap_mm}: {:?}",
            admission.report
        );
        if admitted {
            let bundle = compile(scene.input(&intent), &cancel).unwrap();
            assert!(crate::verify_bundle(&bundle, &cancel).unwrap().verified);
        } else {
            assert!(compile(scene.input(&intent), &cancel).is_err());
        }
    }
}

#[test]
fn certified_native_ribs_change_closed_perimeters_actual_replay_and_added_accounting() {
    use crate::{inspect_bundle, verify_bundle};
    use spiling_contracts::geometry::SourceHash;
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let intent = intent(false);
    let original = compile(scene.input(&intent), &cancel).unwrap();
    let layer = rib_layer(&scene, 1);
    let face_id = layer.face_id.clone();
    scene.surface_overlays.layers.push(layer);
    let finished = compile(scene.input(&intent), &cancel).unwrap();
    assert_ne!(original.program, finished.program);
    assert_eq!(
        finished.provenance.definitions,
        original.provenance.definitions
    );
    assert_eq!(finished.provenance.surface_overlays, scene.surface_overlays);
    let native = scene.definitions[&scene.occurrences[0].definition_id]
        .native()
        .unwrap();
    let cert = native.vertical_wall_face(&face_id).unwrap();
    let mut admission_work_1 = spiling_geometry::GeometryWorkBudget::compile();
    let admitted = preflight::admit(&scene.input(&intent), &cancel, &mut admission_work_1).unwrap();
    let sample = finished.plan.layers[0].section_z_mm;
    let source = tolerant_material(&admitted, scene.occurrences[0].occurrence_id, sample);
    let derived = surface::realize(
        source.clone(),
        &admitted.surface_fields[&scene.occurrences[0].occurrence_id],
        sample,
        0,
        &mut 0,
        &cancel,
    )
    .unwrap();
    assert_native_surface_retention(
        &source,
        &derived,
        native,
        &RigidPoseMm::IDENTITY,
        sample,
        &scene.surface_overlays.layers,
    );
    assert_eq!(source.0.len(), derived.0.len());
    let added = derived.difference(&source);
    assert!(added.unsigned_area() > 0.0);
    for point in added.0.iter().flat_map(|polygon| &polygon.exterior().0) {
        let dx = point.x - cert.origin_mm[0];
        let dy = point.y - cert.origin_mm[1];
        let s = dx * cert.horizontal_direction[0] + dy * cert.horizontal_direction[1];
        let outward = dx * cert.outward_normal[0] + dy * cert.outward_normal[1];
        assert!(
            s >= 1.2 - 1e-6 && s <= cert.width_mm - 1.2 + 1e-6,
            "protected corner band was filled"
        );
        assert!(
            (-1e-6..=0.1 + 1e-6).contains(&outward),
            "addition exceeded the outward-only profile bounds"
        );
    }
    let projected = |point: [f64; 3]| {
        (point[0] - cert.origin_mm[0]) * cert.outward_normal[0]
            + (point[1] - cert.origin_mm[1]) * cert.outward_normal[1]
    };
    for (plain, textured) in original.plan.layers.iter().zip(&finished.plan.layers) {
        let coverage = &textured.region_coverage;
        assert!((coverage.source_section_area_mm2 - 200.0).abs() < 1e-7);
        assert!(coverage.surface_added_area_mm2 > 0.0);
        assert!(
            (coverage.section_area_mm2
                - coverage.source_section_area_mm2
                - coverage.surface_added_area_mm2)
                .abs()
                < 1e-9
        );
        let perimeter = textured
            .paths
            .iter()
            .find(|p| p.kind == DepositionKind::Perimeter)
            .unwrap();
        assert_eq!(perimeter.points_mm.first(), perimeter.points_mm.last());
        assert_ne!(
            perimeter.points_mm,
            plain
                .paths
                .iter()
                .find(|p| p.kind == DepositionKind::Perimeter)
                .unwrap()
                .points_mm
        );
        let peak = perimeter
            .points_mm
            .iter()
            .copied()
            .map(projected)
            .fold(f64::NEG_INFINITY, f64::max);
        assert!((peak - (0.1 - intent.recipe.bead_width_mm / 2.0)).abs() <= 0.006);
        let volume = textured
            .paths
            .iter()
            .map(|path| {
                let height = path.height_mm();
                let factor = intent.recipe.flow_multiplier
                    * if textured.index == 0 {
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
    }
    let bytes = encode(&finished);
    let hash = SourceHash::from_bytes(&bytes);
    let inspection = inspect_bundle(
        &finished,
        &hash,
        VerificationOutput::ReportAndMotion,
        &cancel,
    )
    .unwrap();
    let replay = inspection.replay.unwrap();
    let replay_bytes = replay.bytes.to_vec().unwrap();
    let peak = replay_bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
        .iter()
        .map(ReplayRecord::decode)
        .filter(|rec| rec.kind == 1)
        .map(|rec| projected(rec.position_mm()))
        .fold(f64::NEG_INFINITY, f64::max);
    assert!((peak - (0.1 - intent.recipe.bead_width_mm / 2.0)).abs() <= 0.006001);
    let decoded = reload(&bytes, &finished.program);
    assert_eq!(decoded.plan, finished.plan);
    assert_eq!(
        verify_bundle(&decoded, &cancel).unwrap(),
        finished.verification
    );
    let text = decoded.program_text().unwrap();
    for field in ['X', 'E'] {
        let line = text
            .lines()
            .find(|line| line.starts_with("G1 ") && line.contains(" X"))
            .unwrap();
        let altered = line
            .split_whitespace()
            .map(|token| {
                if let Some(value) = token.strip_prefix(field) {
                    let decimals = if field == 'E' { 6 } else { 3 };
                    format!(
                        "{field}{:.*}",
                        decimals,
                        value.parse::<f64>().unwrap() + 0.02
                    )
                } else {
                    token.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let mutated = with_program(&decoded, &text.replacen(line, &altered, 1));
        assert_eq!(
            verify_bundle(&mutated, &cancel).unwrap_err().code,
            ManufacturingErrorCode::VerificationFailed
        );
    }
}

#[test]
fn native_surface_scope_smooth_disable_and_expanded_bounds_are_real_consumers() {
    use spiling_contracts::surface::{SurfaceFinish, SurfaceScope};
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let intent = intent(false);
    let original = compile(scene.input(&intent), &cancel).unwrap();
    let definition_ribs = rib_layer(&scene, 2);
    let mut smooth = rib_layer(&scene, 1);
    smooth.scope = SurfaceScope::Occurrence {
        occurrence_id: scene.occurrences[0].occurrence_id,
        expected_definition_id: scene.occurrences[0].definition_id.clone(),
    };
    smooth.finish = SurfaceFinish::Smooth;
    // Occurrence precedence is independent of relative stored array position.
    scene.surface_overlays.layers = vec![smooth, definition_ribs];
    let overridden = compile(scene.input(&intent), &cancel).unwrap();
    assert_eq!(overridden.plan.layers, original.plan.layers);
    assert_ne!(
        overridden.provenance.input_hash,
        original.provenance.input_hash
    );
    scene.surface_overlays.layers[0].enabled = false;
    let revealed = compile(scene.input(&intent), &cancel).unwrap();
    assert!(
        revealed.plan.layers[0]
            .region_coverage
            .surface_added_area_mm2
            > 0.0
    );
    scene.surface_overlays.layers.remove(0);
    let removed = compile(scene.input(&intent), &cancel).unwrap();
    assert_eq!(removed.plan.layers, revealed.plan.layers);
    assert_ne!(
        removed.provenance.input_hash,
        revealed.provenance.input_hash
    );
    let mut exact_envelope = intent.clone();
    exact_envelope.printer.build_envelope =
        AabbMm::new([0.0, 0.0, 0.0], [20.0, 10.0, 8.0]).unwrap();
    let report = preflight(&scene.input(&exact_envelope), &cancel).unwrap();
    assert_eq!(report.disposition, PreflightDisposition::Refused);
    assert!(
        report
            .checks
            .iter()
            .any(|check| check.code == "outside_envelope")
    );
    assert_eq!(
        compile(scene.input(&exact_envelope), &cancel)
            .unwrap_err()
            .code,
        ManufacturingErrorCode::UnsupportedGeometry
    );
    scene.surface_overlays.layers[0].finish = SurfaceFinish::VerticalRibs {
        depth_mm: 0.1,
        pitch_mm: 1.0,
        edge_margin_mm: 1.2,
        phase_mm: 0.0,
    };
    assert_eq!(
        compile(scene.input(&intent), &cancel).unwrap_err().code,
        ManufacturingErrorCode::UnsupportedGeometry
    );
}

#[test]
fn native_surface_pose_holes_and_other_occurrence_exclusion_preserve_authority() {
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(HOLE, &[RigidPoseMm::IDENTITY]);
    scene.surface_overlays.layers.push(rib_layer(&scene, 1));
    let intent = intent(false);
    let finished = compile(scene.input(&intent), &cancel).unwrap();
    assert!(
        finished.plan.layers[0]
            .region_coverage
            .protected_hole_area_mm2
            > 0.0
    );
    let source_area = finished.plan.layers[0]
        .region_coverage
        .source_section_area_mm2;
    scene.occurrences[0].pose = translated(23.0, 17.0, 0.0);
    let moved = compile(scene.input(&intent), &cancel).unwrap();
    assert!(
        (moved.plan.layers[0].region_coverage.source_section_area_mm2 - source_area).abs() < 1e-7
    );
    assert!(
        (moved.plan.layers[0].region_coverage.surface_added_area_mm2
            - finished.plan.layers[0]
                .region_coverage
                .surface_added_area_mm2)
            .abs()
            < 1e-5
    );
    // Compare inverse-translated contours, not source-only path counts. The
    // translated copy is sectioned from its own placed tessellation, so its
    // perimeters match the original's within the profile tolerance, both ways.
    let profile = spiling_geometry::tolerant::TolerantPolicy::default().profile_mm;
    let perimeters = |plan: &NormalizedPrintPlan, dx: f64, dy: f64| -> Vec<Vec<[f64; 2]>> {
        plan.layers[0]
            .paths
            .iter()
            .filter(|path| path.kind == DepositionKind::Perimeter)
            .map(|path| {
                path.points_mm
                    .iter()
                    .map(|p| [p[0] - dx, p[1] - dy])
                    .collect()
            })
            .collect()
    };
    let distance = |p: [f64; 2], path: &[[f64; 2]]| {
        path.windows(2)
            .map(|edge| {
                let (a, b) = (edge[0], edge[1]);
                let d = [b[0] - a[0], b[1] - a[1]];
                let length = d[0] * d[0] + d[1] * d[1];
                let t = if length == 0.0 {
                    0.0
                } else {
                    (((p[0] - a[0]) * d[0] + (p[1] - a[1]) * d[1]) / length).clamp(0.0, 1.0)
                };
                (p[0] - a[0] - t * d[0]).hypot(p[1] - a[1] - t * d[1])
            })
            .fold(f64::INFINITY, f64::min)
    };
    let original_walls = perimeters(&finished.plan, 0.0, 0.0);
    let moved_walls = perimeters(&moved.plan, 23.0, 17.0);
    assert_eq!(original_walls.len(), moved_walls.len());
    for (from, to) in [
        (&original_walls, &moved_walls),
        (&moved_walls, &original_walls),
    ] {
        for path in from {
            assert!(
                to.iter()
                    .any(|other| path.iter().all(|p| distance(*p, other) <= profile))
            );
        }
    }
    let quarter = std::f64::consts::FRAC_1_SQRT_2;
    scene.occurrences[0].pose.rotation_xyzw = [0.0, 0.0, quarter, quarter];
    let rotated = compile(scene.input(&intent), &cancel).unwrap();
    assert!(
        (rotated.plan.layers[0]
            .region_coverage
            .surface_added_area_mm2
            - finished.plan.layers[0]
                .region_coverage
                .surface_added_area_mm2)
            .abs()
            < 1e-5
    );
    scene.occurrences[0].pose.rotation_xyzw = [0.0, 0.0, 0.0, 1.0];
    scene.occurrences[0].pose.translation_mm[2] = 1.0;
    assert_eq!(
        preflight(&scene.input(&intent), &cancel)
            .unwrap()
            .disposition,
        PreflightDisposition::Refused
    );
    let mut overlapping =
        NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(10.0, 0.0, 0.0)]);
    overlapping
        .surface_overlays
        .layers
        .push(rib_layer(&overlapping, 1));
    let report = preflight(&overlapping.input(&intent), &cancel).unwrap();
    assert!(
        report.disposition == PreflightDisposition::Refused
            && report
                .checks
                .iter()
                .any(|check| check.code == "surface_occurrence_exclusion")
    );
}

#[test]
fn finished_native_cantilever_keeps_ribs_through_actual_anchor_support_realization() {
    use geo::{Contains, Point};
    use spiling_contracts::surface::SurfaceScope;
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(10.0, 0.0, 8.0)]);
    let mut layer = rib_layer(&scene, 1);
    layer.scope = SurfaceScope::Occurrence {
        occurrence_id: scene.occurrences[0].occurrence_id,
        expected_definition_id: scene.occurrences[0].definition_id.clone(),
    };
    let face_id = layer.face_id.clone();
    scene.surface_overlays.layers.push(layer);
    let enabled = intent(true);
    let bundle = compile(scene.input(&enabled), &cancel).unwrap();
    assert!(bundle.verification.support_deposited_volume_mm3 > 0.0);
    let native = scene.definitions[&scene.occurrences[0].definition_id]
        .native()
        .unwrap();
    let cert = native.vertical_wall_face(&face_id).unwrap();
    let mut admission_work_2 = spiling_geometry::GeometryWorkBudget::compile();
    let admitted =
        preflight::admit(&scene.input(&enabled), &cancel, &mut admission_work_2).unwrap();
    let source = tolerant_material(&admitted, scene.occurrences[0].occurrence_id, 4.0);
    let derived = surface::realize(
        source,
        &admitted.surface_fields[&scene.occurrences[0].occurrence_id],
        4.0,
        0,
        &mut 0,
        &cancel,
    )
    .unwrap();
    let exclusion = region::offset(&derived, 0.2, &cancel).unwrap();
    for layer in &bundle.plan.layers {
        if layer.section_z_mm < 8.0 {
            assert!(layer.region_coverage.surface_added_area_mm2 > 0.0);
            let peak = layer
                .paths
                .iter()
                .filter(|p| p.kind == DepositionKind::Perimeter)
                .flat_map(|p| &p.points_mm)
                .map(|point| {
                    (point[0] - cert.origin_mm[0]) * cert.outward_normal[0]
                        + (point[1] - cert.origin_mm[1]) * cert.outward_normal[1]
                })
                .fold(f64::NEG_INFINITY, f64::max);
            assert!(
                (peak - (0.1 - enabled.recipe.bead_width_mm / 2.0)).abs() <= 0.006,
                "actual-anchor regeneration lost the lower occurrence's ribs"
            );
            for point in layer
                .paths
                .iter()
                .filter(|p| {
                    matches!(
                        p.kind,
                        DepositionKind::Support | DepositionKind::SupportInterface
                    )
                })
                .flat_map(|p| &p.points_mm)
            {
                assert!(
                    !exclusion.contains(&Point::new(point[0], point[1])),
                    "support entered the realized native-plus-rib clearance domain"
                );
            }
        } else {
            assert_eq!(layer.region_coverage.surface_added_area_mm2, 0.0);
        }
    }
}

#[test]
fn multiple_certified_finishes_preserve_exact_native_hole_rings_across_pose_and_occurrences() {
    use spiling_contracts::surface::SurfaceLayerId;
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(HOLE, &[RigidPoseMm::IDENTITY, translated(50.0, 0.0, 0.0)]);
    let mut first = rib_layer(&scene, 1);
    first.finish = spiling_contracts::surface::SurfaceFinish::VerticalRibs {
        depth_mm: 0.02,
        pitch_mm: 2.4,
        edge_margin_mm: 1.2,
        phase_mm: 0.37,
    };
    let native = scene.definitions[&scene.occurrences[0].definition_id]
        .native()
        .unwrap();
    let second_face = native
        .faces()
        .iter()
        .find(|face| {
            face.face_id != first.face_id
                && native
                    .vertical_wall_face(&face.face_id)
                    // Left-face native traversal crosses the canonical ring closure.
                    .is_ok_and(|cert| cert.width_mm >= 8.0 && cert.outward_normal[0] < -0.9)
        })
        .unwrap();
    let mut second = first.clone();
    second.layer_id = SurfaceLayerId::new(2).unwrap();
    second.face_id = second_face.face_id.clone();
    scene.surface_overlays.layers = vec![first, second];
    let intent = intent(false);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    assert!(bundle.plan.layers[0].region_coverage.surface_added_area_mm2 > 0.0);
    assert!(
        bundle.plan.layers[0]
            .region_coverage
            .protected_hole_area_mm2
            > 0.0
    );
    let quarter = std::f64::consts::FRAC_1_SQRT_2;
    scene.occurrences[0].pose.rotation_xyzw = [0.0, 0.0, quarter, quarter];
    let mut admission_work_3 = spiling_geometry::GeometryWorkBudget::compile();
    let admitted = preflight::admit(&scene.input(&intent), &cancel, &mut admission_work_3).unwrap();
    assert_eq!(admitted.report.disposition, PreflightDisposition::Admitted);
    for occurrence in &scene.occurrences {
        let source = tolerant_material(&admitted, occurrence.occurrence_id, 2.0);
        let derived = surface::realize(
            source.clone(),
            &admitted.surface_fields[&occurrence.occurrence_id],
            2.0,
            0,
            &mut 0,
            &cancel,
        )
        .unwrap();
        assert_eq!(source.0.len(), derived.0.len());
        assert_native_surface_retention(
            &source,
            &derived,
            native,
            &occurrence.pose,
            2.0,
            &scene.surface_overlays.layers,
        );
        assert!(derived.unsigned_area() > source.unsigned_area());
    }
    let posed = compile(scene.input(&intent), &cancel).unwrap();
    assert!(posed.verification.verified);
    assert!(
        (posed.plan.layers[0].region_coverage.surface_added_area_mm2
            - bundle.plan.layers[0].region_coverage.surface_added_area_mm2)
            .abs()
            < 1e-5
    );
}

const FULL_CYLINDER: &[u8] =
    include_bytes!("../../../../fixtures/geometry/independent-exporters/occt-cylinder-mm.step");

fn cylinder_layer(scene: &NativeScene, phase: f64) -> spiling_contracts::surface::SurfaceLayer {
    use spiling_contracts::surface::{SurfaceFinish, SurfaceLayer, SurfaceLayerId, SurfaceScope};
    let occurrence = &scene.occurrences[0];
    let native = scene.definitions[&occurrence.definition_id]
        .native()
        .unwrap();
    let face = native
        .faces()
        .iter()
        .find(|face| native.vertical_cylinder_face(&face.face_id).is_ok())
        .expect("independent native full-turn cylindrical source face");
    SurfaceLayer {
        layer_id: SurfaceLayerId::new(1).unwrap(),
        enabled: true,
        scope: SurfaceScope::Definition {
            definition_id: occurrence.definition_id.clone(),
        },
        face_id: face.face_id.clone(),
        finish: SurfaceFinish::CylindricalRibs {
            depth_mm: 0.12,
            rib_count: 12,
            phase_fraction: phase,
        },
    }
}

#[test]
fn finish_metadata_shares_native_work_across_faces_and_occurrences() {
    let cancel = AtomicBool::new(false);
    let intent = intent(false);
    for cylindrical in [false, true] {
        let mut scene = NativeScene::new(
            if cylindrical { FULL_CYLINDER } else { BOX },
            &[RigidPoseMm::IDENTITY, translated(50.0, 0.0, 0.0)],
        );
        let native = scene.definitions[&scene.occurrences[0].definition_id]
            .native()
            .unwrap();
        let mut admission_work_4 = spiling_geometry::GeometryWorkBudget::compile();
        let bounds = preflight::admit(&scene.input(&intent), &cancel, &mut admission_work_4)
            .unwrap()
            .native_bounds[&scene.occurrences[0].occurrence_id];
        let first = if cylindrical {
            cylinder_layer(&scene, 0.0)
        } else {
            rib_layer(&scene, 1)
        };
        if !cylindrical {
            let mut second = first.clone();
            second.layer_id = spiling_contracts::surface::SurfaceLayerId::new(2).unwrap();
            second.face_id = native
                .faces()
                .iter()
                .find(|face| {
                    face.face_id != first.face_id
                        && native.vertical_wall_face(&face.face_id).is_ok()
                })
                .unwrap()
                .face_id
                .clone();
            scene.surface_overlays.layers.push(second);
        }
        scene.surface_overlays.layers.push(first);
        let mut measured = spiling_geometry::GeometryWorkBudget::compile();
        let fields = surface::metadata(
            &scene.input(&intent),
            &scene.occurrences[0],
            bounds,
            crate::working_set::units() / 4,
            &mut measured,
            &cancel,
        )
        .unwrap();
        assert_eq!(fields.len(), if cylindrical { 1 } else { 2 });
        assert!(measured.consumed() > 0);
        let mut limited = spiling_geometry::GeometryWorkBudget::new(measured.consumed());
        surface::metadata(
            &scene.input(&intent),
            &scene.occurrences[0],
            bounds,
            crate::working_set::units() / 4,
            &mut limited,
            &cancel,
        )
        .unwrap();
        assert_eq!(limited.remaining(), 0);
        let mut placed = bounds;
        placed.min[0] += 50.0;
        placed.max[0] += 50.0;
        let failure = surface::metadata(
            &scene.input(&intent),
            &scene.occurrences[1],
            placed,
            crate::working_set::units() / 4,
            &mut limited,
            &cancel,
        )
        .err()
        .unwrap();
        assert_eq!(failure.code, ManufacturingErrorCode::ResourceLimit);
        assert_eq!(limited.consumed(), measured.consumed());
    }
}

#[test]
fn independent_cylindrical_ribs_change_ordinary_walls_accounting_and_actual_replay() {
    use crate::{inspect_bundle, verify_bundle};
    use spiling_contracts::geometry::SourceHash;
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(FULL_CYLINDER, &[RigidPoseMm::IDENTITY]);
    let intent = intent(false);
    let original = compile(scene.input(&intent), &cancel).unwrap();
    scene
        .surface_overlays
        .layers
        .push(cylinder_layer(&scene, 0.25));
    let finished = compile(scene.input(&intent), &cancel).unwrap();
    assert_ne!(original.program, finished.program);
    assert_eq!(finished.provenance.surface_overlays, scene.surface_overlays);
    assert_eq!(
        finished.provenance.definitions,
        original.provenance.definitions
    );
    for (plain, textured) in original.plan.layers.iter().zip(&finished.plan.layers) {
        let coverage = &textured.region_coverage;
        // The finish leaves the source section unchanged: both jobs slice the
        // same placed tessellation, and the finish only adds material.
        assert!(
            (coverage.source_section_area_mm2 - plain.region_coverage.section_area_mm2).abs()
                < 1e-9
        );
        assert!(coverage.surface_added_area_mm2 > 0.0);
        assert!(
            (coverage.section_area_mm2
                - coverage.source_section_area_mm2
                - coverage.surface_added_area_mm2)
                .abs()
                < 1e-9
        );
        let wall = textured
            .paths
            .iter()
            .find(|p| p.kind == DepositionKind::Perimeter)
            .unwrap();
        let old = plain
            .paths
            .iter()
            .find(|p| p.kind == DepositionKind::Perimeter)
            .unwrap();
        assert_eq!(wall.points_mm.first(), wall.points_mm.last());
        assert_ne!(wall.points_mm, old.points_mm);
        let peak = wall
            .points_mm
            .iter()
            .map(|p| p[0].hypot(p[1]))
            .fold(0.0f64, f64::max);
        assert!((peak - (5.0 + 0.12 - intent.recipe.bead_width_mm / 2.0)).abs() <= 0.011);
        let area = (intent.recipe.bead_width_mm - textured.height_mm) * textured.height_mm
            + std::f64::consts::PI * (textured.height_mm / 2.0).powi(2);
        let volume = textured
            .paths
            .iter()
            .flat_map(|p| p.points_mm.windows(2))
            .map(|p| (p[1][0] - p[0][0]).hypot(p[1][1] - p[0][1]) * area)
            .sum::<f64>();
        assert!((coverage.nominal_deposition_volume_mm3 - volume).abs() < 1e-7);
    }
    let hash = SourceHash::from_bytes(&encode(&finished));
    let inspection = inspect_bundle(
        &finished,
        &hash,
        VerificationOutput::ReportAndMotion,
        &cancel,
    )
    .unwrap();
    assert!(inspection.report.verified);
    assert!(inspection.replay.is_some());
    assert!(verify_bundle(&finished, &cancel).unwrap().verified);
    let mut stale = finished;
    stale.provenance.planner_version = "4".into();
    assert!(
        verify_bundle(&stale, &cancel).is_err(),
        "old planner artifacts must not retain inspection authority"
    );
}

#[test]
fn cylindrical_source_phase_pose_and_flipped_z_preserve_native_closed_material() {
    use geo::{Intersects, Point};
    let cancel = AtomicBool::new(false);
    let intent = intent(false);
    let poses = [
        RigidPoseMm::IDENTITY,
        RigidPoseMm {
            translation_mm: [17.0, 11.0, 0.0],
            rotation_xyzw: [
                0.0,
                0.0,
                std::f64::consts::FRAC_1_SQRT_2,
                std::f64::consts::FRAC_1_SQRT_2,
            ],
        },
        RigidPoseMm {
            translation_mm: [17.0, 11.0, 8.0],
            rotation_xyzw: [1.0, 0.0, 0.0, 0.0],
        },
    ];
    for pose in poses {
        for phase in [0.0, 0.25, 0.999] {
            let mut scene = NativeScene::new(FULL_CYLINDER, &[pose]);
            scene
                .surface_overlays
                .layers
                .push(cylinder_layer(&scene, phase));
            let mut admission_work_5 = spiling_geometry::GeometryWorkBudget::compile();
            let admitted =
                preflight::admit(&scene.input(&intent), &cancel, &mut admission_work_5).unwrap();
            assert_eq!(admitted.report.disposition, PreflightDisposition::Admitted);
            let sample = 2.0;
            let source = tolerant_material(&admitted, scene.occurrences[0].occurrence_id, sample);
            let derived = surface::realize(
                source.clone(),
                &admitted.surface_fields[&scene.occurrences[0].occurrence_id],
                sample,
                0,
                &mut 0,
                &cancel,
            )
            .unwrap();
            assert_eq!(source.0.len(), derived.0.len());
            for (old, new) in source.0.iter().zip(&derived.0) {
                assert_eq!(old.interiors(), new.interiors());
                assert_eq!(new.exterior().0.first(), new.exterior().0.last());
                assert!(old.exterior().0.iter().all(|p| new.intersects(&Point(*p))));
                let mut observed_peak = 0.0f64;
                for p in &new.exterior().0 {
                    let local = inverse(&pose, [p.x, p.y, sample]);
                    let theta = local[1].atan2(local[0]);
                    let radius = local[0].hypot(local[1]);
                    let expected =
                        0.06 * (1.0 - (12.0 * theta - std::f64::consts::TAU * phase).cos());
                    // Native polygon's radial deviation remains a separate bound.
                    assert!(
                        (radius - 5.0 - expected).abs() <= SECTION_SAMPLING_TOLERANCE_MM + 0.00001
                    );
                    observed_peak = observed_peak.max(expected);
                }
                assert!(observed_peak > 0.11999);
            }
        }
    }
}

#[test]
fn cylindrical_native_partial_resource_precision_and_cancel_are_explicit_refusals() {
    use spiling_contracts::surface::SurfaceFinish;
    let cancel = AtomicBool::new(false);
    let intent = intent(false);
    let mut partial = NativeScene::new(
        include_bytes!("../../../../fixtures/geometry/cylinder.step"),
        &[RigidPoseMm::IDENTITY],
    );
    let native = partial.definitions[&partial.occurrences[0].definition_id]
        .native()
        .unwrap();
    let face = native
        .faces()
        .iter()
        .find(|f| {
            matches!(
                f.geometry.analytic,
                Some(spiling_contracts::geometry::AnalyticSurfaceDescription::Cylinder { .. })
            )
        })
        .unwrap();
    let mut layer = cylinder_layer(
        &NativeScene::new(FULL_CYLINDER, &[RigidPoseMm::IDENTITY]),
        0.0,
    );
    layer.face_id = face.face_id.clone();
    layer.scope = spiling_contracts::surface::SurfaceScope::Definition {
        definition_id: native.id().clone(),
    };
    partial.surface_overlays.layers.push(layer);
    assert_eq!(
        preflight(&partial.input(&intent), &cancel)
            .unwrap()
            .disposition,
        PreflightDisposition::Refused,
    );
    let mut scene = NativeScene::new(FULL_CYLINDER, &[RigidPoseMm::IDENTITY]);
    scene
        .surface_overlays
        .layers
        .push(cylinder_layer(&scene, 0.0));
    assert_eq!(
        surface::metadata(
            &scene.input(&intent),
            &scene.occurrences[0],
            AabbMm::new([-5.0, -5.0, 0.0], [5.0, 5.0, 8.0]).unwrap(),
            1,
            &mut spiling_geometry::GeometryWorkBudget::compile(),
            &cancel
        )
        .err()
        .unwrap()
        .code,
        ManufacturingErrorCode::ResourceLimit
    );
    assert_eq!(
        compile(scene.input(&intent), &AtomicBool::new(true))
            .unwrap_err()
            .code,
        ManufacturingErrorCode::Cancelled
    );
    for depth in [0.022, 0.301] {
        scene.surface_overlays.layers[0].finish = SurfaceFinish::CylindricalRibs {
            depth_mm: depth,
            rib_count: 12,
            phase_fraction: 0.0,
        };
        assert_eq!(
            preflight(&scene.input(&intent), &cancel)
                .unwrap()
                .disposition,
            PreflightDisposition::Refused
        );
    }
    scene.surface_overlays.layers[0].finish = SurfaceFinish::CylindricalRibs {
        depth_mm: 0.12,
        rib_count: 12,
        phase_fraction: 0.0,
    };
    scene.occurrences[0].pose.translation_mm[0] = 1e14;
    // One f64 ulp exceeds the printer's motion step at this placement. The
    // finish's own arithmetic reserve refuses it explicitly in Preflight and
    // in Compile, before any output exists.
    let refused = preflight(&scene.input(&intent), &cancel).unwrap();
    assert_eq!(
        refused.disposition,
        PreflightDisposition::Refused,
        "{refused:?}"
    );
    assert!(refused.checks.iter().any(|check| {
        check.required
            && check.code == "unsupported_surface"
            && check.message.contains("arithmetic")
    }));
    let refused = compile(scene.input(&intent), &cancel).unwrap_err();
    assert_eq!(refused.code, ManufacturingErrorCode::UnsupportedGeometry);
    assert!(refused.message.contains("arithmetic"), "{refused:?}");
}

fn image_parameters(depth: f64, margin: f64) -> spiling_contracts::surface::ImageReliefParameters {
    spiling_contracts::surface::ImageReliefParameters {
        depth_mm: depth,
        u_repeats: 1,
        u_phase_fraction: 0.17,
        z_period_mm: 8.0,
        z_phase_mm: 0.13,
        edge_margin_mm: margin,
        vertical_error_mm: 0.03,
    }
}

fn install_image(
    scene: &mut NativeScene,
    cylindrical: bool,
    width: u32,
    height: u32,
    pixels: &[u8],
    parameters: spiling_contracts::surface::ImageReliefParameters,
) {
    use spiling_contracts::{
        geometry::SourceHash,
        surface::{SurfaceFinish, SurfaceImageRecord},
    };
    assert_eq!(pixels.len(), (width * height) as usize);
    let mut bytes = format!("P5\n{width} {height}\n255\n").into_bytes();
    bytes.extend_from_slice(pixels);
    let image_hash = SourceHash::from_bytes(&bytes);
    let record = SurfaceImageRecord {
        image_hash: image_hash.clone(),
        width,
        height,
        byte_count: bytes.len() as u64,
        source_name: "independent image samples.pgm".into(),
    };
    let image = Arc::new(
        spiling_surface_fields::HeightImage::from_canonical(record.clone(), Arc::new(bytes))
            .unwrap(),
    );
    let mut layer = if cylindrical {
        cylinder_layer(scene, 0.0)
    } else {
        rib_layer(scene, 1)
    };
    layer.finish = SurfaceFinish::ImageRelief {
        image_hash: image_hash.clone(),
        parameters,
    };
    scene.surface_overlays.layers = vec![layer];
    scene.surface_overlays.images = vec![record];
    scene.surface_images = BTreeMap::from([(image_hash, image)]);
}

fn object_xy(layer: &PrintLayer, kind: DepositionKind) -> Vec<Vec<[f64; 2]>> {
    layer
        .paths
        .iter()
        .filter(|path| path.kind == kind)
        .map(|path| path.points_mm.iter().map(|p| [p[0], p[1]]).collect())
        .collect()
}

#[test]
fn mapped_images_vary_native_planar_and_cylindrical_walls_fill_skin_and_actual_program() {
    use crate::{inspect_bundle, verify_bundle};
    use spiling_contracts::geometry::SourceHash;
    let pixels = [
        255, 32, 0, 96, 0, 0, 0, 0, 128, 16, 64, 192, 32, 160, 255, 8,
    ];
    let cancel = AtomicBool::new(false);
    for (source, cylindrical) in [(BOX, false), (FULL_CYLINDER, true)] {
        let mut scene = NativeScene::new(source, &[RigidPoseMm::IDENTITY]);
        let intent = intent(false);
        let original = compile(scene.input(&intent), &cancel).unwrap();
        install_image(
            &mut scene,
            cylindrical,
            4,
            4,
            &pixels,
            image_parameters(0.08, if cylindrical { 0.0 } else { 1.2 }),
        );
        let bundle = compile(scene.input(&intent), &cancel).unwrap();
        assert_eq!(
            bundle.provenance.definitions,
            original.provenance.definitions
        );
        assert_eq!(bundle.provenance.surface_images.len(), 1);
        let image = scene.surface_images.values().next().unwrap();
        assert!(
            Arc::ptr_eq(&bundle.provenance.surface_images[0].bytes, image.bytes()),
            "provenance must share canonical content, not copy the raster per capture"
        );
        assert_eq!(bundle.provenance.surface_overlays, scene.surface_overlays);
        assert_ne!(bundle.program, original.program);
        for layer in &bundle.plan.layers {
            let coverage = &layer.region_coverage;
            assert!(
                (coverage.section_area_mm2
                    - coverage.source_section_area_mm2
                    - coverage.surface_added_area_mm2)
                    .abs()
                    < 1e-8
            );
        }
        assert!(
            bundle.plan.layers.windows(2).any(|pair| object_xy(
                &pair[0],
                DepositionKind::Perimeter
            ) != object_xy(
                &pair[1],
                DepositionKind::Perimeter
            )),
            "native invariant M must not imply constant realized wall paths"
        );
        assert!(bundle.plan.layers.windows(2).any(|pair| {
            (pair[0].region_coverage.surface_added_area_mm2
                - pair[1].region_coverage.surface_added_area_mm2)
                .abs()
                > 1e-4
        }));
        assert!(
            bundle
                .plan
                .layers
                .iter()
                .any(|layer| !object_xy(layer, DepositionKind::SolidFill).is_empty())
        );
        assert!(
            bundle
                .plan
                .layers
                .iter()
                .any(|layer| layer.region_coverage.top_skin_area_mm2 > 0.0
                    || layer.region_coverage.bottom_skin_area_mm2 > 0.0)
        );
        assert!(!bundle.plan.surface_resolution.is_empty());
        assert!(
            bundle
                .plan
                .surface_resolution
                .iter()
                .all(|record| record.image_hash == image.record().image_hash
                    && record.face_id == scene.surface_overlays.layers[0].face_id
                    && record.layer_index < bundle.plan.layers.len() as u32)
        );
        let hash = SourceHash::from_bytes(&encode(&bundle));
        let inspected =
            inspect_bundle(&bundle, &hash, VerificationOutput::ReportAndMotion, &cancel).unwrap();
        assert!(inspected.report.verified && inspected.replay.is_some());
        assert!(verify_bundle(&bundle, &cancel).unwrap().verified);
        let mut corrupt = bundle;
        let bytes = Arc::make_mut(&mut corrupt.provenance.surface_images[0].bytes);
        *bytes.last_mut().unwrap() ^= 1;
        assert!(
            verify_bundle(&corrupt, &cancel).is_err(),
            "fresh inspection must validate image content before trusting saved replay"
        );
    }
}

#[test]
fn blank_image_interval_returns_exact_native_material_and_no_invented_added_area() {
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(HOLE, &[RigidPoseMm::IDENTITY]);
    let mut parameters = image_parameters(0.06, 1.2);
    parameters.u_phase_fraction = 0.0;
    parameters.z_phase_mm = 0.0;
    install_image(
        &mut scene,
        false,
        2,
        4,
        &[0, 0, 255, 255, 0, 0, 0, 0],
        parameters,
    );
    let intent = intent(false);
    let mut admission_work_6 = spiling_geometry::GeometryWorkBudget::compile();
    let admitted = preflight::admit(&scene.input(&intent), &cancel, &mut admission_work_6).unwrap();
    assert_eq!(admitted.report.disposition, PreflightDisposition::Admitted);
    let occurrence = &scene.occurrences[0];
    let source = tolerant_material(&admitted, occurrence.occurrence_id, 2.0);
    let derived = surface::realize(
        source.clone(),
        &admitted.surface_fields[&occurrence.occurrence_id],
        2.0,
        0,
        &mut 0,
        &cancel,
    )
    .unwrap();
    assert_eq!(
        source, derived,
        "blank rows must retain original native vertices and holes exactly"
    );
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    for layer in bundle
        .plan
        .layers
        .iter()
        .filter(|layer| layer.section_z_mm < 4.0)
    {
        assert_eq!(layer.region_coverage.surface_added_area_mm2, 0.0);
        assert!(layer.region_coverage.protected_hole_area_mm2 > 0.0);
    }
}

// Deliberately independent of HeightImage/ImageField: the frozen pixel-node
// formula is the oracle for interval fidelity, including reversed image rows.
fn independent_pixel_height(
    pixels: &[u8],
    width: usize,
    height: usize,
    u: f64,
    z: f64,
    parameters: &spiling_contracts::surface::ImageReliefParameters,
) -> f64 {
    let x = width as f64
        * (parameters.u_repeats as f64 * u + parameters.u_phase_fraction).rem_euclid(1.0);
    let y =
        -(height as f64) * ((z + parameters.z_phase_mm) / parameters.z_period_mm).rem_euclid(1.0);
    let i = x.floor() as isize;
    let j = y.floor() as isize;
    let a = x - x.floor();
    let b = y - y.floor();
    let node = |column: isize, row: isize| {
        pixels[row.rem_euclid(height as isize) as usize * width
            + column.rem_euclid(width as isize) as usize] as f64
            / 255.0
    };
    parameters.depth_mm
        * ((node(i, j) * (1.0 - a) + node(i + 1, j) * a) * (1.0 - b)
            + (node(i, j + 1) * (1.0 - a) + node(i + 1, j + 1) * a) * b)
}

#[test]
fn non_grid_narrow_bright_stripe_cannot_alias_between_native_layer_midpoints() {
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut pixels = vec![0; 2 * 64];
    pixels[61 * 2..62 * 2].fill(255);
    let mut parameters = image_parameters(0.18, 1.2);
    parameters.u_phase_fraction = 0.0;
    parameters.z_phase_mm = 0.037;
    parameters.vertical_error_mm = 0.015;
    assert_eq!(
        independent_pixel_height(&pixels, 2, 64, 0.5, 0.2, &parameters),
        0.0
    );
    assert_eq!(
        independent_pixel_height(&pixels, 2, 64, 0.5, 0.6, &parameters),
        0.0
    );
    install_image(&mut scene, false, 2, 64, &pixels, parameters.clone());
    let intent = intent(false);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    assert!(bundle.plan.layers.len() > 20);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| layer.section_z_mm > 0.213
                && layer.section_z_mm < 0.463
                && layer.region_coverage.surface_added_area_mm2 > 0.5),
        "a genuine bright stripe invisible to nominal midpoint samples must survive"
    );
    for layer in &bundle.plan.layers {
        let bottom = layer.z_mm - layer.height_mm;
        let midpoint =
            independent_pixel_height(&pixels, 2, 64, 0.5, layer.section_z_mm, &parameters);
        for z in [
            bottom,
            (bottom + layer.section_z_mm) * 0.5,
            (layer.section_z_mm + layer.z_mm) * 0.5,
            layer.z_mm,
        ] {
            assert!(
                (independent_pixel_height(&pixels, 2, 64, 0.5, z, &parameters) - midpoint).abs()
                    <= parameters.vertical_error_mm + 1e-10
            );
        }
    }
    for required in [0.213, 0.338, 0.463] {
        assert!(
            bundle
                .plan
                .layers
                .iter()
                .any(|layer| (layer.z_mm - required).abs() < 1e-10)
        );
    }
}

fn wall_peak_in_u_band(
    layer: &PrintLayer,
    cert: &spiling_geometry::VerticalWallFace,
    margin: f64,
    low: f64,
    high: f64,
) -> f64 {
    let projected = |point: &[f64; 3]| {
        let delta = [point[0] - cert.origin_mm[0], point[1] - cert.origin_mm[1]];
        let s = delta[0] * cert.horizontal_direction[0] + delta[1] * cert.horizontal_direction[1];
        (
            (s - margin) / (cert.width_mm - 2.0 * margin),
            delta[0] * cert.outward_normal[0] + delta[1] * cert.outward_normal[1],
        )
    };
    let mut peak = f64::NEG_INFINITY;
    for path in layer.paths.iter().filter(|path| {
        // A wall run over air is a Bridge that follows the contour; straight
        // two-point bridge rows are fill, not the first wall.
        path.kind == DepositionKind::Perimeter
            || (path.kind == DepositionKind::Bridge
                && (path.points_mm.first() == path.points_mm.last() || path.points_mm.len() > 2))
    }) {
        for edge in path.points_mm.windows(2) {
            let a = projected(&edge[0]);
            let b = projected(&edge[1]);
            for point in [a, b] {
                if point.0 >= low && point.0 <= high {
                    peak = peak.max(point.1);
                }
            }
            if a.0 != b.0 {
                for boundary in [low, high] {
                    let t = (boundary - a.0) / (b.0 - a.0);
                    if (0.0..=1.0).contains(&t) {
                        peak = peak.max(a.1 + t * (b.1 - a.1));
                    }
                }
            }
        }
    }
    peak
}

#[test]
fn asymmetric_image_phase_moves_actual_first_wall_lobe_despite_identical_extrema() {
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut parameters = image_parameters(0.12, 1.2);
    parameters.z_phase_mm = 0.0;
    parameters.u_phase_fraction = 0.25;
    let pixels = [255, 0, 0, 0, 255, 0, 0, 0];
    install_image(&mut scene, false, 4, 2, &pixels, parameters.clone());
    let cert = scene.definitions[&scene.occurrences[0].definition_id]
        .native()
        .unwrap()
        .vertical_wall_face(&scene.surface_overlays.layers[0].face_id)
        .unwrap();
    let intent = intent(false);
    let first = compile(scene.input(&intent), &cancel).unwrap();
    parameters.u_phase_fraction = 0.75;
    install_image(&mut scene, false, 4, 2, &pixels, parameters);
    let shifted = compile(scene.input(&intent), &cancel).unwrap();
    let a = &first.plan.layers[0];
    let b = &shifted.plan.layers[0];
    assert!(
        (wall_peak_in_u_band(a, &cert, 1.2, 0.1, 0.9)
            - wall_peak_in_u_band(b, &cert, 1.2, 0.1, 0.9))
        .abs()
            < 0.006
    );
    assert!(
        wall_peak_in_u_band(a, &cert, 1.2, 0.7, 0.8) - wall_peak_in_u_band(b, &cert, 1.2, 0.7, 0.8)
            > 0.06
    );
    assert!(
        wall_peak_in_u_band(b, &cert, 1.2, 0.2, 0.3) - wall_peak_in_u_band(a, &cert, 1.2, 0.2, 0.3)
            > 0.06
    );
    assert_ne!(first.program, shifted.program);
}

#[test]
fn ordinary_erosion_lost_image_feature_is_attributed_advisory_not_fake_wall_survival() {
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut pixels = vec![0; 256 * 2];
    pixels[128] = 255;
    pixels[256 + 128] = 255;
    let mut parameters = image_parameters(0.12, 1.2);
    parameters.u_phase_fraction = 0.0;
    parameters.z_phase_mm = 0.0;
    install_image(&mut scene, false, 256, 2, &pixels, parameters);
    let intent = intent(false);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    let cert = scene.definitions[&scene.occurrences[0].definition_id]
        .native()
        .unwrap()
        .vertical_wall_face(&scene.surface_overlays.layers[0].face_id)
        .unwrap();
    let peak = wall_peak_in_u_band(&bundle.plan.layers[0], &cert, 1.2, 0.45, 0.55)
        + intent.recipe.bead_width_mm * 0.5;
    assert!(
        peak < 0.09,
        "erosion must not invent survival of a sub-bead narrow peak"
    );
    assert!(
        bundle.plan.surface_resolution.iter().any(
            |record| record.below_nominal_resolution > 0 && record.max_residual_lower_mm > 0.02
        )
    );
    assert!(bundle.verification.verified);
}

#[test]
fn steep_image_support_succeeds_from_real_bed_corridor_and_lower_image_rebuild_blocks_it() {
    use geo::{Contains, Point};
    let cancel = AtomicBool::new(false);
    for (source, sparse) in [(BOX, false), (HOLE, true)] {
        let mut scene = NativeScene::new(source, &[RigidPoseMm::IDENTITY]);
        let mut parameters = image_parameters(5.0, 1.2);
        parameters.u_phase_fraction = 0.0;
        // Two-millimetre cells bound nominal midpoint error by 0.75 mm.
        // Source Z rises from 4.6 to 6.6, then stays at its peak through top 8.
        parameters.z_period_mm = 32.0;
        parameters.z_phase_mm = 1.4;
        parameters.vertical_error_mm = 0.8;
        let mut pixels = [0; 2 * 16];
        pixels[11 * 2..13 * 2].fill(255);
        install_image(&mut scene, false, 2, 16, &pixels, parameters.clone());
        let mut disabled = intent(false);
        disabled.recipe.layer_height_mm = 0.6;
        disabled.printer.deposition_limits.min_bead_height_mm = 0.15;
        if sparse {
            disabled.recipe.infill_fraction = 0.2;
        }
        let first_growth = independent_pixel_height(&pixels, 2, 16, 0.5, 4.7, &parameters);
        assert!(
            (first_growth - 0.25).abs() < 1e-10
                && first_growth < disabled.recipe.bead_width_mm * 0.5,
            "first growing slab must have genuine previous native-bead anchoring"
        );
        let next_growth = independent_pixel_height(&pixels, 2, 16, 0.5, 5.1, &parameters);
        assert!(
            (next_growth - 1.25).abs() < 1e-10 && next_growth - 0.2 > disabled.recipe.bead_width_mm,
            "unbridgeable growth must leave a printable bed corridor after XY clearance"
        );
        // Steep mapped geometry still never fabricates native support; with
        // supports off its unanchored growth is printed and reported.
        assert_overhang_reported(compile(scene.input(&disabled), &cancel));
        let mut enabled = disabled.clone();
        enabled.printer.capabilities.generated_supports = true;
        enabled.recipe.supports = SupportPolicy::Breakaway {
            density: 1.0,
            xy_clearance_mm: 0.2,
            z_gap_mm: 0.2,
            interface_thickness_mm: 0.8,
            build_plate_only: false,
            overhang_threshold_deg: 45.0,
        };
        let bundle = compile(scene.input(&enabled), &cancel).unwrap();
        assert!(
            bundle.verification.verified && bundle.verification.support_deposited_volume_mm3 > 0.0
        );
        assert!(
            bundle.plan.layers[0]
                .paths
                .iter()
                .any(|path| path.kind == DepositionKind::Support),
            "successful support must genuinely begin at the bed"
        );
        assert!(bundle.plan.layers.iter().any(|layer| {
            layer
                .paths
                .iter()
                .any(|path| path.kind == DepositionKind::SupportInterface)
        }));
        let mut admission_work_7 = spiling_geometry::GeometryWorkBudget::compile();
        let admitted =
            preflight::admit(&scene.input(&enabled), &cancel, &mut admission_work_7).unwrap();
        let occurrence = &scene.occurrences[0];
        let native = scene.definitions[&occurrence.definition_id]
            .native()
            .unwrap();
        let cert = native
            .vertical_wall_face(&scene.surface_overlays.layers[0].face_id)
            .unwrap();
        for layer in &bundle.plan.layers {
            let source = tolerant_material(&admitted, occurrence.occurrence_id, layer.section_z_mm);
            let derived = surface::realize(
                source,
                &admitted.surface_fields[&occurrence.occurrence_id],
                layer.section_z_mm,
                0,
                &mut 0,
                &cancel,
            )
            .unwrap();
            let clearance = region::offset(&derived, 0.2, &cancel).unwrap();
            for point in layer
                .paths
                .iter()
                .filter(|path| {
                    matches!(
                        path.kind,
                        DepositionKind::Support | DepositionKind::SupportInterface
                    )
                })
                .flat_map(|path| &path.points_mm)
            {
                assert!(
                    !clearance.contains(&Point::new(point[0], point[1])),
                    "all lower supports must honor that layer's final mapped D, not native M"
                );
            }
            if sparse {
                assert!(layer.region_coverage.protected_hole_area_mm2 > 0.0);
            }
            let intended =
                independent_pixel_height(&pixels, 2, 16, 0.5, layer.section_z_mm, &parameters);
            let actual = wall_peak_in_u_band(layer, &cert, 1.2, 0.3, 0.7);
            assert!(
                (actual - (intended - enabled.recipe.bead_width_mm * 0.5)).abs() <= 0.006,
                "actual-support regeneration must retain the same mapped first wall at Z {}",
                layer.section_z_mm
            );
        }
        // Same upper field and native source, but the earlier image rows now
        // occupy every formerly usable vertical corridor all the way to the bed.
        let mut blocked_pixels = pixels;
        blocked_pixels[0..2].fill(255);
        blocked_pixels[14 * 2..16 * 2].fill(255);
        for z in [4.6, 5.1, 6.3, 6.8, 7.8, 8.0] {
            assert_eq!(
                independent_pixel_height(&pixels, 2, 16, 0.5, z, &parameters),
                independent_pixel_height(&blocked_pixels, 2, 16, 0.5, z, &parameters),
                "the independent blocker must leave the entire upper image field unchanged",
            );
        }
        install_image(&mut scene, false, 2, 16, &blocked_pixels, parameters);
        // Supports are build-plate-only: with every corridor blocked by the
        // part, the growth prints as authored and its span is reported.
        let blocked = compile(scene.input(&enabled), &cancel).unwrap();
        assert!(
            blocked
                .plan
                .layers
                .iter()
                .any(|layer| layer.region_coverage.unsupported_overhang_mm > 0.0)
        );
        assert!(blocked.verification.verified);
    }
}

#[test]
fn image_capture_disabled_references_metadata_and_event_budgets_are_not_bypassed() {
    let cancel = AtomicBool::new(false);
    let mut scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    install_image(
        &mut scene,
        false,
        2,
        2,
        &[0, 255, 255, 0],
        image_parameters(0.06, 1.2),
    );
    scene.surface_overlays.layers[0].enabled = false;
    let intent = intent(false);
    let valid = compile(scene.input(&intent), &cancel).unwrap();
    assert_eq!(valid.provenance.surface_images.len(), 1);
    scene.surface_images.clear();
    assert_eq!(
        preflight(&scene.input(&intent), &cancel)
            .unwrap()
            .disposition,
        PreflightDisposition::Refused
    );
    assert_eq!(
        compile(scene.input(&intent), &cancel).unwrap_err().code,
        ManufacturingErrorCode::InvalidSpecification
    );
    let mut parameters = image_parameters(0.06, 1.2);
    parameters.z_period_mm = 0.001;
    parameters.z_phase_mm = 0.0;
    install_image(&mut scene, false, 2, 2, &[0, 255, 255, 0], parameters);
    let report = preflight(&scene.input(&intent), &cancel).unwrap();
    assert_eq!(report.disposition, PreflightDisposition::Admitted);
    assert!(
        report
            .checks
            .iter()
            .any(|check| !check.required && check.evidence == PreflightEvidence::NotEvaluated)
    );
    // Dense image events have no layer cap; only the working set refuses.
    let mut input = scene.input(&intent);
    input.working_set = crate::WorkingSet::new(64 << 10).unwrap();
    assert_eq!(
        compile(input, &cancel).unwrap_err().code,
        ManufacturingErrorCode::ResourceLimit
    );
}

// Frozen authored native operands and retained historical pockets have distinct
// provenance. Resolve the finite test inventory at compile time, never through
// absent generated artifacts or a runtime source-generation fallback.
fn native_test_source(name: &str) -> Vec<u8> {
    let bytes: &[u8] = match name {
        "cone-frustum" => {
            include_bytes!("../../../../fixtures/manufacturing/native/source-cone-frustum.step")
        }
        "sphere-belt" => {
            include_bytes!("../../../../fixtures/manufacturing/native/source-sphere-belt.step")
        }
        "full-sphere" => {
            include_bytes!("../../../../fixtures/manufacturing/native/source-full-sphere.step")
        }
        "ring-torus" => {
            include_bytes!("../../../../fixtures/manufacturing/native/source-ring-torus.step")
        }
        "nurbs-box" => {
            include_bytes!("../../../../fixtures/manufacturing/native/source-nurbs-box.step")
        }
        "bspline-box" => {
            include_bytes!("../../../../fixtures/manufacturing/native/source-bspline-box.step")
        }
        "nurbs-cylinder" => {
            include_bytes!("../../../../fixtures/manufacturing/native/source-nurbs-cylinder.step")
        }
        "nurbs-torus" => {
            include_bytes!("../../../../fixtures/manufacturing/native/source-nurbs-torus.step")
        }
        "nurbs-torus-independent-parameters" => include_bytes!(
            "../../../../fixtures/manufacturing/native/source-nurbs-torus-independent-parameters.step"
        ),
        "bezier-extrusion-bore" => {
            include_bytes!("../../../../fixtures/manufacturing/native/bezier-extrusion-bore.step")
        }
        "blind-pocket" => include_bytes!(
            "../../../../fixtures/geometry/retained-sources/native-parity-blind-pocket.step"
        ),
        "blind-pocket-nurbs-floor" => include_bytes!(
            "../../../../fixtures/geometry/retained-sources/native-parity-blind-pocket-nurbs-floor.step"
        ),
        _ => panic!("unknown frozen native test source: {name}"),
    };
    bytes.to_vec()
}

#[test]
fn equivalent_analytic_and_rational_sources_preserve_sections_material_and_fresh_replay() {
    let cancel = AtomicBool::new(false);
    for (name, analytic, rational, perimeter, hole_radius) in [
        (
            "box",
            BOX.to_vec(),
            native_test_source("nurbs-box"),
            60.0,
            0.0,
        ),
        (
            "cylinder",
            FULL_CYLINDER.to_vec(),
            native_test_source("nurbs-cylinder"),
            10.0 * std::f64::consts::PI,
            0.0,
        ),
        (
            "pocket",
            native_test_source("blind-pocket"),
            native_test_source("blind-pocket-nurbs-floor"),
            80.0 + 6.0 * std::f64::consts::PI,
            3.0,
        ),
    ] {
        let a = NativeScene::new(&analytic, &[RigidPoseMm::IDENTITY]);
        let b = NativeScene::new(&rational, &[RigidPoseMm::IDENTITY]);
        assert_ne!(
            a.occurrences[0].definition_id,
            b.occurrences[0].definition_id
        );
        assert_ne!(
            a.stored, b.stored,
            "equivalent geometry must not erase original provenance"
        );
        // These recipe pairs have matching physical dimensions, not merely
        // matching family labels. Compare actual sections on both sides of
        // the pocket floor; two independent chord tubes bound symmetric loss.
        let chord = spiling_contracts::geometry::SECTION_SAMPLING_TOLERANCE_MM;
        let area_tube = perimeter * chord + std::f64::consts::PI * chord * chord;
        for z in [1.0, 3.9, 4.1, 7.0] {
            let left = original_section_polygons(&a, z);
            let right = original_section_polygons(&b, z);
            assert_eq!(left.0.len(), right.0.len(), "{name} at {z}");
            assert_eq!(
                left.0
                    .iter()
                    .map(|polygon| polygon.interiors().len())
                    .sum::<usize>(),
                right
                    .0
                    .iter()
                    .map(|polygon| polygon.interiors().len())
                    .sum::<usize>(),
                "{name} at {z}"
            );
            assert!(
                left.xor(&right).unsigned_area() <= 2.0 * area_tube,
                "{name} at {z}: changed source encoding must preserve physical material"
            );
        }
        let intent = intent(false);
        let bundles = [
            compile(a.input(&intent), &cancel).unwrap(),
            compile(b.input(&intent), &cancel).unwrap(),
        ];
        assert_eq!(bundles[0].provenance.definitions, a.stored);
        assert_eq!(bundles[1].provenance.definitions, b.stored);
        let mut volumes = [0.0; 2];
        for (index, bundle) in bundles.iter().enumerate() {
            assert_single_lane_coverage(bundle);
            assert!((bundle.plan.layers.last().unwrap().z_mm - 8.0).abs() < 1e-6);
            for layer in &bundle.plan.layers {
                let expected = match name {
                    "box" => 200.0,
                    "cylinder" => 25.0 * std::f64::consts::PI,
                    _ if layer.section_z_mm > 4.0 => 400.0 - 9.0 * std::f64::consts::PI,
                    _ => 400.0,
                };
                assert!(
                    (layer.region_coverage.source_section_area_mm2 - expected).abs() <= area_tube,
                    "{name}: original-material area must agree with the separate analytic oracle"
                );
                volumes[index] += layer.region_coverage.source_section_area_mm2 * layer.height_mm;
            }
            if hole_radius > 0.0 {
                assert!(
                    bundle
                        .plan
                        .layers
                        .iter()
                        .any(|layer| (layer.z_mm - 4.0).abs() < 1e-6)
                );
            }
            visit_fresh_replayed_object_segments(bundle, |start, end| {
                if name == "cylinder" {
                    assert!(start[0].hypot(start[1]) <= 5.0 && end[0].hypot(end[1]) <= 5.0);
                } else {
                    let depth = if name == "box" { 10.0 } else { 20.0 };
                    for point in [start, end] {
                        assert!((0.0..=20.0).contains(&point[0]));
                        assert!((0.0..=depth).contains(&point[1]));
                    }
                    let layer = bundle
                        .plan
                        .layers
                        .iter()
                        .find(|layer| {
                            spiling_contracts::manufacturing::program_coordinates::project_xyz6_coordinate_mm(
                    layer.z_mm,
                )
                .unwrap()
                    == end[2]
                        })
                        .unwrap();
                    if hole_radius > 0.0 && layer.section_z_mm > 4.0 {
                        let offset = [start[0] - 10.0, start[1] - 10.0];
                        let delta = [end[0] - start[0], end[1] - start[1]];
                        let squared = delta[0] * delta[0] + delta[1] * delta[1];
                        let t = if squared == 0.0 {
                            0.0
                        } else {
                            (-(offset[0] * delta[0] + offset[1] * delta[1]) / squared)
                                .clamp(0.0, 1.0)
                        };
                        assert!(
                            (offset[0] + t * delta[0]).hypot(offset[1] + t * delta[1])
                                >= hole_radius,
                            "fresh emitted bytes must not fill the equivalently encoded native pocket"
                        );
                    }
                }
            });
        }
        assert!(
            (volumes[0] - volumes[1]).abs() <= 16.0 * area_tube,
            "{name}: representation changes cannot change scheduled native material volume"
        );
    }
}

#[test]
fn new_native_families_use_one_material_planner_and_independent_replay() {
    use spiling_contracts::geometry::SurfaceFamily;
    for (name, family, bed_translation, top) in [
        ("cone-frustum", SurfaceFamily::Cone, 0.0, 8.0),
        ("sphere-belt", SurfaceFamily::Sphere, 3.0, 6.0),
        ("full-sphere", SurfaceFamily::Sphere, 5.0, 10.0),
        ("ring-torus", SurfaceFamily::Torus, 2.0, 4.0),
        ("nurbs-box", SurfaceFamily::Nurbs, 0.0, 8.0),
        ("nurbs-cylinder", SurfaceFamily::Nurbs, 0.0, 8.0),
        ("nurbs-torus", SurfaceFamily::Nurbs, 2.0, 4.0),
        (
            "nurbs-torus-independent-parameters",
            SurfaceFamily::Nurbs,
            2.0,
            4.0,
        ),
        ("bspline-box", SurfaceFamily::BSpline, 0.0, 8.0),
    ] {
        assert_native_family_compile_and_replay(name, family, bed_translation, top, false);
    }
}

fn assert_native_family_compile_and_replay(
    name: &str,
    family: spiling_contracts::geometry::SurfaceFamily,
    bed_translation: f64,
    top: f64,
    supports: bool,
) -> crate::ManufacturingResult {
    use spiling_contracts::geometry::SurfaceFamily;
    let cancel = AtomicBool::new(false);
    let source = native_test_source(name);
    let scene = NativeScene::new(&source, &[translated(0.0, 0.0, bed_translation)]);
    let native = scene.definitions[&scene.occurrences[0].definition_id]
        .native()
        .unwrap();
    assert!(
        native
            .faces()
            .iter()
            .any(|face| face.geometry.family == family),
        "{name}"
    );
    let mut intent = intent(supports);
    intent.recipe.layer_height_mm = 0.2;
    let metadata = preflight(&scene.input(&intent), &cancel).unwrap();
    assert_eq!(
        metadata.disposition,
        PreflightDisposition::Admitted,
        "{name}: {metadata:?}"
    );
    assert!(
        metadata
            .checks
            .iter()
            .any(|check| !check.required && check.evidence == PreflightEvidence::NotEvaluated)
    );
    let bundle = compile(scene.input(&intent), &cancel)
        .unwrap_or_else(|failure| panic!("{name}: {failure:?}"));
    assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
    assert_eq!(bundle.provenance.intent, intent, "{name}");
    assert!(
        // The top resolves to the printer's Z step, not past it.
        (bundle.plan.layers.last().unwrap().z_mm - top).abs()
            <= intent.printer.motion_resolution.z_mm,
        "{name}"
    );
    let coverage = &bundle.plan.native_geometry;
    if !supports {
        assert_eq!(intent.recipe.supports, SupportPolicy::Disabled);
        assert_eq!(bundle.verification.support_deposition_segments, 0, "{name}");
    }
    assert_single_lane_coverage(&bundle);
    assert_eq!(
        coverage.skin_coverage,
        SkinCoverageScope::ScheduledMaterialDistance
    );
    assert_eq!(
        coverage.support_clearance,
        SupportClearanceScope::ContinuousTargetOuterOccupancy
    );
    if family == SurfaceFamily::Sphere {
        let surface_error = spiling_geometry::tolerant::TolerantPolicy::default().profile_mm;
        let area_bound = std::f64::consts::PI * (10.0 * surface_error + surface_error.powi(2));
        for layer in &bundle.plan.layers {
            let local_z = layer.section_z_mm - bed_translation;
            assert!(
                local_z.abs() < 5.0,
                "{name}: section must be inside the sphere"
            );
            let expected_area = std::f64::consts::PI * (25.0 - local_z.powi(2));
            assert!(
                (layer.region_coverage.source_section_area_mm2 - expected_area).abs() <= area_bound,
                "{name}, layer {}: section must retain the independent radius-5 sphere area",
                layer.index
            );
            let inner_radius = ((5.0 - surface_error).powi(2) - local_z.powi(2))
                .max(0.0)
                .sqrt();
            let outer_radius = ((5.0 + surface_error).powi(2) - local_z.powi(2)).sqrt();
            let mut extents = [[f64::INFINITY, f64::NEG_INFINITY]; 2];
            for path in layer.paths.iter().filter(|path| path.kind.is_model()) {
                for edge in path.checked_edges().unwrap() {
                    for point in edge.points_mm {
                        for axis in 0..2 {
                            extents[axis][0] =
                                extents[axis][0].min(point[axis] - edge.width_mm * 0.5);
                            extents[axis][1] =
                                extents[axis][1].max(point[axis] + edge.width_mm * 0.5);
                        }
                    }
                }
            }
            let extent_range = (inner_radius - bundle.plan.offset_tolerance_mm)
                ..=(outer_radius + bundle.plan.offset_tolerance_mm);
            for [minimum, maximum] in extents {
                assert!(
                    extent_range.contains(&(-minimum)) && extent_range.contains(&maximum),
                    "{name}, layer {} at {local_z}: complete object bead extents [{minimum}, {maximum}] must match {extent_range:?}",
                    layer.index,
                );
            }
        }
    }
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .any(|path| path.kind == DepositionKind::Perimeter)
    );
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .any(|path| matches!(
                path.kind,
                DepositionKind::BottomSkin | DepositionKind::TopSkin
            ))
    );
    let encoded = encode(&bundle);
    let reopened = reload(&encoded, &bundle.program);
    let replay = crate::verify_bundle(&reopened, &cancel).unwrap();
    assert!(replay.verified && replay.deposition_segments > 0, "{name}");
    assert!(bundle.plan.layers.iter().all(|layer| {
        (layer.region_coverage.section_area_mm2 - layer.region_coverage.source_section_area_mm2)
            .abs()
            < 1e-7
    }));
    bundle
}

#[test]
fn cone_first_and_last_layers_preserve_closed_material_and_fresh_replay() {
    let bundle = assert_native_family_compile_and_replay(
        "cone-frustum",
        spiling_contracts::geometry::SurfaceFamily::Cone,
        0.0,
        8.0,
        true,
    );
    let layers = &bundle.plan.layers;
    assert_eq!(layers.first().unwrap().lower_z_mm, 0.0);
    assert!(
        layers
            .first()
            .unwrap()
            .paths
            .iter()
            .any(|path| path.kind == DepositionKind::BottomSkin)
    );
    assert!(
        layers
            .last()
            .unwrap()
            .paths
            .iter()
            .any(|path| path.kind == DepositionKind::TopSkin)
    );
    for (index, layer) in layers.iter().enumerate() {
        assert!(0.0 < layer.height_mm && layer.height_mm <= 0.2);
        if index > 0 {
            assert_eq!(layer.lower_z_mm, layers[index - 1].z_mm);
        }
        // Independent analytic area of this frozen 5-to-3 mm, 8 mm cone.
        // Check every realized layer, including the two terminal layers,
        // against the recorded tolerant profile bound.
        let radius = 5.0 - layer.section_z_mm / 4.0;
        let expected = std::f64::consts::PI * radius * radius;
        let error = bundle.plan.native_geometry.achieved_shape_error_mm;
        let area_error = std::f64::consts::PI * (2.0 * radius * error + error * error);
        assert!(
            (layer.region_coverage.source_section_area_mm2 - expected).abs() <= area_error,
            "layer {index}: realized cone area must preserve the original radial law within its recorded bound"
        );
    }
}

#[test]
fn sphere_source_does_not_broaden_finish_certificates_and_smooth_keeps_precedence() {
    use spiling_contracts::geometry::SurfaceFamily;
    use spiling_contracts::surface::{SurfaceFinish, SurfaceLayer, SurfaceLayerId, SurfaceScope};
    let source = native_test_source("sphere-belt");
    let mut scene = NativeScene::new(&source, &[translated(0.0, 0.0, 3.0)]);
    let native = scene.definitions[&scene.occurrences[0].definition_id]
        .native()
        .unwrap();
    let face = native
        .faces()
        .iter()
        .find(|face| face.geometry.family == SurfaceFamily::Sphere)
        .unwrap();
    let face_id = face.face_id.clone();
    let definition_id = native.id().clone();
    scene.surface_overlays.layers.push(SurfaceLayer {
        layer_id: SurfaceLayerId::new(1).unwrap(),
        scope: SurfaceScope::Definition {
            definition_id: definition_id.clone(),
        },
        face_id: face_id.clone(),
        enabled: true,
        finish: SurfaceFinish::VerticalRibs {
            depth_mm: 0.06,
            pitch_mm: 1.0,
            edge_margin_mm: 1.0,
            phase_mm: 0.0,
        },
    });
    let mut intent = intent(true);
    intent.recipe.layer_height_mm = 0.2;
    let cancel = AtomicBool::new(false);
    let refused = preflight(&scene.input(&intent), &cancel).unwrap();
    assert_eq!(refused.disposition, PreflightDisposition::Refused);
    assert!(
        refused
            .checks
            .iter()
            .any(|check| check.required && check.code == "unsupported_surface")
    );
    assert_eq!(
        compile(scene.input(&intent), &cancel).unwrap_err().code,
        ManufacturingErrorCode::UnsupportedGeometry
    );
    scene.surface_overlays.layers.push(SurfaceLayer {
        layer_id: SurfaceLayerId::new(2).unwrap(),
        scope: SurfaceScope::Definition { definition_id },
        face_id,
        enabled: true,
        finish: SurfaceFinish::Smooth,
    });
    let smooth = compile(scene.input(&intent), &cancel).unwrap();
    assert_eq!(smooth.provenance.surface_overlays, scene.surface_overlays);
    assert!(smooth.verification.verified);
}

#[test]
fn spline_extrusion_bore_keeps_native_holes_through_ordinary_paths_and_reopen_replay() {
    let source = native_test_source("bezier-extrusion-bore");
    let scene = NativeScene::new(&source, &[RigidPoseMm::IDENTITY]);
    let mut intent = intent(false);
    intent.recipe.layer_height_mm = 0.2;
    let cancel = AtomicBool::new(false);
    let report = preflight(&scene.input(&intent), &cancel).unwrap();
    assert_eq!(
        report.disposition,
        PreflightDisposition::Admitted,
        "{report:?}"
    );
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
    assert!(
        (bundle.plan.layers.last().unwrap().z_mm - 8.0).abs()
            <= intent.printer.motion_resolution.z_mm
    );
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .all(|layer| layer.region_coverage.protected_hole_area_mm2 > 12.0)
    );
    for layer in &bundle.plan.layers {
        for path in &layer.paths {
            for endpoints in path.points_mm.windows(2) {
                let a = [endpoints[0][0] - 10.0, endpoints[0][1] - 5.0];
                let b = [endpoints[1][0] - 10.0, endpoints[1][1] - 5.0];
                let delta = [b[0] - a[0], b[1] - a[1]];
                let length_squared = delta[0] * delta[0] + delta[1] * delta[1];
                let t = if length_squared == 0.0 {
                    0.0
                } else {
                    (-(a[0] * delta[0] + a[1] * delta[1]) / length_squared).clamp(0.0, 1.0)
                };
                let nearest = [a[0] + t * delta[0], a[1] + t * delta[1]];
                assert!(
                    nearest[0].hypot(nearest[1]) >= 2.0 - 0.01,
                    "emitted source-object centerline crosses protected native bore"
                );
            }
        }
    }
    let reopened = reload(&encode(&bundle), &bundle.program);
    assert!(crate::verify_bundle(&reopened, &cancel).unwrap().verified);
    assert_eq!(reopened.plan.native_geometry, bundle.plan.native_geometry);
    assert_single_lane_coverage(&reopened);
}

#[test]
fn independent_mechanical_sources_preserve_native_pocket_events_and_replay() {
    let cancel = AtomicBool::new(false);
    for (name, top, pocket_floor) in [
        ("occt-tapered-fitting-mm.step", 12.0, None),
        ("occt-rounded-housing-mm.step", 10.0, Some(4.13)),
        ("occt-spline-housing-mm.step", 10.0, Some(4.13)),
        ("occt-narrow-pocket-mm.step", 6.0, Some(1.07)),
    ] {
        let source = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/geometry/independent-exporters")
                .join(name),
        )
        .unwrap();
        let scene = NativeScene::new(&source, &[RigidPoseMm::IDENTITY]);
        let mut intent = intent(false);
        intent.recipe.layer_height_mm = 0.2;
        let metadata = preflight(&scene.input(&intent), &cancel)
            .unwrap_or_else(|failure| panic!("{name}: {failure:?}"));
        assert_eq!(
            metadata.disposition,
            PreflightDisposition::Admitted,
            "{name}: {metadata:?}"
        );
        let bundle = compile(scene.input(&intent), &cancel)
            .unwrap_or_else(|failure| panic!("{name}: {failure:?}"));
        assert!(
            bundle.plan.native_geometry.achieved_shape_error_mm <= 0.1,
            "{name}"
        );
        if let Some(floor) = pocket_floor {
            // A literal source-F floor need not be a selected-G slice plane.
            // Probe ordinary material on each side; closed critical ownership
            // remains a separate geometry obligation.
            let below = bundle
                .plan
                .layers
                .iter()
                .rev()
                .find(|layer| layer.section_z_mm <= floor * 0.5)
                .expect("material below the pocket");
            let above = bundle
                .plan
                .layers
                .iter()
                .find(|layer| layer.section_z_mm >= (floor + top) * 0.5)
                .expect("material above the pocket");
            assert!(
                below.region_coverage.protected_hole_area_mm2 < 1e-5,
                "{name}"
            );
            assert!(
                above.region_coverage.protected_hole_area_mm2 > 0.1,
                "{name}"
            );
        }
        let reopened = reload(&encode(&bundle), &bundle.program);
        assert!(
            crate::verify_bundle(&reopened, &cancel).unwrap().verified,
            "{name}"
        );
    }
}

#[test]
fn blind_native_pocket_floor_remains_owned_while_ordinary_material_becomes_a_ring() {
    let cancel = AtomicBool::new(false);
    for name in ["blind-pocket", "blind-pocket-nurbs-floor"] {
        let source = native_test_source(name);
        let scene = NativeScene::new(&source, &[RigidPoseMm::IDENTITY]);
        let intent = intent(false);
        let bundle = compile(scene.input(&intent), &cancel).unwrap();
        let floor = bundle
            .plan
            .layers
            .iter()
            .position(|layer| (layer.z_mm - 4.0).abs() < 1e-6)
            .expect("native pocket floor must be a real layer boundary");
        assert!(
            (bundle.plan.layers[floor]
                .region_coverage
                .source_section_area_mm2
                - 400.0)
                .abs()
                < 0.01,
            "{name}"
        );
        assert!(
            bundle.plan.layers[floor]
                .region_coverage
                .protected_hole_area_mm2
                < 0.01,
            "{name}"
        );
        assert!(
            (bundle.plan.layers[floor + 1]
                .region_coverage
                .source_section_area_mm2
                - (400.0 - 9.0 * std::f64::consts::PI))
                .abs()
                < 0.1,
            "{name}"
        );
        assert!(
            bundle.plan.layers[floor + 1]
                .region_coverage
                .protected_hole_area_mm2
                > 28.0,
            "{name}"
        );
        assert_single_lane_coverage(&bundle);
        assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
        let reopened = reload(&encode(&bundle), &bundle.program);
        assert!(
            crate::verify_bundle(&reopened, &cancel).unwrap().verified,
            "{name}"
        );
    }
}

#[test]
fn floating_blind_native_pocket_does_not_project_its_closed_floor_down_to_bed() {
    let cancel = AtomicBool::new(false);
    for name in ["blind-pocket", "blind-pocket-nurbs-floor"] {
        let source = native_test_source(name);
        let scene = NativeScene::new(&source, &[translated(0.0, 0.0, 2.0)]);
        let bundle = compile(scene.input(&intent(true)), &cancel).unwrap();
        let inside_floor_projection = bundle
            .plan
            .layers
            .iter()
            .filter(|layer| layer.z_mm < 2.0)
            .flat_map(|layer| &layer.paths)
            .filter(|path| {
                matches!(
                    path.kind,
                    DepositionKind::Support | DepositionKind::SupportInterface
                )
            })
            .flat_map(|path| path.points_mm.windows(2))
            .any(|edge| {
                let a = [edge[0][0] - 10.0, edge[0][1] - 10.0];
                let d = [edge[1][0] - edge[0][0], edge[1][1] - edge[0][1]];
                let t =
                    (-(a[0] * d[0] + a[1] * d[1]) / (d[0] * d[0] + d[1] * d[1])).clamp(0.0, 1.0);
                (a[0] + t * d[0]).hypot(a[1] + t * d[1]) < 1.0
            });
        assert!(
            inside_floor_projection,
            "{name}: a closed pocket floor is not a bottom-open through-hole"
        );
        assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
        assert_eq!(bundle.provenance.occurrences, scene.occurrences, "{name}");
        let reopened = reload(&encode(&bundle), &bundle.program);
        assert!(
            crate::verify_bundle(&reopened, &cancel).unwrap().verified,
            "{name}"
        );
    }
}

#[test]
fn non_grid_overlapping_native_material_binds_actual_overlay_and_replays() {
    let cancel = AtomicBool::new(false);
    let dx = 10.123456789;
    let dy = 0.234567891;
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(dx, dy, 0.0)]);
    let bundle = compile(scene.input(&intent(false)), &cancel).unwrap();
    let expected = 400.0 - (20.0 - dx) * (10.0 - dy);
    for layer in &bundle.plan.layers {
        assert!((layer.region_coverage.source_section_area_mm2 - expected).abs() < 0.001);
    }
    let coverage = &bundle.plan.native_geometry;
    assert!(
        coverage.achieved_shape_error_mm > 0.0,
        "Actual common-frame overlay conversion cannot be reported as an exact zero-error source model"
    );
    assert_single_lane_coverage(&bundle);
    assert_eq!(bundle.provenance.occurrences, scene.occurrences);
    let reopened = reload(&encode(&bundle), &bundle.program);
    assert!(crate::verify_bundle(&reopened, &cancel).unwrap().verified);
}

#[test]
fn overlapping_native_boxes_and_separated_varying_cone_share_actual_union_and_fresh_replay() {
    let cancel = AtomicBool::new(false);
    let dx = 10.123456789;
    let dy = 0.234567891;
    let mut intent = intent(false);
    intent.recipe.layer_height_mm = 0.2;
    let box_union_area = 400.0 - (20.0 - dx) * (10.0 - dy);
    let cone_source = native_test_source("cone-frustum");
    for (cone_first, [cone_x, cone_y]) in [
        (false, [60.0, 0.0]),
        (true, [60.0, 0.0]),
        // True curved separation (~0.46 mm), despite overlapping raw XY AABBs.
        (false, [34.5, 13.5]),
        (true, [34.5, 13.5]),
    ] {
        // Original IDs, not just Vec order, determine native composition order.
        // In the second case the cone is already in M when the boxes overlap.
        let scene = if cone_first {
            let mut scene = NativeScene::new(&cone_source, &[translated(cone_x, cone_y, 0.0)]);
            scene.add(BOX, &[RigidPoseMm::IDENTITY, translated(dx, dy, 0.0)]);
            scene.occurrences.reverse();
            scene
        } else {
            let mut scene =
                NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(dx, dy, 0.0)]);
            scene.add(&cone_source, &[translated(cone_x, cone_y, 0.0)]);
            scene
        };
        // Genuine corpus profile (r,z)=(5,0)..(3,8); its full native tube is
        // clearly separated from the overlapping box subgroup.
        assert!(scene.definitions.values().any(|definition| {
            definition.faces().iter().any(|face| {
                face.geometry.family == spiling_contracts::geometry::SurfaceFamily::Cone
            })
        }));
        let bundle = compile(scene.input(&intent), &cancel).unwrap();
        assert_eq!(bundle.provenance.occurrences, scene.occurrences);
        assert_definition_provenance(&bundle.provenance.definitions, &scene.stored);
        assert_single_lane_coverage(&bundle);
        assert!((bundle.plan.layers.last().unwrap().z_mm - 8.0).abs() < 0.000001);
        let mut cone_source_volume = 0.0;
        let mut volume_error = 0.0;
        for layer in &bundle.plan.layers {
            // Analytic fixture oracle at the scheduled section heights.
            let radius = 5.0 - layer.section_z_mm * 0.25;
            let expected = std::f64::consts::PI * radius * radius;
            let xy_error = intent.recipe.native_shape_error_mm() * 1.25;
            let area_error = 0.01
                + 2.0 * std::f64::consts::PI * radius * xy_error
                + std::f64::consts::PI * xy_error * xy_error;
            let cone_area = layer.region_coverage.source_section_area_mm2 - box_union_area;
            assert!(
                (cone_area - expected).abs() <= area_error,
                "cone-first IDs={cone_first}, XY=({cone_x},{cone_y}), layer {}: source area must retain both boxes and the cone",
                layer.index
            );
            assert!(cone_area > 20.0);
            cone_source_volume += cone_area * layer.height_mm;
            volume_error += area_error * layer.height_mm
                + std::f64::consts::PI * layer.height_mm.powi(3) / 192.0;
        }
        let exact_cone_volume = std::f64::consts::PI * 8.0 * (25.0 + 15.0 + 9.0) / 3.0;
        assert!((cone_source_volume - exact_cone_volume).abs() <= volume_error);
        let encoded = encode(&bundle);
        let reopened = reload(&encoded, &bundle.program);
        let hash = spiling_contracts::geometry::SourceHash::from_bytes(&encoded);
        let inspection = crate::inspect_bundle(
            &reopened,
            &hash,
            VerificationOutput::ReportAndMotion,
            &cancel,
        )
        .unwrap();
        assert!(inspection.report.verified);
        let replay = inspection.replay.unwrap();
        let replay_bytes = replay.bytes.to_vec().unwrap();
        let filament_area =
            std::f64::consts::PI * (intent.recipe.filament_diameter_mm * 0.5).powi(2);
        let mut actual_volumes = [0.0f64; 3];
        let mut previous: Option<([f64; 3], f64)> = None;
        for record in replay_bytes[REPLAY_HEADER_BYTES..]
            .as_chunks::<REPLAY_RECORD_BYTES>()
            .0
        {
            let rec = ReplayRecord::decode(record);
            let end: [f64; 3] = rec.position_mm();
            let extrusion = rec.e_mm();
            if matches!(rec.kind, 1..=5 | 8) {
                let (start, prior_e) =
                    previous.expect("actual object stroke has a preceding actual endpoint");
                let volume = (extrusion - prior_e) * filament_area;
                assert!(volume > 0.0);
                // Entire actual segments in exclusive source regions, not
                // preview labels, counters or travel into another contributor.
                let source = if start[0] < 8.0 && end[0] < 8.0 {
                    Some(0)
                } else if start[0] > 22.0 && end[0] > 22.0 && start[0] < 28.0 && end[0] < 28.0 {
                    Some(1)
                } else if start[0] > cone_x + 1.0 && end[0] > cone_x + 1.0 {
                    Some(2)
                } else {
                    None
                };
                if let Some(source) = source {
                    actual_volumes[source] += volume;
                }
            }
            previous = Some((end, extrusion));
        }
        assert!(
            actual_volumes.iter().all(|volume| *volume > 10.0),
            "fresh actual deposited volume must include each original contributor: {actual_volumes:?}"
        );
    }
}

#[test]
fn overlay_lost_native_notch_is_joined_within_tolerance_not_certified() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(
        BOX,
        &[
            RigidPoseMm::IDENTITY,
            translated(20.0 + 1e-10, 0.0, 0.0),
            translated(10.0, 5.0, 0.0),
        ],
    );
    let intent = intent(false);
    assert_eq!(
        preflight(&scene.input(&intent), &cancel)
            .unwrap()
            .disposition,
        PreflightDisposition::Admitted
    );
    // The third source forces the common-frame fixed-grid union. The exact
    // path cannot certify the 1e-10 mm source-union notch between the first
    // two bodies; ADR012 joins it, far below the join tolerance, and slices
    // within tolerance without claiming a native certificate.
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    assert_eq!(
        bundle.plan.native_geometry.evidence,
        PreflightEvidence::Tolerant
    );
    assert_eq!(
        bundle.plan.native_geometry.certified_layer_count,
        bundle.plan.layers.len() as u32
    );
    assert!(bundle.verification.verified);
}

#[test]
fn previous_planner_identity_cannot_acquire_current_fresh_inspection_authority() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut bundle = compile(scene.input(&intent(false)), &cancel).unwrap();
    assert!(crate::verify_bundle(&bundle, &cancel).unwrap().verified);
    bundle.provenance.planner_version = "7".into();
    // The unchanged storage schema still admits this otherwise valid bundle.
    // Its saved report and current-coordinate program cannot certify that the
    // previous producer performed the current native geometry obligations.
    bundle.validate().unwrap();
    assert_eq!(
        crate::verify_bundle(&bundle, &cancel).unwrap_err().code,
        ManufacturingErrorCode::UnsupportedCapability
    );
    let hash = spiling_contracts::geometry::SourceHash::from_bytes(&encode(&bundle));
    for output in [
        VerificationOutput::ReportOnly,
        VerificationOutput::ReportAndMotion,
    ] {
        let failure = crate::inspect_bundle(&bundle, &hash, output, &cancel)
            .err()
            .expect("previous planner output must not receive current inspection authority");
        assert_eq!(failure.code, ManufacturingErrorCode::UnsupportedCapability);
    }
}

#[test]
fn startup_wall_handoff_preserves_fresh_complete_admission() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let run = |full: bool, release: bool| {
        let mut intent = intent(false);
        if full {
            intent.recipe.top_skin_thickness_mm = 100.0;
        }
        let input = scene.input(&intent);
        let mut geometry_work = spiling_geometry::GeometryWorkBudget::compile();
        let mut admission = preflight::admit(&input, &cancel, &mut geometry_work).unwrap();
        let mut work = 0;
        preflight::resolve_native_events(&input, &mut admission, &mut work, &cancel).unwrap();
        let mut captures = input
            .occurrences
            .iter()
            .map(|occurrence| {
                zones::capture(
                    &input,
                    &admission,
                    occurrence.occurrence_id,
                    &mut work,
                    &cancel,
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let mut schedule = scheduled_layers(&input, &mut admission, &captures, &cancel).unwrap();
        let probe = deposition_probe(
            &input,
            &captures,
            &schedule,
            AnchorProbeScope::StartupPair {
                top_mm: schedule[1].z,
            },
            &mut work,
            &cancel,
        )
        .unwrap()
        .unwrap();
        let mut support_work = support::SupportWork::default();
        let ScheduleAdmission::PrefixAdmitted(mut capture) = admit_schedule(
            &input,
            &cancel,
            &mut admission,
            &mut captures,
            &mut schedule,
            &mut work,
            &mut support_work,
            &mut tolerant::SectionStore::default(),
            Some(probe),
            None,
            &mut WallMemo::default(),
            &mut tolerant::VoidMemo::default(),
            &mut neighborhood::SurvivalMemo::default(),
            &mut cathedral::RoomsMemo::default(),
        )
        .unwrap() else {
            panic!("box startup must be admitted without refinement");
        };
        assert_eq!(capture.startup_wall.is_some(), full);
        if let Some(wall) = &capture.startup_wall {
            assert!(wall.layout.point_count() > 0);
            assert!(wall.matches(&capture.sections, &schedule));
        }
        if release {
            capture.startup_wall = None;
        }
        let ScheduleAdmission::Complete(CompletedSchedule { plan, .. }) = admit_schedule(
            &input,
            &cancel,
            &mut admission,
            &mut captures,
            &mut schedule,
            &mut work,
            &mut support_work,
            &mut tolerant::SectionStore::default(),
            None,
            Some(capture),
            &mut WallMemo::default(),
            &mut tolerant::VoidMemo::default(),
            &mut neighborhood::SurvivalMemo::default(),
            &mut cathedral::RoomsMemo::default(),
        )
        .unwrap() else {
            panic!("full admission must complete");
        };
        let mut plan = serde_json::to_value(plan).unwrap();
        plan["native_geometry"]
            .as_object_mut()
            .unwrap()
            .remove("geometry_work");
        plan
    };
    // A handed-off first wall is the ordinary first cache entry: the plan
    // equals the one rebuilt after releasing the handoff.
    run(false, false);
    assert_eq!(run(true, false), run(true, true));
}

#[test]
fn hollow_native_box_preserves_walls_skins_void_accounting_and_fresh_replay() {
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut intent = intent(false);
    intent.recipe.infill_fraction = 0.0;
    intent.recipe.perimeter_count = 2;
    // Explicit software span declaration for the original 20x10x8 source.
    intent.recipe.process.max_bridge_span_mm = 25.0;
    let cancel = AtomicBool::new(false);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    assert!(bundle.verification.verified);
    let bundle = reload(&encode(&bundle), &bundle.program);
    assert!(crate::verify_bundle(&bundle, &cancel).unwrap().verified);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|l| l.region_coverage.bottom_skin_area_mm2 > 0.0)
    );
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|l| l.region_coverage.top_skin_area_mm2 > 0.0)
    );
    let mut interior_layers = 0;
    for layer in &bundle.plan.layers {
        assert!(
            !layer
                .paths
                .iter()
                .any(|p| p.kind == DepositionKind::SparseFill)
        );
        if layer.lower_z_mm >= 2.0 && layer.z_mm <= 6.0 {
            interior_layers += 1;
            let c = &layer.region_coverage;
            assert!(c.intentional_void_area_mm2 > 0.0);
            assert!((c.intentional_void_area_mm2 - c.sparse_interior_area_mm2).abs() < 1e-8);
            assert!(layer.paths.iter().all(|p| matches!(
                p.owner,
                Some(spiling_contracts::manufacturing::DepositionOwner::Wall)
            )));
        }
    }
    assert!(interior_layers > 0);
}

#[test]
fn material_profile_native_compile_replay_and_thermal_process_mutations() {
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let mut current = decode_intent(include_bytes!(
        "../../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    current.recipe.supports = SupportPolicy::Disabled;
    let mut selection: MaterialProfileSelection = serde_json::from_slice(include_bytes!(
        "../../../../fixtures/manufacturing/material-profile-a.json"
    ))
    .unwrap();
    selection.overrides.nozzle_temperature_c = Some(210.0);
    selection.overrides.first_layer_nozzle_temperature_c = Some(215.0);
    selection.profile.deposition_limits.max_bead_width_mm = 0.46;
    selection.profile.process.max_bridge_span_mm = 25.0;
    let resolved = crate::resolve_material_profile(&current, selection).unwrap();
    let cancel = AtomicBool::new(false);
    let bundle = compile(scene.input(&resolved), &cancel).unwrap();
    assert!(crate::verify_bundle(&bundle, &cancel).unwrap().verified);
    let saved = reload(&encode(&bundle), &bundle.program);
    assert!(crate::verify_bundle(&saved, &cancel).unwrap().verified);
    assert_eq!(resolved.printer.deposition_limits.max_bead_width_mm, 0.75);
    assert!(!resolved.admits_deposition(0.5, 0.2));
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .all(|path| path
                .checked_edges()
                .unwrap()
                .all(|edge| edge.width_mm <= 0.46))
    );
    let text = bundle.program_text().unwrap();
    // The start waits at the first-layer target; the second layer sets the
    // later-layer target without waiting.
    assert!(text.contains("M109 R215"));
    assert!(text.contains("\nM104 S210\n"));
    assert!(text.contains("M106 S255"));
    for tampered in [
        text.replacen("M109 R215", "M109 R190", 1),
        text.replacen("\nM104 S210\n", "\nM104 S215\n", 1),
        text.replacen("\nM104 S210\n", "\n", 1),
        text.replacen("M106 S255", "M106 S128", 1),
        text.replacen("F1260.0", "F2100.0", 1),
    ] {
        assert_ne!(tampered, text);
        assert!(
            crate::verifier::verify(&chunks(&tampered), &bundle.plan, &resolved, &cancel).is_err()
        );
    }
}

// The same frozen sources drive the external slicer comparison. A missing
// second anchor and an excessive span must fail AFTER native event admission.
#[test]
fn frozen_bridge_component_merge_and_split_preserve_actual_replay_and_anchor_refusals() {
    let cancel = AtomicBool::new(false);
    let mut selected: ManufacturingIntent = serde_json::from_slice(include_bytes!(
        "../../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    let mut selection: spiling_contracts::manufacturing::MaterialProfileSelection =
        serde_json::from_slice(include_bytes!(
            "../../../../fixtures/manufacturing/material-profile-a.json"
        ))
        .unwrap();
    selected.recipe.infill_fraction = 1.0;
    selected.recipe.supports = SupportPolicy::Disabled;
    selected.recipe.perimeter_count = 1;
    selection.profile.process.max_bridge_span_mm = 8.0;
    selected = crate::material::resolve_material_profile(&selected, selection).unwrap();
    for (bytes, admitted) in [
        (
            include_bytes!("../../../../fixtures/manufacturing/bridges/span-2.step").as_slice(),
            true,
        ),
        (
            include_bytes!("../../../../fixtures/manufacturing/bridges/span-6.step").as_slice(),
            true,
        ),
        (
            include_bytes!("../../../../fixtures/manufacturing/bridges/span-10.step").as_slice(),
            false,
        ),
        (
            include_bytes!("../../../../fixtures/manufacturing/bridges/one-ended.step").as_slice(),
            false,
        ),
    ] {
        let scene = NativeScene::new(bytes, &[RigidPoseMm::IDENTITY]);
        let result = compile(scene.input(&selected), &cancel);
        if admitted {
            let bundle = result.unwrap();
            assert!(
                bundle
                    .plan
                    .layers
                    .iter()
                    .flat_map(|layer| &layer.paths)
                    .any(|path| path.kind == DepositionKind::Bridge)
            );
            visit_fresh_replayed_object_segments(&bundle, |_, _| {});
        } else {
            assert_overhang_reported(result);
        }
    }
    let inverted = RigidPoseMm {
        translation_mm: [0.0, 6.0, 4.0],
        rotation_xyzw: [1.0, 0.0, 0.0, 0.0],
    };
    let scene = NativeScene::new(
        include_bytes!("../../../../fixtures/manufacturing/bridges/span-6.step"),
        &[inverted],
    );
    let bundle = compile(scene.input(&selected), &cancel).unwrap();
    assert!(
        !bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .any(|path| path.kind == DepositionKind::Bridge)
    );
    visit_fresh_replayed_object_segments(&bundle, |_, _| {});
}

#[test]
fn rounded_housing_disabled_supports_refines_startup_and_replays() {
    let mut intent: ManufacturingIntent = serde_json::from_slice(include_bytes!(
        "../../../../fixtures/manufacturing/housing-ordinary.intent.json",
    ))
    .unwrap();
    intent.recipe.supports = SupportPolicy::Disabled;
    intent.recipe.process.retraction = RetractionPolicy::Disabled;
    let scene = NativeScene::new(
        include_bytes!(
            "../../../../fixtures/geometry/independent-exporters/occt-rounded-housing-mm.step"
        ),
        &[RigidPoseMm {
            translation_mm: [98.0, 100.99999999999977, 1.225587472778531e-9],
            rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
        }],
    );
    let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
    assert_eq!(bundle.verification.support_deposition_segments, 0);
    assert_single_lane_coverage(&bundle);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .all(|path| path.kind.is_model())
    );
    visit_fresh_replayed_object_segments(&bundle, |_, _| {});
}

#[test]
fn mixed_width_native_bore_keeps_fine_walls_and_rejects_missing_or_doubled_actual_work() {
    let scene = NativeScene::new(
        include_bytes!("../../../../fixtures/geometry/through-hole.step"),
        &[RigidPoseMm {
            translation_mm: [20.0, 20.0, 0.0],
            ..RigidPoseMm::IDENTITY
        }],
    );
    let intent = decode_intent(include_bytes!(
        "../../../../fixtures/manufacturing/mixed-width-interior.intent.json"
    ))
    .unwrap();
    let cancel = AtomicBool::new(false);
    let mixed = compile(scene.input(&intent), &cancel).unwrap();
    let mut primary = intent.clone();
    let JobWorkflow::FixedDualMarlin { job } = &mut primary.printer.workflow else {
        unreachable!()
    };
    job.assignments[0].interior = None;
    let reference = compile(scene.input(&primary), &cancel).unwrap();
    assert_eq!(mixed.plan.layers.len(), reference.plan.layers.len());
    let mut counts = [0usize; 2];
    for (actual, fine) in mixed.plan.layers.iter().zip(&reference.plan.layers) {
        assert_eq!(
            actual.region_coverage.protected_hole_area_mm2,
            fine.region_coverage.protected_hole_area_mm2
        );
        let walls = |layer: &PrintLayer| {
            let mut edges = layer
                .paths
                .iter()
                .filter(|p| p.owner == Some(DepositionOwner::Wall))
                .flat_map(|p| {
                    p.checked_edges().unwrap().map(|e| {
                        (
                            [
                                e.points_mm[0].map(f64::to_bits),
                                e.points_mm[1].map(f64::to_bits),
                            ],
                            e.width_mm.to_bits(),
                            p.physical_z_mm.map(f64::to_bits),
                        )
                    })
                })
                .collect::<Vec<_>>();
            edges.sort_unstable();
            edges
        };
        assert_eq!(
            walls(actual),
            walls(fine),
            "interior routing must retain fine exterior and bore construction"
        );
        for (index, layer) in [actual, fine].into_iter().enumerate() {
            counts[index] += layer
                .paths
                .iter()
                .filter(|p| matches!(p.owner, Some(DepositionOwner::Regional { .. })))
                .map(|p| p.points_mm.len() - 1)
                .sum::<usize>();
        }
    }
    assert!(
        counts[0] > 0 && counts[0] < counts[1],
        "wider generated interior must use its own pitch"
    );
    let text = mixed.program_text().unwrap();
    let line = text
        .lines()
        .find(|line| {
            (line.starts_with("G1 X2") || line.starts_with("G1 X3"))
                && line.contains(" E")
                && line.ends_with("F2280.0")
        })
        .expect("bulk-tool model move");
    let missing = text.replacen(&format!("{line}\n"), "", 1);
    let duplicate = text.replacen(line, &format!("{line}\n{line}"), 1);
    for program in [&missing, &duplicate] {
        assert!(crate::verifier::verify(&chunks(program), &mixed.plan, &intent, &cancel).is_err());
    }
    let wrong_tool = text.replacen("T1 S1", "T0 S1", 1);
    assert!(crate::verifier::verify(&chunks(&wrong_tool), &mixed.plan, &intent, &cancel).is_err());
    let mut wrong = mixed.plan.clone();
    let JobWorkflow::FixedDualMarlin { job } = &intent.printer.workflow else {
        unreachable!()
    };
    let path = wrong
        .layers
        .iter_mut()
        .flat_map(|l| &mut l.paths)
        .find(|p| job.tool_for_path(p).unwrap() == 1)
        .unwrap();
    path.width = WidthProfile::Constant {
        width_mm: intent.recipe.bead_width_mm,
    };
    assert!(
        crate::verifier::verify(&mixed.program, &wrong, &intent, &cancel).is_err(),
        "fine paths cannot be relabeled as bulk work"
    );
}

#[test]
fn mixed_tool_coarse_intervals_retain_fine_landing_and_exact_bore() {
    let scene = NativeScene::new(
        include_bytes!("../../../../fixtures/geometry/through-hole.step"),
        &[RigidPoseMm {
            translation_mm: [20.0, 20.0, 0.0],
            ..RigidPoseMm::IDENTITY
        }],
    );
    let intent = decode_intent(include_bytes!(
        "../../../../fixtures/manufacturing/mixed-width-combined.intent.json"
    ))
    .unwrap();
    let cancel = AtomicBool::new(false);
    // Qualify the grouped construction itself. Automatic selection may prefer
    // the now better-routed fine candidate; it is tested independently.
    let bundle = crate::compile_exact(
        scene.input(&intent),
        &cancel,
        &mut spiling_geometry::GeometryWorkBudget::compile(),
    )
    .unwrap();
    let time = bundle
        .verification
        .job_time
        .as_ref()
        .expect("captured time model");
    assert!(time.model_deposition_seconds > 0.0 && time.auxiliary_deposition_seconds > 0.0);
    assert!(time.travel_seconds > 0.0 && time.feeder_seconds > 0.0);
    assert_eq!(time.model_moves, bundle.verification.deposition_segments);
    for mutation in 0..5 {
        let mut corrupt = bundle.clone();
        let time = corrupt.verification.job_time.as_mut().unwrap();
        match mutation {
            0 => time.auxiliary_moves = 0,
            1 => time.model.revision = "foreign".into(),
            2 => time.travel_seconds = f64::NAN,
            3 => time.command_count = 1,
            _ => {
                time.selections_per_tool[0] += time.selections_per_tool[1];
                time.selections_per_tool[1] = 0;
            }
        }
        assert!(
            corrupt.validate().is_err(),
            "incomplete/foreign/nonfinite time evidence must reject"
        );
    }
    let bands: Vec<_> = bundle
        .plan
        .sparse_bands
        .iter()
        .filter(|band| band.disposition == SparseBandDisposition::Combined)
        .collect();
    assert!(
        !bands.is_empty(),
        "a fine-only fallback does not qualify coarse work"
    );
    assert!(bands.iter().any(|band| band.landing_aligned));
    assert_eq!(
        program_coordinates::project_xyz6_coordinate_mm(bundle.plan.layers.last().unwrap().z_mm)
            .unwrap(),
        8.0
    );
    for band in &bands {
        let first = &bundle.plan.layers[band.first_layer as usize];
        let terminal = &bundle.plan.layers[band.last_layer as usize];
        let physical = [first.lower_z_mm, terminal.z_mm];
        assert!(physical[1] - physical[0] > terminal.height_mm);
        assert!(
            terminal
                .paths
                .iter()
                .filter(|p| p.owner == band.owner)
                .all(|p| p.physical_z_mm == physical)
        );
    }
    visit_fresh_replayed_object_segments(&bundle, |_, _| {});
    let band = bands.iter().find(|band| band.landing_aligned).unwrap();
    let index = band.last_layer as usize;
    let owner = band.owner;
    let path_index = bundle.plan.layers[index]
        .paths
        .iter()
        .position(|p| p.owner == owner)
        .unwrap();
    for mutation in 0..4 {
        let mut plan = bundle.plan.clone();
        match mutation {
            0 => {
                plan.layers[index].paths.remove(path_index);
            }
            1 => {
                let path = plan.layers[index].paths[path_index].clone();
                plan.layers[index].paths.push(path);
            }
            2 => {
                plan.layers[index].paths[path_index].points_mm[0][0] += 0.01;
            }
            _ => {
                plan.layers[index].paths[path_index].physical_z_mm[0] =
                    plan.layers[index].lower_z_mm;
            }
        }
        assert!(
            plan.validate(&intent).is_err(),
            "mutation {mutation} must reject before emission"
        );
        assert!(crate::verifier::verify(&bundle.program, &plan, &intent, &cancel).is_err());
    }
    let mut future = bundle.plan.clone();
    let first = band.first_layer as usize;
    future.layers[first - 1].paths.clear();
    assert!(
        crate::verifier::verify(&bundle.program, &future, &intent, &cancel).is_err(),
        "the retained future landing must never authorize the coarse base"
    );
}

#[test]
fn mixed_tool_coarse_work_consumes_non_grid_fine_intervals_without_erasing_top() {
    let scene = NativeScene::new(
        include_bytes!("../../../../fixtures/geometry/through-hole.step"),
        &[RigidPoseMm {
            translation_mm: [20.0, 20.0, 0.0],
            ..RigidPoseMm::IDENTITY
        }],
    );
    let mut intent = decode_intent(include_bytes!(
        "../../../../fixtures/manufacturing/mixed-width-combined.intent.json"
    ))
    .unwrap();
    intent.recipe.layer_height_mm = 0.19;
    intent.recipe.layer_height_policy = LayerHeightPolicy::Preferred;
    // This is the explicit grouped-construction positive, not a speed vote.
    let bundle = crate::compile_exact(
        scene.input(&intent),
        &AtomicBool::new(false),
        &mut spiling_geometry::GeometryWorkBudget::compile(),
    )
    .unwrap();
    assert!(
        bundle
            .plan
            .sparse_bands
            .iter()
            .any(|b| b.disposition == SparseBandDisposition::Combined)
    );
    assert_eq!(
        program_coordinates::project_xyz6_coordinate_mm(bundle.plan.layers.last().unwrap().z_mm)
            .unwrap(),
        8.0
    );
    for band in bundle
        .plan
        .sparse_bands
        .iter()
        .filter(|b| b.disposition == SparseBandDisposition::Combined)
    {
        let layers = &bundle.plan.layers[band.first_layer as usize..=band.last_layer as usize];
        let sum: f64 = layers.iter().map(|l| l.z_mm - l.lower_z_mm).sum();
        let actual = layers
            .last()
            .unwrap()
            .paths
            .iter()
            .find(|p| p.owner == band.owner)
            .unwrap()
            .height_mm();
        assert!((sum - actual).abs() < 1e-14);
    }
    visit_fresh_replayed_object_segments(&bundle, |_, _| {});
}

#[test]
fn automatic_interior_retains_primary_for_slow_bulk_and_unknown_timing() {
    let scene = NativeScene::new(
        include_bytes!("../../../../fixtures/geometry/through-hole.step"),
        &[RigidPoseMm {
            translation_mm: [20.0, 20.0, 0.0],
            ..RigidPoseMm::IDENTITY
        }],
    );
    let base = decode_intent(include_bytes!(
        "../../../../fixtures/manufacturing/mixed-width-combined.intent.json"
    ))
    .unwrap();
    for unknown in [false, true] {
        let mut intent = base.clone();
        let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
            unreachable!()
        };
        if unknown {
            job.timing_model = None;
        } else {
            job.tools[1]
                .material_profile
                .as_mut()
                .unwrap()
                .selection
                .overrides
                .print_speed_mm_s = Some(1.0);
        }
        let bundle = compile(scene.input(&intent), &AtomicBool::new(false)).unwrap();
        let selection = bundle.plan.interior_selection.as_ref().unwrap();
        assert_eq!(selection.selected, InteriorStrategy::Primary);
        assert_eq!(
            selection.reason,
            if unknown {
                InteriorSelectionReason::NoTimingModel
            } else {
                InteriorSelectionReason::ObjectiveNotMet
            }
        );
        let route = bundle.verification.routing.as_ref().unwrap();
        assert_eq!(route.tools[1].model_deposition_segments, 0);
        assert!(
            route
                .tools
                .iter()
                .all(|tool| tool.waste_deposition_segments == bundle.plan.layers.len() as u32)
        );
        assert_eq!(route.selection_count, bundle.plan.routing_selection_count());
        visit_fresh_replayed_object_segments(&bundle, |_, _| {});
    }
}

fn mixed_plate(count: usize) -> (NativeScene, ManufacturingIntent) {
    let poses: Vec<_> = (0..count)
        .map(|i| RigidPoseMm {
            translation_mm: [
                20.0 + (i % 4) as f64 * 50.0,
                20.0 + (i / 4) as f64 * 25.0,
                0.0,
            ],
            ..RigidPoseMm::IDENTITY
        })
        .collect();
    let mut scene = NativeScene::new(
        include_bytes!("../../../../fixtures/geometry/through-hole.step"),
        &poses[..1],
    );
    if count > 1 {
        scene.add(
            include_bytes!("../../../../fixtures/geometry/box-mm.step"),
            &poses[1..],
        );
    }
    let mut intent = decode_intent(include_bytes!(
        "../../../../fixtures/manufacturing/mixed-width-combined.intent.json"
    ))
    .unwrap();
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    for tool in &mut job.tools {
        for point in &mut tool.waste_line_xy_mm {
            point[1] = 215.0;
        }
    }
    let template = job.assignments[0].clone();
    job.assignments = poses
        .iter()
        .enumerate()
        .map(|(i, pose)| {
            let [x, y, _] = pose.translation_mm;
            OccurrenceMaterialAssignment {
                occurrence_id: OccurrenceId::new(i as u32 + 1).unwrap(),
                work_envelope_mm: AabbMm::new(
                    [x - 2.0, y - 2.0, 0.0],
                    [x + 22.0, y + if i == 0 { 22.0 } else { 12.0 }, 8.01],
                )
                .unwrap(),
                ..template.clone()
            }
        })
        .collect();
    (scene, intent)
}

#[test]
fn two_part_mixed_plate_owns_each_width_and_qualifies_one_complete_job() {
    let (scene, intent) = mixed_plate(2);
    let cancel = AtomicBool::new(false);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    let selection = bundle.plan.interior_selection.as_ref().unwrap();
    assert_eq!(
        selection.reason,
        InteriorSelectionReason::ImprovedModeledWork
    );
    let resolved = bundle.plan.execution_intent(&intent).unwrap();
    let JobWorkflow::FixedDualMarlin { job } = &resolved.printer.workflow else {
        unreachable!()
    };
    let mut interior = [0usize; 2];
    for layer in &bundle.plan.layers {
        for path in &layer.paths {
            let owner = job.assignment_for_path(path).unwrap();
            if matches!(path.owner, Some(DepositionOwner::Regional { .. })) {
                assert_eq!(job.tool_for_path(path).unwrap(), 1);
                assert_eq!(path.width.constant_width_mm(), Some(0.6));
                interior[owner] += path.points_mm.len() - 1;
            } else {
                assert_eq!(job.tool_for_path(path).unwrap(), 0);
            }
        }
    }
    assert!(interior.iter().all(|n| *n > 0));
    assert_eq!(scene.definitions.len(), 2);
    visit_fresh_replayed_object_segments(&bundle, |_, _| {});
    let mut corrupt = bundle.plan.clone();
    let region = corrupt
        .layers
        .iter_mut()
        .find_map(|layer| layer.region_coverage.process_regions.first_mut())
        .unwrap();
    region.contributions[0].occurrence_id = if region.contributions[0].occurrence_id.get() == 1 {
        OccurrenceId::new(2).unwrap()
    } else {
        OccurrenceId::new(1).unwrap()
    };
    assert!(
        crate::verifier::verify(&bundle.program, &corrupt, &intent, &cancel).is_err(),
        "foreign regional ownership must not borrow another part's actual beads"
    );
    let mut one_pin = intent.clone();
    if let JobWorkflow::FixedDualMarlin { job } = &mut one_pin.printer.workflow {
        job.assignments[1]
            .interior
            .as_mut()
            .unwrap()
            .policy_override = Some(InteriorToolOverride {
            enabled: true,
            value: InteriorToolPolicy::PrimaryOnly,
        });
    }
    let pinned = compile(scene.input(&one_pin), &cancel).unwrap();
    let resolved = pinned.plan.execution_intent(&one_pin).unwrap();
    let JobWorkflow::FixedDualMarlin { job } = &resolved.printer.workflow else {
        unreachable!()
    };
    let mut seen = [false; 2];
    for path in pinned
        .plan
        .layers
        .iter()
        .flat_map(|l| &l.paths)
        .filter(|p| matches!(p.owner, Some(DepositionOwner::Regional { .. })))
    {
        let owner = job.assignment_for_path(path).unwrap();
        seen[owner] = true;
        assert_eq!(
            job.tool_for_path(path).unwrap(),
            if owner == 1 { 0 } else { 1 }
        );
        assert_eq!(
            path.width.constant_width_mm(),
            Some(if owner == 1 {
                one_pin.recipe.bead_width_mm
            } else {
                0.6
            })
        );
    }
    assert!(seen.into_iter().all(|v| v));
}

/// With supports disabled, ADR012 prints an unanchored overhang as other
/// slicers do and reports it, instead of refusing the part.
fn assert_overhang_reported(result: Result<ManufacturingResult, ManufacturingError>) {
    let bundle = result.expect("supports disabled prints the overhang");
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| layer.region_coverage.unsupported_overhang_mm > 0.0),
        "an unanchored overhang is reported on its layer"
    );
    assert!(bundle.verification.verified);
}

#[test]
fn tolerant_supports_keep_real_anchors_holes_and_closed_pocket_floors() {
    let cancel = AtomicBool::new(false);
    let enabled = intent(true);
    let cases = [
        (
            "bed-rooted",
            NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]),
        ),
        (
            "cantilever",
            NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(10.0, 0.0, 8.0)]),
        ),
        (
            "through-hole",
            NativeScene::new(HOLE, &[translated(0.0, 0.0, 2.0)]),
        ),
        (
            "blind-pocket",
            NativeScene::new(
                &native_test_source("blind-pocket"),
                &[translated(0.0, 0.0, 2.0)],
            ),
        ),
    ];
    for (name, scene) in cases {
        let input = scene.input(&enabled);
        let mut work = spiling_geometry::GeometryWorkBudget::compile();
        let CompletedSchedule { mut plan, .. } =
            plan_with(&input, &cancel, &mut work).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(plan.native_geometry.evidence, PreflightEvidence::Tolerant);
        crate::realization::canonicalize(&mut plan, &enabled, &cancel).unwrap();
        let program = crate::backend::emit(&plan, &enabled, &cancel).unwrap();
        let actual = crate::verifier::verify(&program, &plan, &enabled, &cancel)
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert!(actual.verified, "{name}");
        if name == "bed-rooted" {
            assert_eq!(actual.support_deposition_segments, 0);
            assert_eq!(actual.support_deposited_volume_mm3, 0.0);
            continue;
        }
        assert!(actual.support_deposition_segments > 0, "{name}");
        assert!(
            plan.layers
                .iter()
                .flat_map(|l| &l.paths)
                .any(|p| p.kind == DepositionKind::SupportInterface),
            "{name}"
        );
        if name == "through-hole" {
            for path in plan.layers.iter().flat_map(|l| &l.paths).filter(|p| {
                matches!(
                    p.kind,
                    DepositionKind::Support | DepositionKind::SupportInterface
                )
            }) {
                // The hole's walls start at the floating plate's floor
                // (z = 2): support stands under the plate up to the hole's
                // edge but never rises into the hole.
                assert!(path.physical_z_mm[1] < 2.0, "hole invaded");
            }
        }
        if name == "blind-pocket" {
            assert!(
                plan.layers
                    .iter()
                    .filter(|l| l.z_mm < 2.0)
                    .flat_map(|l| &l.paths)
                    .filter(|p| matches!(
                        p.kind,
                        DepositionKind::Support | DepositionKind::SupportInterface
                    ))
                    .flat_map(|p| p.points_mm.windows(2))
                    .any(|edge| {
                        let a = [edge[0][0] - 10.0, edge[0][1] - 10.0];
                        let d = [edge[1][0] - edge[0][0], edge[1][1] - edge[0][1]];
                        let t = (-(a[0] * d[0] + a[1] * d[1]) / (d[0] * d[0] + d[1] * d[1]))
                            .clamp(0.0, 1.0);
                        (a[0] + t * d[0]).hypot(a[1] + t * d[1]) < 1.0
                    }),
                "closed floor falsely projected to bed"
            );
        }
    }
}

#[test]
fn tolerant_structured_interiors_keep_automatic_external_supports() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(10.0, 0.0, 8.0)]);
    for policy in [
        SparseInfillPolicy::Grid,
        SparseInfillPolicy::Gyroid,
        SparseInfillPolicy::web_roof(),
    ] {
        let mut enabled = intent(true);
        // Exercise the shipping standard construction, not the region helper's
        // 0.6 mm / 0.4 mm lattice whose pitch exceeds its 6 mm bridge limit.
        enabled.recipe.bead_width_mm = 0.45;
        enabled.recipe.layer_height_mm = 0.2;
        enabled.recipe.process.max_bridge_span_mm = 10.0;
        enabled.recipe.sparse_infill = policy;
        enabled.recipe.infill_fraction = 0.15;
        let input = scene.input(&enabled);
        let mut work = spiling_geometry::GeometryWorkBudget::compile();
        let CompletedSchedule { mut plan, .. } =
            plan_with(&input, &cancel, &mut work).unwrap_or_else(|e| panic!("{policy:?}: {e:?}"));
        assert!(
            plan.layers
                .iter()
                .flat_map(|l| &l.paths)
                .any(|p| p.kind == DepositionKind::SparseFill)
        );
        crate::realization::canonicalize(&mut plan, &enabled, &cancel).unwrap();
        let program = crate::backend::emit(&plan, &enabled, &cancel).unwrap();
        let report = crate::verifier::verify(&program, &plan, &enabled, &cancel).unwrap();
        assert!(
            report.verified && report.support_deposition_segments > 0,
            "{policy:?}"
        );
    }
}

#[test]
fn an_unanchored_wall_is_carried_by_support_never_split() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let intent = intent(true);
    let template = compile(scene.input(&intent), &cancel).unwrap().plan.layers[0].clone();
    let make_schedule = || {
        (0..2)
            .map(|index| LayerElevation {
                lower_z: index as f64 * 0.4,
                z: (index + 1) as f64 * 0.4,
                sample: (index as f64 + 0.5) * 0.4,
                height: 0.4,
                course: index,
            })
            .collect::<Vec<_>>()
    };
    let initial = make_schedule();
    let allow_projection = std::cell::Cell::new(false);
    let run = |schedule: &[LayerElevation],
               step: bool,
               recipe: &PlanarPrintRecipe,
               bank: &mut support::SupportWork| {
        let mut layers = schedule
            .iter()
            .enumerate()
            .map(|(index, elevation)| {
                let offset = if step {
                    if elevation.lower_z >= 0.4 { 0.4 } else { 0.0 }
                } else {
                    0.9 * elevation.sample
                };
                let mut layer = template.clone();
                layer.index = index as u32;
                layer.hatch_course = elevation.course;
                layer.lower_z_mm = elevation.lower_z;
                layer.z_mm = elevation.z;
                layer.height_mm = elevation.height;
                layer.section_z_mm = elevation.sample;
                layer.paths = vec![DepositionPath {
                    material_domain: None,
                    kind: DepositionKind::Perimeter,
                    width: WidthProfile::Constant { width_mm: 0.6 },
                    physical_z_mm: [elevation.lower_z, elevation.z],
                    owner: Some(DepositionOwner::Wall),
                    points_mm: vec![[0.0, offset, elevation.z], [20.0, offset, elevation.z]],
                    arcs: Vec::new(),
                    exposed: false,
                    connectors: Vec::new(),
                    overhangs: Vec::new(),
                    ams_slot: None,
                }];
                layer
            })
            .collect::<Vec<_>>();
        let candidates = layers
            .iter()
            .map(|layer| layer.paths.clone())
            .collect::<Vec<_>>();
        let sections = [SectionSpan {
            start: 0,
            end: schedule.len() as u32,
            material: Arc::new(geo::MultiPolygon(vec![polygon![
                (x: -1.0, y: -1.0), (x: 21.0, y: -1.0),
                (x: 21.0, y: 2.0), (x: -1.0, y: 2.0),
            ]])),
            process_domains: Vec::new(),
            occupied: None,
            source_area_mm2: 66.0,
        }];
        let result = support::realize(
            &mut layers,
            &support::SupportInput {
                build_bounds: [[0.0; 2]; 2],
                sections: &sections,
                schedule,
                native_points: 0,
                native_owned_bytes: 0,
                recipe,
                nominal_height_mm: intent.select_layer_height().unwrap().height_mm,
                source_z_allowance_mm: 0.0,
                support_free_boxes: &[],
            },
            &mut schedule.len(),
            &cancel,
            &mut spiling_geometry::GeometryWorkBudget::compile(),
            false,
            bank,
            |index, _, _, _, _, _, _, _, _| {
                Ok(support::RasterCandidate {
                    paths: candidates[index].clone(),
                    whole_rows: Vec::new(),
                    process_interfaces: Vec::new(),
                    skin_command_fits: Vec::new(),
                    skin_bridge_domains: Vec::new(),
                })
            },
            |_, _, _, _, _, _, _| {
                if allow_projection.get() {
                    return Ok(support::ProtectedVoidSet {
                        regions: geo::MultiPolygon(Vec::new()),
                        scopes: Vec::new(),
                    });
                }
                Err(error(
                    ManufacturingErrorCode::UnsupportedGeometry,
                    "ordinary scaffold projection reached",
                ))
            },
            |_, _, _, _, _| Ok(true),
        );
        (result, layers)
    };

    // A slope and a step both go to support construction; neither asks
    // for a thinner layer.
    for step in [false, true] {
        let failure = run(
            &initial,
            step,
            &intent.recipe,
            &mut support::SupportWork::default(),
        )
        .0
        .err()
        .unwrap();
        assert!(
            failure
                .message
                .contains("ordinary scaffold projection reached")
        );
    }

    let mut disabled = intent.recipe.clone();
    disabled.supports = SupportPolicy::Disabled;
    let (outcome, layers) = run(
        &initial,
        true,
        &disabled,
        &mut support::SupportWork::default(),
    );
    assert!(matches!(
        outcome.unwrap(),
        support::SupportAdmission::Complete(None)
    ));
    assert!(layers[1].region_coverage.unsupported_overhang_mm > 0.0);

    // Too close to the bed for a support layer below the Z gap: printed
    // and reported.
    allow_projection.set(true);
    let (outcome, layers) = run(
        &initial,
        true,
        &intent.recipe,
        &mut support::SupportWork::default(),
    );
    assert!(matches!(
        outcome.unwrap(),
        support::SupportAdmission::Complete(None)
    ));
    assert!(layers[1].region_coverage.unsupported_overhang_mm > 0.0);
}

/// The defaults path: MK4S + generic PLA + standard quality, compiled and
/// independently replayed. Role speeds, the flow ceiling and minimum layer
/// time slow deposition and are reported instead of refusing; the first layer
/// is 0.2 mm at its own temperature and speed; relative E; a time estimate.
#[test]
fn default_intent_slows_to_flow_and_cooling_limits_and_reports_it() {
    use spiling_contracts::hardware::{ProjectHardwareCapture, builtin_catalog};
    let catalog = builtin_catalog().unwrap();
    let setup = catalog
        .setups
        .iter()
        .find(|s| s.id == "prusa.mk4s.04")
        .unwrap()
        .clone();
    let plate = catalog
        .plates
        .iter()
        .find(|p| p.mounting_interface == setup.model.mounting_interface)
        .unwrap()
        .clone();
    let face = plate.faces[0].key.clone();
    let selection = crate::generic_selection(&setup, "PLA").unwrap();
    let hardware = Arc::new(ProjectHardwareCapture {
        setup,
        plate,
        face,
        accessories: Vec::new(),
    });
    let intent = crate::create_default_intent(
        hardware,
        selection,
        crate::QualityPreset::Standard,
        crate::SupportChoice::Off,
    )
    .unwrap();
    assert_eq!(intent.recipe.supports, SupportPolicy::Disabled);
    assert_eq!(intent.recipe.id, "spiling.default.standard");
    // PLA's default brim waits for a narrow, tall island; the skirt is on.
    assert!(intent.recipe.skirt.is_some());
    assert_eq!(
        intent.recipe.brim.map(|b| b.placement),
        Some(BrimPlacement::NarrowTall)
    );
    let speeds = intent.recipe.role_speeds.unwrap();
    assert_eq!(speeds.outer_wall_mm_s, 170.0);
    assert_eq!(intent.recipe.first_layer_height_mm, Some(0.2));
    let scene = NativeScene::new(BOX, &[translated(100.0, 100.0, 0.0)]);
    let cancel = AtomicBool::new(false);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    let report = crate::verify_bundle(&bundle, &cancel).unwrap();
    assert!(report.verified);
    assert_eq!(bundle.plan.layers[0].z_mm, 0.2);
    // A 20x10 mm box layer takes well under PLA's 6 s minimum layer time.
    assert!(report.cooling_slowed_layers > 0, "{report:?}");
    assert!(report.minimum_cooling_scale < 1.0);
    // Sparse infill at 200 mm/s would need 17 mm3/s; PLA's ceiling is 15.
    assert!(report.flow_limited_segments > 0, "{report:?}");
    assert!(
        report
            .limitations
            .iter()
            .any(|l| l.starts_with("Speeds lowered to meet declared limits"))
    );
    let seconds = report.estimated_seconds.unwrap();
    assert!(seconds > 30.0 && seconds < 3600.0, "{seconds}");
    assert!(bundle.plan.adhesion.skirt_paths >= 1 && bundle.plan.adhesion.brim_paths == 0);
    assert!(report.adhesion_deposition_segments > 0 && report.adhesion_filament_length_mm > 0.0);
    let text = bundle.program_text().unwrap();
    assert!(text.contains("\nM83\n"));
    // First layer at 220, then 215 without waiting; fan off on layer one.
    assert!(text.contains("M109 R220"));
    assert!(text.contains("\nM104 S215\n"));
    assert_eq!(
        text.matches("M140 S60").count(),
        1,
        "PLA's bed target is unchanged"
    );
    // Outer walls at 170 mm/s exist on later layers, first-layer walls at 40.
    assert!(text.contains(" F10200.0"), "outer wall feed");
    assert!(text.contains(" F2400.0"), "first-layer feed");
    for tampered in [
        text.replacen(" F10200.0", " F10260.0", 1),
        text.replacen("\nM104 S215\n", "\n", 1),
        text.replacen("M109 R220", "M109 R215", 1),
    ] {
        assert_ne!(tampered, text);
        assert!(
            crate::verifier::verify(&chunks(&tampered), &bundle.plan, &intent, &cancel).is_err()
        );
    }
}

fn mk4s_pla_default_intent() -> ManufacturingIntent {
    use spiling_contracts::hardware::{ProjectHardwareCapture, builtin_catalog};
    let catalog = builtin_catalog().unwrap();
    let setup = catalog
        .setups
        .iter()
        .find(|s| s.id == "prusa.mk4s.04")
        .unwrap()
        .clone();
    let plate = catalog
        .plates
        .iter()
        .find(|p| p.mounting_interface == setup.model.mounting_interface)
        .unwrap()
        .clone();
    let face = plate.faces[0].key.clone();
    let selection = crate::generic_selection(&setup, "PLA").unwrap();
    let hardware = Arc::new(ProjectHardwareCapture {
        setup,
        plate,
        face,
        accessories: Vec::new(),
    });
    crate::create_default_intent(
        hardware,
        selection,
        crate::QualityPreset::Standard,
        crate::SupportChoice::Off,
    )
    .unwrap()
}

/// Skirt and brim are first-layer loops planned through the ordinary
/// pipeline, printed first (skirt, then brim), counted apart from the model
/// and independently checked: a brim over the part or a skirt inside its
/// distance refuses.
#[test]
fn skirt_and_brim_are_first_layer_non_model_loops_checked_independently() {
    let mut intent = mk4s_pla_default_intent();
    intent.recipe.brim = Some(BrimPolicy {
        width_mm: 3.0,
        separation_mm: 0.0,
        placement: BrimPlacement::Always,
    });
    let scene = NativeScene::new(BOX, &[translated(100.0, 100.0, 0.0)]);
    let cancel = AtomicBool::new(false);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    let report = crate::verify_bundle(&bundle, &cancel).unwrap();
    let plan = &bundle.plan;
    let adhesion = plan.adhesion;
    assert_eq!(adhesion.brim_islands, 1);
    assert!(adhesion.brim_paths >= 6, "{adhesion:?}");
    assert!(adhesion.skirt_paths >= 1);
    assert_eq!(
        adhesion.skirt_loops_outside_envelope + adhesion.brim_loops_outside_envelope,
        0
    );
    let first = &plan.layers[0].paths;
    let kinds: Vec<_> = first.iter().map(|p| p.kind).collect();
    let skirt = adhesion.skirt_paths as usize;
    let brim = adhesion.brim_paths as usize;
    assert!(
        kinds[..skirt].iter().all(|k| *k == DepositionKind::Skirt),
        "{kinds:?}"
    );
    assert!(
        kinds[skirt..skirt + brim]
            .iter()
            .all(|k| *k == DepositionKind::Brim)
    );
    assert!(kinds[skirt + brim..].iter().all(|k| k.is_model()));
    assert!(
        plan.layers[1..]
            .iter()
            .all(|l| l.paths.iter().all(|p| p.kind.is_model()))
    );
    let skirt_length: f64 = first[..skirt]
        .iter()
        .flat_map(|p| p.points_mm.windows(2))
        .map(|w| (w[1][0] - w[0][0]).hypot(w[1][1] - w[0][1]))
        .sum();
    assert!(skirt_length >= 100.0, "{skirt_length}");
    assert!(report.adhesion_deposition_segments > 0);
    let segments: usize = first[..skirt + brim]
        .iter()
        .map(|p| p.points_mm.len() - 1)
        .sum();
    assert_eq!(report.adhesion_deposition_segments as usize, segments);
    // Display replay records them as non-model deposition (kind 15).
    use spiling_contracts::manufacturing::{
        ManufacturingArtifactRecord, REPLAY_HEADER_BYTES, REPLAY_MEDIA_TYPE, REPLAY_RECORD_BYTES,
        ReplayDisplayDescriptor, VerificationOutput, validate_replay_display,
    };
    let bytes = encode(&bundle);
    let hash = spiling_contracts::geometry::SourceHash::from_bytes(&bytes);
    let replay =
        crate::inspect_bundle(&bundle, &hash, VerificationOutput::ReportAndMotion, &cancel)
            .unwrap()
            .replay
            .unwrap();
    let replay_bytes = replay.bytes.to_vec().unwrap();
    let kind15 = replay_bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
        .iter()
        .filter(|r| ReplayRecord::decode(r).kind == 15)
        .count();
    assert_eq!(kind15, segments);
    let replay_hash = spiling_contracts::geometry::SourceHash::from_bytes(&replay_bytes);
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
            hash,
            input_hash: bundle.provenance.input_hash.clone(),
            byte_count: bytes.len() as u32,
            summary: bundle.summary(),
            program: bundle.bundle.program.clone(),
        })
        .unwrap();
    validate_replay_display(&replay_bytes, &descriptor).unwrap();
    // No brim on this low box under the PLA default placement.
    let mut automatic = intent.clone();
    automatic.recipe.brim.as_mut().unwrap().placement = BrimPlacement::NarrowTall;
    let low = compile(scene.input(&automatic), &cancel).unwrap();
    assert_eq!(
        (low.plan.adhesion.brim_islands, low.plan.adhesion.brim_paths),
        (0, 0)
    );
    // A brim loop over the part's own wall, or a skirt pulled inside its
    // distance, is refused by the independent check of the emitted program.
    let wall = first
        .iter()
        .find(|p| p.owner == Some(DepositionOwner::Wall))
        .unwrap()
        .points_mm
        .clone();
    let mut over = plan.clone();
    over.layers[0].paths[skirt].points_mm = wall;
    // Tampered points no longer lie on their fitted arcs.
    over.layers[0].paths[skirt].arcs.clear();
    let mut inside = plan.clone();
    inside.adhesion = AdhesionSummary {
        skirt_paths: 1,
        ..adhesion
    };
    inside.layers[0].paths.drain(1..skirt);
    inside.layers[0].paths[0].arcs.clear();
    let ring = &mut inside.layers[0].paths[0].points_mm;
    let center = [110.0, 105.0];
    for p in ring.iter_mut() {
        p[0] = center[0] + (p[0] - center[0]) * 0.97;
        p[1] = center[1] + (p[1] - center[1]) * 0.97;
    }
    for (tampered, reason) in [(over, "brim bead covers part"), (inside, "skirt is closer")] {
        tampered.validate(&intent).unwrap();
        let program = crate::backend::emit(&tampered, &intent, &cancel).unwrap();
        let text = String::from_utf8(program.to_vec().unwrap()).unwrap();
        let failure =
            crate::verifier::verify(&chunks(&text), &tampered, &intent, &cancel).unwrap_err();
        assert!(failure.message.contains(reason), "{failure:?}");
    }
}

#[test]
fn native_gyroid_curves_and_bore_survive_fresh_replay_and_reject_wrong_phase() {
    let cancel = AtomicBool::new(false);
    for source in [BOX, HOLE] {
        let scene = NativeScene::new(source, &[RigidPoseMm::IDENTITY]);
        let mut intent = intent(false);
        intent.recipe.sparse_infill = SparseInfillPolicy::Gyroid;
        intent.recipe.infill_fraction = 0.15;
        intent.recipe.bead_width_mm = 0.45;
        intent.recipe.layer_height_mm = 0.2;
        intent.recipe.process.max_bridge_span_mm = 10.0;
        let result = compile(scene.input(&intent), &cancel).unwrap();
        assert!(result.verification.verified);
        assert!(
            result
                .plan
                .layers
                .iter()
                .flat_map(|l| &l.paths)
                .any(|p| p.kind == DepositionKind::SparseFill && p.points_mm.len() > 3)
        );
        visit_fresh_replayed_object_segments(&result, |_, _| {});
        let mut changed = result.plan.clone();
        let path = changed
            .layers
            .iter_mut()
            .flat_map(|l| &mut l.paths)
            .find(|p| p.kind == DepositionKind::SparseFill && p.points_mm.len() > 3)
            .unwrap();
        for point in &mut path.points_mm {
            point[1] += 0.25;
        }
        let program = crate::backend::emit(&changed, &intent, &cancel).unwrap();
        let error = crate::verifier::verify(&program, &changed, &intent, &cancel).unwrap_err();
        assert!(
            error.message.contains("Gyroid"),
            "wrong-phase curve failed for an unrelated reason: {error:?}"
        );
    }
}

#[test]
fn dimensional_compensation_and_corner_mouse_ears_verify_independently() {
    use spiling_contracts::hardware::{ProjectHardwareCapture, builtin_catalog};
    let cancel = AtomicBool::new(false);
    let catalog = builtin_catalog().unwrap();
    let setup = catalog
        .setups
        .iter()
        .find(|s| s.id == "bambulab.x1c.04")
        .expect("Bambu X1C setup")
        .clone();
    let plate = catalog
        .plates
        .iter()
        .find(|p| p.mounting_interface == setup.model.mounting_interface)
        .unwrap()
        .clone();
    let face = plate.faces[0].key.clone();
    let hardware = Arc::new(ProjectHardwareCapture {
        setup: setup.clone(),
        plate,
        face,
        accessories: Vec::new(),
    });
    // ABS + Precision: elephant's foot 0.15 mm, bore +0.10 mm, XY scale 1.006, AutoCorners mouse ears!
    let abs = crate::generic_selection(&setup, "ABS").unwrap();
    let intent = crate::material::create_default_intent_with_priority(
        hardware,
        abs,
        crate::QualityPreset::Standard,
        crate::SupportChoice::Off,
        PrintPriority::Precision,
    )
    .unwrap();
    assert_eq!(
        intent.recipe.brim.map(|b| b.placement),
        Some(BrimPlacement::AutoCorners)
    );
    assert_eq!(intent.recipe.compensation.elephant_foot_mm, 0.15);
    assert_eq!(intent.recipe.compensation.hole_compensation_mm, 0.10);
    assert!((intent.recipe.compensation.xy_scale_factor - 1.006).abs() < 1e-9);

    // Compile a real 20x10x5 mm box with ABS + Precision + AutoCorners mouse ears.
    let scene = NativeScene::new(BOX, &[translated(100.0, 100.0, 0.0)]);
    let bundle = compile(scene.input(&intent), &cancel).unwrap();
    let report = crate::verify_bundle(&bundle, &cancel).unwrap();
    assert!(report.verified);
    // Mouse ears must be planned around the 4 sharp 90° box corners and verified by adhesion verifier!
    assert!(
        bundle.plan.adhesion.brim_paths >= 4,
        "expected corner mouse ears, got {:?}",
        bundle.plan.adhesion
    );
    assert_eq!(bundle.plan.adhesion.brim_islands, 1);

    // Measure layer 0 vs layer 1 outer wall X span:
    // Layer 1 has XY shrinkage scale 1.006 -> ~20.12 - 0.45 = 19.67 mm;
    // Layer 0 additionally has -0.15 mm elephant's foot inset on both sides -> ~0.30 mm narrower than layer 1!
    let wall_span_x = |layer: &PrintLayer| -> f64 {
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        for p in layer
            .paths
            .iter()
            .filter(|p| p.owner == Some(DepositionOwner::Wall) && p.exposed)
        {
            for pt in &p.points_mm {
                min_x = min_x.min(pt[0]);
                max_x = max_x.max(pt[0]);
            }
        }
        max_x - min_x
    };
    let span_l0 = wall_span_x(&bundle.plan.layers[0]);
    let span_l1 = wall_span_x(&bundle.plan.layers[1]);
    assert!(
        (span_l1 - span_l0 - 0.30).abs() < 0.03,
        "expected layer 0 inset by 2*0.15=0.30 mm vs layer 1; got L0={span_l0:.4}, L1={span_l1:.4}"
    );
    // Verify XY 1.006 scaling expanded layer 1 beyond unscaled (20.0 - 0.45 = 19.55 mm).
    assert!(
        span_l1 > 19.62,
        "expected XY shrinkage scale > 19.62 mm, got {span_l1:.4}"
    );

    // Also test small vertical bore radial compensation on a real bored solid!
    let bore_scene = NativeScene::new(HOLE, &[translated(100.0, 100.0, 0.0)]);
    let mut base_intent = intent.clone();
    base_intent.recipe.compensation.hole_compensation_mm = 0.0;
    base_intent.recipe.compensation.xy_scale_factor = 1.0;
    let base_bundle = compile(bore_scene.input(&base_intent), &cancel).unwrap();
    let mut comp_intent = base_intent.clone();
    comp_intent.recipe.compensation.hole_compensation_mm = 0.10;
    let comp_bundle = compile(bore_scene.input(&comp_intent), &cancel).unwrap();
    assert!(
        crate::verify_bundle(&comp_bundle, &cancel)
            .unwrap()
            .verified
    );
    // Inner hole loop on layer 2 must have a strictly larger diameter after +0.10 mm bore compensation!
    let min_wall_loop_span = |layer: &PrintLayer| -> f64 {
        layer
            .paths
            .iter()
            .filter(|p| p.owner == Some(DepositionOwner::Wall) && p.exposed)
            .map(|p| {
                let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
                for pt in &p.points_mm {
                    lo = lo.min(pt[0]);
                    hi = hi.max(pt[0]);
                }
                hi - lo
            })
            .fold(f64::INFINITY, f64::min)
    };
    let base_hole = min_wall_loop_span(&base_bundle.plan.layers[2]);
    let comp_hole = min_wall_loop_span(&comp_bundle.plan.layers[2]);
    assert!(
        (comp_hole - base_hole - 0.20).abs() < 0.04,
        "expected +0.20 mm bore diameter growth, got base={base_hole:.4}, comp={comp_hole:.4}"
    );
}

#[test]
fn hardware_physics_pa_chamber_aux_fans_and_engineering_polymers_verify_independently() {
    use spiling_contracts::hardware::{ProjectHardwareCapture, builtin_catalog};
    let cancel = AtomicBool::new(false);
    let catalog = builtin_catalog().unwrap();
    let capture_for = |setup_id: &str| {
        let setup = catalog
            .setups
            .iter()
            .find(|s| s.id == setup_id)
            .unwrap()
            .clone();
        let plate = catalog
            .plates
            .iter()
            .find(|p| p.mounting_interface == setup.model.mounting_interface)
            .unwrap()
            .clone();
        let face = plate.faces[0].key.clone();
        (
            setup.clone(),
            Arc::new(ProjectHardwareCapture {
                setup,
                plate,
                face,
                accessories: Vec::new(),
            }),
        )
    };
    let scene = NativeScene::new(BOX, &[translated(100.0, 100.0, 0.0)]);

    // 1. Bambu X1E (hardened nozzle + 60°C active chamber + firmware auto PA) + PA-CF
    let (x1e_setup, x1e_hw) = capture_for("bambulab.x1e.04");
    let pacf = crate::generic_selection(&x1e_setup, "PA-CF").unwrap();
    let x1e_intent = crate::material::create_default_intent_with_priority(
        x1e_hw,
        pacf,
        crate::QualityPreset::Standard,
        crate::SupportChoice::Off,
        PrintPriority::Strength,
    )
    .unwrap();
    let x1e_bundle = compile(scene.input(&x1e_intent), &cancel).unwrap();
    assert!(crate::verify_bundle(&x1e_bundle, &cancel).unwrap().verified);
    let x1e_gcode = x1e_bundle.program_text().unwrap();
    assert!(
        x1e_gcode.contains("\nM191 S55\n"),
        "X1E PA-CF must wait for 55°C chamber"
    );
    assert!(
        x1e_gcode.contains("\nM141 S0\n"),
        "X1E PA-CF must turn chamber heater off"
    );
    assert!(
        x1e_gcode.contains("\nM106 P3 S102\n"),
        "X1E PA-CF must enable 40% exhaust filter"
    );
    assert!(
        x1e_gcode.contains("\nM106 P3 S0\n"),
        "X1E PA-CF must turn exhaust off"
    );
    assert!(
        !x1e_gcode.contains("M900 K"),
        "X1E uses firmware auto PA; must not emit M900 K"
    );

    // 2. Prusa MK4S (brass nozzle) + PA-CF must refuse clearly (no invented success)
    let (mk4s_setup, mk4s_hw) = capture_for("prusa.mk4s.04");
    let pacf_err = crate::generic_selection(&mk4s_setup, "PA-CF").unwrap_err();
    assert!(
        pacf_err.message.contains("abrasion-resistant nozzle"),
        "expected abrasion-resistant nozzle refusal, got {pacf_err:?}"
    );

    // 3. Prusa MK4S + PETG: emits M900 K0.0600, no chamber or aux fans
    let petg = crate::generic_selection(&mk4s_setup, "PETG").unwrap();
    let mk4s_intent = crate::create_default_intent(
        mk4s_hw,
        petg,
        crate::QualityPreset::Standard,
        crate::SupportChoice::Off,
    )
    .unwrap();
    let mk4s_bundle = compile(scene.input(&mk4s_intent), &cancel).unwrap();
    assert!(
        crate::verify_bundle(&mk4s_bundle, &cancel)
            .unwrap()
            .verified
    );
    let mk4s_gcode = mk4s_bundle.program_text().unwrap();
    assert!(
        mk4s_gcode.contains("\nM900 K0.0600\n"),
        "MK4S PETG must emit M900 K0.0600"
    );
    assert!(!mk4s_gcode.contains("M191") && !mk4s_gcode.contains("M106 P2"));

    // 4. Generic Klipper + PLA: emits SET_PRESSURE_ADVANCE ADVANCE=0.0400
    let (klipper_setup, klipper_hw) = capture_for("generic.klipper-cartesian.04");
    let pla = crate::generic_selection(&klipper_setup, "PLA").unwrap();
    let klipper_intent = crate::create_default_intent(
        klipper_hw,
        pla,
        crate::QualityPreset::Standard,
        crate::SupportChoice::Off,
    )
    .unwrap();
    let klipper_bundle = compile(scene.input(&klipper_intent), &cancel).unwrap();
    assert!(
        crate::verify_bundle(&klipper_bundle, &cancel)
            .unwrap()
            .verified
    );
    let klipper_gcode = klipper_bundle.program_text().unwrap();
    assert!(
        klipper_gcode.contains("\nSET_PRESSURE_ADVANCE ADVANCE=0.0400\n"),
        "Klipper PLA must emit SET_PRESSURE_ADVANCE"
    );

    // 5. Bambu X1C + PLA: enclosed passive chamber -> Aux P2 S179 + Exhaust P3 S204, no M191, no M900
    let (x1c_setup, x1c_hw) = capture_for("bambulab.x1c.04");
    let pla_x1c = crate::generic_selection(&x1c_setup, "PLA").unwrap();
    let x1c_intent = crate::create_default_intent(
        x1c_hw,
        pla_x1c,
        crate::QualityPreset::Standard,
        crate::SupportChoice::Off,
    )
    .unwrap();
    let x1c_bundle = compile(scene.input(&x1c_intent), &cancel).unwrap();
    assert!(crate::verify_bundle(&x1c_bundle, &cancel).unwrap().verified);
    let x1c_gcode = x1c_bundle.program_text().unwrap();
    assert!(x1c_gcode.contains("\nM106 P2 S179\n"));
    assert!(x1c_gcode.contains("\nM106 P3 S204\n"));
    assert!(!x1c_gcode.contains("M191") && !x1c_gcode.contains("M900 K"));
}

#[test]
fn cross_hatch_lightning_and_uniform_outer_sheen_verify_independently() {
    let cancel = AtomicBool::new(false);
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let setup = catalog.find_setup("bambulab.x1c.04").unwrap();
    let hw = Arc::new(catalog.stock_capture(setup).unwrap());
    let scene = NativeScene::new(BOX, &[translated(100.0, 100.0, 0.0)]);

    // 1. CrossHatch (Balanced default): compiles, verifies independently, strictly 45°/135°
    //    and rejects tampered horizontal SparseFill injection.
    let balanced_req = crate::DefaultIntentRequest {
        material: crate::DefaultMaterialChoice::Generic {
            polymer_family: "PLA".into(),
        },
        quality: crate::QualityPreset::Standard,
        priority: PrintPriority::Balanced,
        supports: crate::SupportChoice::Off,
        support_interface_material: None,
    };
    let balanced =
        crate::create_requested_intent(hw.clone(), &balanced_req, |_| unreachable!()).unwrap();
    assert_eq!(
        balanced.recipe.sparse_infill,
        SparseInfillPolicy::CrossHatch
    );
    let ch_bundle = compile(scene.input(&balanced), &cancel).unwrap();
    let ch_report = crate::verify_bundle(&ch_bundle, &cancel).unwrap();
    assert!(ch_report.verified, "CrossHatch must verify independently");
    let ch_sparse_paths: usize = ch_bundle
        .bundle
        .plan
        .layers
        .iter()
        .flat_map(|l| &l.paths)
        .filter(|p| p.kind == DepositionKind::SparseFill)
        .count();
    assert!(
        ch_sparse_paths > 20,
        "CrossHatch must emit sparse diagonal roads"
    );
    // Tamper check: turning a diagonal CrossHatch road into a horizontal line fails verification.
    let mut tampered = ch_bundle.clone();
    if let Some(path) = tampered
        .bundle
        .plan
        .layers
        .iter_mut()
        .flat_map(|l| &mut l.paths)
        .find(|p| {
            p.kind == DepositionKind::SparseFill
                && p.points_mm.len() >= 2
                && p.connectors.is_empty()
        })
    {
        path.points_mm[1][1] = path.points_mm[0][1];
    }
    assert!(
        crate::verify_bundle(&tampered, &cancel).is_err(),
        "tampered non-diagonal SparseFill must fail CrossHatch verification"
    );

    // 2. Lightning (Fast default): deep core layers stay hollow while roof layers keep support!
    let fast_req = crate::DefaultIntentRequest {
        priority: PrintPriority::Fast,
        ..balanced_req.clone()
    };
    let fast = crate::create_requested_intent(hw.clone(), &fast_req, |_| unreachable!()).unwrap();
    assert_eq!(fast.recipe.sparse_infill, SparseInfillPolicy::Lightning);
    let lt_bundle = compile(scene.input(&fast), &cancel).unwrap();
    assert!(
        crate::verify_bundle(&lt_bundle, &cancel).unwrap().verified,
        "Lightning must verify independently"
    );
    let lt_sparse_paths: usize = lt_bundle
        .bundle
        .plan
        .layers
        .iter()
        .flat_map(|l| &l.paths)
        .filter(|p| p.kind == DepositionKind::SparseFill)
        .count();
    assert!(
        lt_sparse_paths < ch_sparse_paths,
        "Lightning ({lt_sparse_paths}) must emit fewer sparse roads than full CrossHatch ({ch_sparse_paths})"
    );

    // 3. Auto-Uniform Outer Sheen (Surface default): compiles & verifies independently on a
    //    tapered frustum where upper layers slow down for minimum layer time.
    let mut surface_req = balanced_req;
    surface_req.priority = PrintPriority::Surface;
    let mut surface = crate::create_requested_intent(hw, &surface_req, |_| unreachable!()).unwrap();
    assert!(surface.recipe.top_surface.uniform_outer_sheen);
    surface.recipe.process.minimum_layer_time_s = 6.0;
    let frustum_bytes =
        include_bytes!("../../../../fixtures/manufacturing/native/source-cone-frustum.step");
    let frustum = NativeScene::new(frustum_bytes, &[translated(100.0, 100.0, 0.0)]);
    let sheen_bundle = compile(frustum.input(&surface), &cancel).unwrap();
    assert!(
        crate::verify_bundle(&sheen_bundle, &cancel)
            .unwrap()
            .verified,
        "Uniform outer sheen must verify independently on tapered geometry"
    );
    let cap = speeds::uniform_outer_wall_cap_mm_s(&surface, &sheen_bundle.bundle.plan).unwrap();
    assert!(
        cap.is_some(),
        "tapered frustum with 6s minimum_layer_time_s must engage uniform outer sheen cap"
    );
}

#[test]
fn zero_gap_dissimilar_ams_flush_into_infill_and_model_resting_trees_verify_independently() {
    let cancel = AtomicBool::new(false);
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let setup = catalog.find_setup("bambulab.x1c.04").unwrap();
    let hw = Arc::new(catalog.stock_capture(setup).unwrap());

    // 1. Dissimilar PLA body + PETG interface on Bambu X1C automatically selects
    //    z_gap_mm == 0.0 and enables flush_into_infill + flush_into_support.
    let req = crate::DefaultIntentRequest {
        material: crate::DefaultMaterialChoice::Generic {
            polymer_family: "PLA".into(),
        },
        quality: crate::QualityPreset::Standard,
        priority: PrintPriority::Balanced,
        supports: crate::SupportChoice::Automatic,
        support_interface_material: Some(crate::DefaultMaterialChoice::Generic {
            polymer_family: "PETG".into(),
        }),
    };
    let ams_intent = crate::create_requested_intent(hw.clone(), &req, |_| unreachable!()).unwrap();
    let SupportPolicy::Breakaway { z_gap_mm, .. } = ams_intent.recipe.supports else {
        panic!("expected breakaway support policy");
    };
    assert_eq!(
        z_gap_mm, 0.0,
        "dissimilar PLA/PETG AMS interface must default to zero Z gap"
    );
    let JobWorkflow::CompleteMarlin { job } = &ams_intent.printer.workflow else {
        panic!("expected CompleteMarlin workflow");
    };
    let ams = job.bambu_ams().expect("expected Bambu AMS");
    assert!(ams.has_dissimilar_support_interface());
    assert!(ams.flush_into_infill);
    assert!(ams.flush_into_support);

    // 2. Same-material breakaway with z_gap_mm == 0.0 must be refused (no invented success).
    let same_req = crate::DefaultIntentRequest {
        support_interface_material: None,
        ..req.clone()
    };
    let mut same_intent =
        crate::create_requested_intent(hw, &same_req, |_| unreachable!()).unwrap();
    if let SupportPolicy::Breakaway { z_gap_mm, .. } = &mut same_intent.recipe.supports {
        *z_gap_mm = 0.0;
    }
    assert!(
        same_intent.validate().is_err(),
        "same-material breakaway support with z_gap_mm == 0.0 must be refused"
    );

    // 3. Compile & independently verify on a real cantilever overhang at z = 8.0 mm
    //    with zero-gap dissimilar AMS release + flush-into-infill/support + trees!
    let scene = NativeScene::new(
        BOX,
        &[translated(100.0, 100.0, 0.0), translated(110.0, 100.0, 8.0)],
    );
    let bundle = compile(scene.input(&ams_intent), &cancel).unwrap();
    let report = crate::verify_bundle(&bundle, &cancel).unwrap();
    assert!(
        report.verified,
        "zero-gap dissimilar AMS + support must verify independently"
    );
    let iface_top = bundle
        .bundle
        .plan
        .layers
        .iter()
        .filter(|l| {
            l.paths
                .iter()
                .any(|p| p.kind == DepositionKind::SupportInterface)
        })
        .map(|l| l.z_mm)
        .fold(0.0_f64, f64::max);
    assert!(
        (iface_top - 8.0).abs() <= 1e-6,
        "zero-gap dissimilar interface must touch z = 8.0 mm underside directly, got {iface_top}"
    );
    let ams_summary = report.ams.as_ref().expect("AMS summary must be reported");
    assert!(
        ams_summary.change_count >= 2,
        "expected AMS switches for PETG interface layers, got {}",
        ams_summary.change_count
    );

    // 4. Compare chute flush length with flush_into_infill/support ON vs OFF:
    //    turning flush_into_infill/support off must produce >= chute flush filament.
    let mut no_flush_intent = ams_intent.clone();
    if let JobWorkflow::CompleteMarlin { job } = &mut no_flush_intent.printer.workflow
        && let Some(DeliveryPackage::BambuGcode3mf {
            ams: Some(ams_cfg), ..
        }) = &mut job.delivery
    {
        ams_cfg.flush_into_infill = false;
        ams_cfg.flush_into_support = false;
    }
    let no_flush_bundle = compile(scene.input(&no_flush_intent), &cancel).unwrap();
    let no_flush_report = crate::verify_bundle(&no_flush_bundle, &cancel).unwrap();
    assert!(no_flush_report.verified);
    let flush_with: f64 = ams_summary
        .slots
        .iter()
        .map(|s| s.flush_filament_length_mm)
        .sum();
    let flush_without: f64 = no_flush_report
        .ams
        .as_ref()
        .unwrap()
        .slots
        .iter()
        .map(|s| s.flush_filament_length_mm)
        .sum();
    assert!(
        flush_with <= flush_without + 1e-6,
        "flush-into-infill/support ({flush_with:.2} mm) must not exceed full chute flush ({flush_without:.2} mm)"
    );
    // 5. CrossHatch straight diagonal ribs on vertical box layers must NOT emit
    //    spurious interior overhang demands.
    for layer in bundle
        .bundle
        .plan
        .layers
        .iter()
        .filter(|l| l.index >= 10 && l.index <= 39)
    {
        assert!(
            layer.region_coverage.unsupported_overhang_mm <= 1e-6,
            "CrossHatch interior layer {} emitted spurious unsupported_overhang_mm = {}",
            layer.index,
            layer.region_coverage.unsupported_overhang_mm
        );
    }
    // 6. On AMS switch layers with flush_into_infill/support enabled, absorbing
    //    SparseFill/Support paths of slot 0 must be scheduled BEFORE exposed
    //    outer walls of slot 0 so transition pigment never bleeds onto outer walls.
    let mut verified_switch_order = false;
    for layer in &bundle.bundle.plan.layers {
        let has_iface = layer
            .paths
            .iter()
            .any(|p| p.kind == DepositionKind::SupportInterface);
        if !has_iface {
            continue;
        }
        let last_absorber = layer
            .paths
            .iter()
            .enumerate()
            .filter(|(_, p)| matches!(p.kind, DepositionKind::SparseFill | DepositionKind::Support))
            .map(|(i, _)| i)
            .max();
        let first_outer_wall = layer
            .paths
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind == DepositionKind::Perimeter && p.exposed)
            .map(|(i, _)| i)
            .min();
        if let (Some(abs_idx), Some(wall_idx)) = (last_absorber, first_outer_wall) {
            assert!(
                abs_idx < wall_idx,
                "AMS switch layer {} scheduled outer wall ({wall_idx}) before absorbing infill/support ({abs_idx})",
                layer.index
            );
            verified_switch_order = true;
        }
    }
    assert!(
        verified_switch_order,
        "expected at least one AMS switch layer with both absorbing infill/support and outer walls"
    );
}

#[test]
fn semantic_face_rules_bore_fit_cosmetic_no_seam_iron_top_reinforce_and_support_free() {
    use spiling_contracts::geometry::AnalyticSurfaceDescription;
    let cancel = AtomicBool::new(false);
    let through_hole_bytes = include_bytes!("../../../../fixtures/geometry/through-hole.step");
    let hole_scene = NativeScene::new(through_hole_bytes, &[translated(10.0, 10.0, 0.0)]);
    let occ_id = hole_scene.occurrences[0].occurrence_id;
    let def = hole_scene
        .definitions
        .values()
        .next()
        .expect("through-hole definition");

    let bore_face = def
        .faces()
        .iter()
        .find(|f| {
            matches!(
                &f.geometry.analytic,
                Some(AnalyticSurfaceDescription::Cylinder { axis_direction, .. })
                    if axis_direction[2].abs() >= 0.995
            )
        })
        .expect("through-hole must have a vertical cylindrical bore face");
    let top_face = def
        .faces()
        .iter()
        .find(|f| {
            matches!(
                &f.geometry.analytic,
                Some(AnalyticSurfaceDescription::Plane { normal, .. })
                    if (if f.orientation { normal[2] } else { -normal[2] }) >= 0.995
            )
        })
        .expect("through-hole must have an upward-facing top planar face");
    let side_face = def
        .faces()
        .iter()
        .find(|f| {
            matches!(
                &f.geometry.analytic,
                Some(AnalyticSurfaceDescription::Plane { normal, .. })
                    if normal[0].hypot(normal[1]) >= 0.99
            )
        })
        .expect("through-hole must have a vertical side planar face");

    let mut base_intent = intent(false);
    base_intent.recipe.top_surface.ironing = None;
    base_intent.recipe.compensation = DimensionalCompensation::default();
    let base_bundle = compile(hole_scene.input(&base_intent), &cancel).unwrap();
    let base_report = crate::verify_bundle(&base_bundle, &cancel).unwrap();
    assert!(base_report.verified);
    let base_perims: usize = base_bundle.bundle.plan.layers[2]
        .paths
        .iter()
        .filter(|p| p.kind == DepositionKind::Perimeter)
        .count();
    let base_ironing: usize = base_bundle
        .bundle
        .plan
        .layers
        .iter()
        .flat_map(|l| &l.paths)
        .filter(|p| p.kind == DepositionKind::Ironing)
        .count();
    assert_eq!(base_ironing, 0);

    // Apply BoreFit (Clearance), CosmeticNoSeam, IronTop, and Reinforce (+2 walls).
    let mut ruled_intent = base_intent.clone();
    ruled_intent.recipe.face_rules = vec![
        SemanticFaceRule {
            occurrence_id: occ_id,
            face_id: bore_face.face_id.clone(),
            kind: FaceRuleKind::BoreFit {
                class: BoreFitClass::Clearance,
            },
        },
        SemanticFaceRule {
            occurrence_id: occ_id,
            face_id: side_face.face_id.clone(),
            kind: FaceRuleKind::CosmeticNoSeam,
        },
        SemanticFaceRule {
            occurrence_id: occ_id,
            face_id: top_face.face_id.clone(),
            kind: FaceRuleKind::IronTop,
        },
        SemanticFaceRule {
            occurrence_id: occ_id,
            face_id: bore_face.face_id.clone(),
            kind: FaceRuleKind::Reinforce {
                extra_perimeters: 2,
            },
        },
    ];
    let ruled_bundle = compile(hole_scene.input(&ruled_intent), &cancel).unwrap();
    let ruled_report = crate::verify_bundle(&ruled_bundle, &cancel).unwrap();
    assert!(
        ruled_report.verified,
        "semantic face rules must verify independently"
    );
    assert!(
        !ruled_bundle
            .bundle
            .plan
            .resolved_seam_avoid_zones
            .is_empty(),
        "CosmeticNoSeam must resolve a localized seam-avoidance zone"
    );
    let ruled_ironing: usize = ruled_bundle
        .bundle
        .plan
        .layers
        .iter()
        .flat_map(|l| &l.paths)
        .filter(|p| p.kind == DepositionKind::Ironing)
        .count();
    assert!(
        ruled_ironing > 0,
        "IronTop face rule must emit verified ironing paths even with global ironing off"
    );
    let ruled_perims: usize = ruled_bundle.bundle.plan.layers[2]
        .paths
        .iter()
        .filter(|p| p.kind == DepositionKind::Perimeter)
        .count();
    assert!(
        ruled_perims > base_perims,
        "Reinforce(+2) must increase perimeter wall loops ({ruled_perims} vs {base_perims})"
    );
    // BoreFit::Clearance (+0.15 mm radial) must shrink net solid area on bore layers.
    assert!(
        ruled_bundle.bundle.plan.layers[2]
            .region_coverage
            .source_section_area_mm2
            < base_bundle.bundle.plan.layers[2]
                .region_coverage
                .source_section_area_mm2
                - 0.1,
        "BoreFit::Clearance must enlarge the vertical bore opening"
    );

    // SupportFree on a cantilevered underside excludes support under that face
    // without failing compilation, and honestly reports the resulting unheld overhang.
    let cant_scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY, translated(10.0, 0.0, 8.0)]);
    let cant_occ = cant_scene.occurrences[1].occurrence_id;
    let cant_def = cant_scene.definitions.values().next().unwrap();
    let bottom_face = cant_def
        .faces()
        .iter()
        .find(|f| {
            matches!(
                &f.geometry.analytic,
                Some(AnalyticSurfaceDescription::Plane { normal, .. })
                    if (if f.orientation { normal[2] } else { -normal[2] }) <= -0.995
            )
        })
        .expect("box must have a downward-facing bottom face");
    let mut sf_intent = intent(true);
    sf_intent.recipe.face_rules = vec![SemanticFaceRule {
        occurrence_id: cant_occ,
        face_id: bottom_face.face_id.clone(),
        kind: FaceRuleKind::SupportFree,
    }];
    let sf_bundle = compile(cant_scene.input(&sf_intent), &cancel)
        .expect("SupportFree rule must exclude support under the marked face without failing");
    assert!(
        crate::verify_bundle(&sf_bundle, &cancel).unwrap().verified,
        "plan with SupportFree exclusion must independently verify"
    );
    let any_support_under_face = sf_bundle.bundle.plan.layers.iter().any(|layer| {
        layer.z_mm <= 8.05
            && layer.z_mm >= 6.5
            && layer.paths.iter().any(|p| {
                matches!(
                    p.kind,
                    DepositionKind::Support | DepositionKind::SupportInterface
                ) && p
                    .points_mm
                    .iter()
                    .any(|pt| pt[0] >= 10.0 && pt[0] <= 30.0 && pt[1] >= 0.0 && pt[1] <= 12.0)
            })
    });
    assert!(
        !any_support_under_face,
        "SupportFree must exclude all support/interface beads under the marked face"
    );
    assert!(
        sf_bundle
            .bundle
            .plan
            .layers
            .iter()
            .any(|layer| layer.region_coverage.unsupported_overhang_mm > 0.0),
        "SupportFree exclusion must still report the resulting unheld overhang honestly"
    );

    // Localization checks on a multi-occurrence plate (box-mm.step is 20x12x8 mm):
    // Occ 0 at (0, 0, 0) [z=0..8], Occ 1 at (40, 0, 0) [z=0..8], Occ 2 at (40, 0, 8) [z=8..16].
    let multi_scene = NativeScene::new(
        BOX,
        &[
            translated(0.0, 0.0, 0.0),
            translated(40.0, 0.0, 0.0),
            translated(40.0, 0.0, 8.0),
        ],
    );
    let box_def = multi_scene.definitions.values().next().unwrap();
    let box_top = box_def
        .faces()
        .iter()
        .find(|f| {
            matches!(
                &f.geometry.analytic,
                Some(AnalyticSurfaceDescription::Plane { normal, .. })
                    if (if f.orientation { normal[2] } else { -normal[2] }) >= 0.995
            )
        })
        .expect("box top face");
    let box_pos_x = box_def
        .faces()
        .iter()
        .find(|f| {
            matches!(
                &f.geometry.analytic,
                Some(AnalyticSurfaceDescription::Plane { normal, .. })
                    if (if f.orientation { normal[0] } else { -normal[0] }) >= 0.995
            )
        })
        .expect("box +X face");
    let box_neg_x = box_def
        .faces()
        .iter()
        .find(|f| {
            matches!(
                &f.geometry.analytic,
                Some(AnalyticSurfaceDescription::Plane { normal, .. })
                    if (if f.orientation { normal[0] } else { -normal[0] }) <= -0.995
            )
        })
        .expect("box -X face");

    // 1. IronTop on Occ 0 (x in 0..10) must iron ONLY Occ 0, not Occ 1/2 (x in 40..50).
    // 2. Reinforce(+2) on Occ 0 (z in 0..10) must reinforce layers inside z=0..10, NOT layers above z=12.
    // 3. Opposite CosmeticNoSeam (+X and -X) on Occ 0 must resolve a perpendicular non-zero seam vector.
    let mut loc_intent = intent(false);
    loc_intent.recipe.top_surface.ironing = None;
    loc_intent.recipe.face_rules = vec![
        SemanticFaceRule {
            occurrence_id: multi_scene.occurrences[0].occurrence_id,
            face_id: box_top.face_id.clone(),
            kind: FaceRuleKind::IronTop,
        },
        SemanticFaceRule {
            occurrence_id: multi_scene.occurrences[0].occurrence_id,
            face_id: box_pos_x.face_id.clone(),
            kind: FaceRuleKind::Reinforce {
                extra_perimeters: 2,
            },
        },
        SemanticFaceRule {
            occurrence_id: multi_scene.occurrences[0].occurrence_id,
            face_id: box_pos_x.face_id.clone(),
            kind: FaceRuleKind::CosmeticNoSeam,
        },
        SemanticFaceRule {
            occurrence_id: multi_scene.occurrences[0].occurrence_id,
            face_id: box_neg_x.face_id.clone(),
            kind: FaceRuleKind::CosmeticNoSeam,
        },
    ];
    let loc_bundle = compile(multi_scene.input(&loc_intent), &cancel).unwrap();
    assert!(crate::verify_bundle(&loc_bundle, &cancel).unwrap().verified);

    let ironing_paths: Vec<&DepositionPath> = loc_bundle
        .bundle
        .plan
        .layers
        .iter()
        .flat_map(|l| &l.paths)
        .filter(|p| p.kind == DepositionKind::Ironing)
        .collect();
    assert!(
        !ironing_paths.is_empty(),
        "IronTop on Occ 0 must emit ironing paths"
    );
    assert!(
        ironing_paths
            .iter()
            .all(|p| p.points_mm.iter().all(|pt| pt[0] <= 22.0)),
        "IronTop must stay localized to Occ 0's XY footprint (never spilling onto Occ 1/2 at x=40..60)"
    );

    let lower_layer = loc_bundle
        .bundle
        .plan
        .layers
        .iter()
        .find(|l| (l.z_mm - 4.0).abs() < 0.3)
        .unwrap();
    let lower_layer_occ0_perims = lower_layer
        .paths
        .iter()
        .filter(|p| p.kind == DepositionKind::Perimeter && p.points_mm[0][0] <= 25.0)
        .count();
    let lower_layer_occ1_perims = lower_layer
        .paths
        .iter()
        .filter(|p| p.kind == DepositionKind::Perimeter && p.points_mm[0][0] >= 35.0)
        .count();
    let upper_layer_perims = loc_bundle
        .bundle
        .plan
        .layers
        .iter()
        .find(|l| (l.z_mm - 12.0).abs() < 0.3)
        .unwrap()
        .paths
        .iter()
        .filter(|p| p.kind == DepositionKind::Perimeter)
        .count();
    assert!(
        lower_layer_occ0_perims > upper_layer_perims,
        "Reinforce(+2) on Occ 0 (z=0..8) must not leak extra perimeters onto z=12 ({lower_layer_occ0_perims} vs {upper_layer_perims})"
    );
    assert_eq!(
        lower_layer_occ1_perims, upper_layer_perims,
        "Reinforce(+2) on Occ 0 must stay localized to Occ 0's XY island and not leak onto Occ 1 at z=4.0 ({lower_layer_occ1_perims} vs {upper_layer_perims})"
    );

    // Opposite +X/-X CosmeticNoSeam zones on Occ 0 must not cancel to None.
    let occ0_loop = [
        [0.0, 0.0, 4.0],
        [20.0, 0.0, 4.0],
        [20.0, 12.0, 4.0],
        [0.0, 12.0, 4.0],
        [0.0, 0.0, 4.0],
    ];
    let resolved_dir = resolve_loop_seam_avoid_xy(
        &loc_bundle.bundle.plan.resolved_seam_avoid_zones,
        3.8,
        4.0,
        &occ0_loop,
    );
    assert!(
        resolved_dir.is_some_and(|d| d[1] > 0.9),
        "opposite +X/-X cosmetic faces must resolve perpendicular rear +Y seam direction, got {resolved_dir:?}"
    );
    let occ1_loop = [
        [40.0, 0.0, 4.0],
        [60.0, 0.0, 4.0],
        [60.0, 12.0, 4.0],
        [40.0, 12.0, 4.0],
        [40.0, 0.0, 4.0],
    ];
    assert!(
        resolve_loop_seam_avoid_xy(
            &loc_bundle.bundle.plan.resolved_seam_avoid_zones,
            3.8,
            4.0,
            &occ1_loop,
        )
        .is_none(),
        "CosmeticNoSeam on Occ 0 must not affect Occ 1's seam direction"
    );

    // SupportFree on a bed-resting face or an unrelated occurrence at the same Z must NOT falsely trigger.
    let safe_sf_scene = NativeScene::new(
        BOX,
        &[
            RigidPoseMm::IDENTITY,
            translated(10.0, 0.0, 8.0),
            translated(40.0, 0.0, 0.0),
            translated(40.0, 0.0, 8.0), // rests squarely on Occ 2, needs NO support
        ],
    );
    let mut safe_sf_intent = intent(true);
    safe_sf_intent.recipe.face_rules = vec![SemanticFaceRule {
        occurrence_id: safe_sf_scene.occurrences[3].occurrence_id,
        face_id: bottom_face.face_id.clone(),
        kind: FaceRuleKind::SupportFree,
    }];
    let safe_sf_bundle = compile(safe_sf_scene.input(&safe_sf_intent), &cancel).expect(
        "SupportFree on a supported face at z=8 must not conflict with overhang support at x=10",
    );
    assert!(
        crate::verify_bundle(&safe_sf_bundle, &cancel)
            .unwrap()
            .verified
    );
}

#[test]
fn multi_color_bambu_ams_occurrence_slots_emit_and_verify_independently() {
    use spiling_contracts::hardware::{ProjectHardwareCapture, builtin_catalog};
    let cancel = AtomicBool::new(false);
    // Two separated boxes on a Bambu Lab A1 plate, assigned to AMS slot 0 and slot 1.
    let scene = NativeScene::new(
        BOX,
        &[translated(60.0, 60.0, 0.0), translated(120.0, 60.0, 0.0)],
    );
    let occ1 = scene.occurrences[1].occurrence_id;
    let catalog = builtin_catalog().unwrap();
    let setup = catalog.find_setup("bambulab.a1.04").unwrap().clone();
    let plate = catalog
        .plates
        .iter()
        .find(|p| p.mounting_interface == setup.model.mounting_interface)
        .unwrap()
        .clone();
    let face = plate.faces[0].key.clone();
    let selection = crate::generic_selection(&setup, "PLA").unwrap();
    let hardware = Arc::new(ProjectHardwareCapture {
        setup,
        plate,
        face,
        accessories: Vec::new(),
    });
    let occupied_xy = [([60.0, 60.0], [80.0, 72.0]), ([120.0, 60.0], [140.0, 72.0])];
    let base = crate::create_default_intent(
        hardware,
        selection,
        crate::QualityPreset::Standard,
        crate::SupportChoice::Off,
    )
    .unwrap();
    let intent = crate::set_bambu_ams_occurrence_slot(&base, occ1, 1, None, &occupied_xy)
        .expect("configuring multi-color AMS slot 1 on occurrence 1 must succeed");
    let compiled = compile(scene.input(&intent), &cancel).expect("multi-color AMS compile");
    let report = crate::verify_bundle(&compiled, &cancel).expect("multi-color AMS verify");
    assert!(report.verified, "multi-color AMS program must verify");
    let ams_report = report
        .ams
        .as_ref()
        .expect("verified Bambu AMS job must include independent AMS report");
    assert!(
        ams_report.change_count > 0,
        "multi-color plate must execute mid-print M620/M621 AMS switches"
    );
    assert!(
        ams_report.slots.len() >= 2
            && ams_report.slots[0].used_for_object
            && ams_report.slots[1].used_for_object
            && ams_report.slots[0].model_filament_length_mm > 0.0
            && ams_report.slots[1].model_filament_length_mm > 0.0,
        "both slot 0 and slot 1 must have verified model extrusion: {:?}",
        ams_report.slots
    );
}

#[test]
fn build_plate_only_restricts_support_roots_to_bed_and_verifies() {
    let cancel = AtomicBool::new(false);
    // Build a stepped part where an upper overhang sits directly above a wide lower shelf:
    // Occ 0: wide base (0..20, 0..12, z=0..8), Occ 1: narrow pillar (0..20, 0..12, z=8..16 shifted X=-10 so only x=0..10 overlaps? Better:
    // Occ 0 at (0,0,0) [x=0..20, z=0..8], Occ 1 at (0,0,8) [x=0..20, z=8..16], Occ 2 at (0,0,16) [x=0..20, z=16..24] —
    // Place Occ 0 at (0,0,0), Occ 1 at (20,0,0) -> wide bed base x=0..40, z=0..8;
    // Occ 2 at (0,0,8) -> pillar x=0..20, z=8..16;
    // Occ 3 at (15,0,16) -> overhang over Occ 1's top at z=8 (x=20..35, z=16..24).
    let scene = NativeScene::new(
        BOX,
        &[
            translated(0.0, 0.0, 0.0),
            translated(20.0, 0.0, 0.0),
            translated(0.0, 0.0, 8.0),
            translated(15.0, 0.0, 16.0),
        ],
    );
    let mut part_rooted_intent = intent(true);
    let part_rooted = compile(scene.input(&part_rooted_intent), &cancel).unwrap();
    assert!(
        crate::verify_bundle(&part_rooted, &cancel)
            .unwrap()
            .verified
    );
    let part_rooted_support_paths: usize = part_rooted
        .bundle
        .plan
        .layers
        .iter()
        .filter(|l| l.z_mm > 8.1 && l.z_mm < 16.0)
        .flat_map(|l| &l.paths)
        .filter(|p| {
            matches!(
                p.kind,
                DepositionKind::Support | DepositionKind::SupportInterface
            ) && p.points_mm.iter().any(|pt| pt[0] > 21.0 && pt[0] < 34.0)
        })
        .count();
    assert!(
        part_rooted_support_paths > 0,
        "default supports should root on the lower shelf (z=8..16)"
    );

    if let SupportPolicy::Breakaway {
        build_plate_only, ..
    } = &mut part_rooted_intent.recipe.supports
    {
        *build_plate_only = true;
    }
    let bed_only = compile(scene.input(&part_rooted_intent), &cancel).unwrap();
    assert!(
        crate::verify_bundle(&bed_only, &cancel).unwrap().verified,
        "build_plate_only plan must pass independent verifier enforcement"
    );
    let bed_only_part_rooted_paths: usize = bed_only
        .bundle
        .plan
        .layers
        .iter()
        .filter(|l| l.z_mm > 8.1 && l.z_mm < 16.0)
        .flat_map(|l| &l.paths)
        .filter(|p| {
            matches!(
                p.kind,
                DepositionKind::Support | DepositionKind::SupportInterface
            ) && p.points_mm.iter().any(|pt| pt[0] > 21.0 && pt[0] < 34.0)
        })
        .count();
    assert_eq!(
        bed_only_part_rooted_paths, 0,
        "build_plate_only must produce zero part-rooted support above the lower shelf"
    );
}

#[test]
fn z_scale_factor_scales_part_height_and_verifies_independently() {
    let cancel = AtomicBool::new(false);
    let scene = NativeScene::new(BOX, &[RigidPoseMm::IDENTITY]);
    let base_intent = intent(false);
    let base = compile(scene.input(&base_intent), &cancel).unwrap();
    assert!(crate::verify_bundle(&base, &cancel).unwrap().verified);
    let base_top = base.bundle.plan.layers.last().unwrap().z_mm;

    let mut scaled_intent = base_intent.clone();
    scaled_intent.recipe.compensation.z_scale_factor = 1.05;
    let scaled = compile(scene.input(&scaled_intent), &cancel).unwrap();
    assert!(
        crate::verify_bundle(&scaled, &cancel).unwrap().verified,
        "Z-scaled plan must verify independently"
    );
    let scaled_top = scaled.bundle.plan.layers.last().unwrap().z_mm;
    let expected = base_top * 1.05;
    assert!(
        (scaled_top - expected).abs() <= 0.02,
        "expected Z-scaled top near {expected:.3} mm (base {base_top:.3} mm), got {scaled_top:.3} mm"
    );
}

#[test]
fn bore_fit_applies_accurately_with_xy_scale_factor() {
    use spiling_contracts::geometry::AnalyticSurfaceDescription;
    let cancel = AtomicBool::new(false);
    let through_hole_bytes = include_bytes!("../../../../fixtures/geometry/through-hole.step");
    let scene = NativeScene::new(through_hole_bytes, &[translated(10.0, 10.0, 0.0)]);
    let occ = scene.occurrences[0].occurrence_id;
    let def = scene.definitions.values().next().unwrap();
    let bore_face = def
        .faces()
        .iter()
        .find(|f| {
            !f.orientation
                && matches!(
                    &f.geometry.analytic,
                    Some(AnalyticSurfaceDescription::Cylinder { axis_direction, .. })
                        if axis_direction[2].abs() >= 0.995
                )
        })
        .expect("through-hole must have an inward vertical cylindrical bore face");

    let mut base_intent = intent(false);
    base_intent.recipe.compensation.xy_scale_factor = 1.03;
    let base = compile(scene.input(&base_intent), &cancel).unwrap();
    assert!(crate::verify_bundle(&base, &cancel).unwrap().verified);

    let mut bore_intent = base_intent.clone();
    bore_intent.recipe.face_rules = vec![SemanticFaceRule {
        occurrence_id: occ,
        face_id: bore_face.face_id.clone(),
        kind: FaceRuleKind::BoreFit {
            class: BoreFitClass::Clearance,
        },
    }];
    let with_bore = compile(scene.input(&bore_intent), &cancel).unwrap();
    assert!(crate::verify_bundle(&with_bore, &cancel).unwrap().verified);

    let mid = with_bore.bundle.plan.layers.len() / 2;
    let base_area = base.bundle.plan.layers[mid]
        .region_coverage
        .section_area_mm2;
    let bore_area = with_bore.bundle.plan.layers[mid]
        .region_coverage
        .section_area_mm2;
    assert!(
        bore_area < base_area - 0.1,
        "BoreFit::Clearance must enlarge the bore even when xy_scale_factor != 1.0 (base_area={base_area:.3}, bore_area={bore_area:.3})"
    );
}

#[test]
fn one_wall_top_applies_to_lower_stepped_tops_and_respects_reinforce() {
    use spiling_contracts::geometry::AnalyticSurfaceDescription;
    let cancel = AtomicBool::new(false);
    // Short box at X=[0..20] (z=0..8) beside a tall stacked pair at X=[40..60] (z=0..16).
    let scene = NativeScene::new(
        BOX,
        &[
            translated(0.0, 0.0, 0.0),
            translated(40.0, 0.0, 0.0),
            translated(40.0, 0.0, 8.0),
        ],
    );
    let short_occ = scene.occurrences[0].occurrence_id;
    let def = scene.definitions.values().next().unwrap();
    let top_face = def
        .faces()
        .iter()
        .find(|f| {
            matches!(
                &f.geometry.analytic,
                Some(AnalyticSurfaceDescription::Plane { normal, .. })
                    if (if f.orientation { normal[2] } else { -normal[2] }) >= 0.995
            )
        })
        .unwrap();

    let mut cfg = intent(false);
    cfg.recipe.perimeter_count = 3;
    cfg.recipe.top_surface.one_wall_top = true;
    let compiled = compile(scene.input(&cfg), &cancel).unwrap();
    assert!(crate::verify_bundle(&compiled, &cancel).unwrap().verified);

    // Find the last layer that still contains the short box (z <= 8.05).
    let short_top_layer = compiled
        .bundle
        .plan
        .layers
        .iter()
        .rev()
        .find(|l| {
            l.z_mm <= 8.05
                && l.paths
                    .iter()
                    .any(|p| p.points_mm.iter().any(|pt| pt[0] < 25.0))
        })
        .expect("short box top layer");
    let count_walls_in_x = |layer: &PrintLayer, x_min: f64, x_max: f64| -> usize {
        layer
            .paths
            .iter()
            .filter(|p| {
                p.kind == DepositionKind::Perimeter
                    && p.points_mm
                        .iter()
                        .all(|pt| pt[0] >= x_min && pt[0] <= x_max)
            })
            .count()
    };
    let short_walls = count_walls_in_x(short_top_layer, -1.0, 25.0);
    let tall_walls = count_walls_in_x(short_top_layer, 35.0, 65.0);
    assert_eq!(
        short_walls, 1,
        "lower stepped top island must drop to 1 wall when one_wall_top is enabled"
    );
    assert!(
        tall_walls >= 3,
        "continuing tall island at the same Z must keep full 3 walls (got {tall_walls})"
    );

    // Explicit Reinforce on the short box's top face must override one_wall_top.
    cfg.recipe.face_rules = vec![SemanticFaceRule {
        occurrence_id: short_occ,
        face_id: top_face.face_id.clone(),
        kind: FaceRuleKind::Reinforce {
            extra_perimeters: 2,
        },
    }];
    let reinforced = compile(scene.input(&cfg), &cancel).unwrap();
    assert!(crate::verify_bundle(&reinforced, &cancel).unwrap().verified);
    let reinforced_layer = &reinforced.bundle.plan.layers[short_top_layer.index as usize];
    let reinforced_short_walls = count_walls_in_x(reinforced_layer, -1.0, 25.0);
    assert!(
        reinforced_short_walls >= 5,
        "Reinforce (+2 perimeters) must override one_wall_top (got {reinforced_short_walls})"
    );
}
