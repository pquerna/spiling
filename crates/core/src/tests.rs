// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use super::*;
pub(crate) fn asset(bytes: Vec<u8>, name: &str) -> Arc<SourceAsset> {
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    Arc::new(
        SourceAsset::new(
            StoredDefinition {
                definition_id: DefinitionId::from_source_sha256(&digest),
                provenance: SourceProvenance {
                    normalized: None,
                    source_hash: SourceHash::from_digest(&digest),
                    source_name: name.to_owned(),
                    source_unit: SourceUnit::Millimetre,
                    uncertainty_mm: Some(0.001),
                    source_solid: None,
                    findings: Vec::new(),
                },
            },
            bytes,
        )
        .unwrap(),
    )
}
pub(crate) fn image_asset(pixels: [u8; 4], name: &str) -> Arc<SurfaceImageAsset> {
    image_asset_with_capacity(pixels, name, 15)
}
fn image_asset_with_capacity(
    pixels: [u8; 4],
    name: &str,
    capacity: usize,
) -> Arc<SurfaceImageAsset> {
    let mut bytes = Vec::with_capacity(capacity);
    bytes.extend_from_slice(b"P5\n2 2\n255\n");
    bytes.extend_from_slice(&pixels);
    let record = SurfaceImageRecord {
        image_hash: SourceHash::from_bytes(&bytes),
        width: 2,
        height: 2,
        byte_count: bytes.len() as u64,
        source_name: name.to_owned(),
    };
    Arc::new(SurfaceImageAsset::new(record, bytes).unwrap())
}
pub(crate) fn image_parameters() -> ImageReliefParameters {
    ImageReliefParameters {
        depth_mm: 0.4,
        u_repeats: 2,
        u_phase_fraction: 0.125,
        z_period_mm: 3.0,
        z_phase_mm: 0.5,
        edge_margin_mm: 0.0,
        vertical_error_mm: 0.05,
    }
}
pub(crate) fn image_edit(project: &Project, asset: Arc<SurfaceImageAsset>) -> Edit {
    Edit::AddImageSurfaceFinish {
        asset,
        scope: definition_scope(project),
        face_id: FaceId::from_step_entity(7).unwrap(),
        parameters: image_parameters(),
    }
}
pub(crate) fn imported() -> Project {
    let mut project = Project::new();
    let edit = project
        .prepare(Edit::Import {
            source: asset(b"immutable STEP source".to_vec(), "part.step"),
            pose: RigidPoseMm::IDENTITY,
        })
        .unwrap();
    project.commit(edit).unwrap();
    project
}
pub(crate) fn edit(project: &mut Project, value: Edit) {
    let prepared = project.prepare(value).unwrap();
    project.commit(prepared).unwrap();
}
#[test]
fn captured_vec_and_history_share_source_allocation() {
    let bytes = b"shared original bytes".to_vec();
    let pointer = bytes.as_ptr();
    let source = asset(bytes, "part.step");
    assert_eq!(pointer, source.bytes.as_ptr());
    let mut project = Project::new();
    let prepared = project
        .prepare(Edit::Import {
            source: source.clone(),
            pose: RigidPoseMm::IDENTITY,
        })
        .unwrap();
    assert!(project.snapshot().sources.is_empty());
    assert_eq!(
        pointer,
        prepared
            .snapshot()
            .sources
            .values()
            .next()
            .unwrap()
            .bytes
            .as_ptr()
    );
    project.commit(prepared).unwrap();
    let capture = project.capture();
    edit(
        &mut project,
        Edit::Remove {
            occurrence_id: OccurrenceId::new(1).unwrap(),
        },
    );
    assert!(project.snapshot().sources.is_empty());
    assert_eq!(project.retained_sources().len(), 1);
    assert_eq!(pointer, project.retained_sources()[0].bytes.as_ptr());
    assert_eq!(capture.snapshot.occurrences.len(), 1);
    project.undo().unwrap();
    assert!(Arc::ptr_eq(
        project.snapshot().sources.values().next().unwrap(),
        &source
    ));
}
#[test]
fn preparation_is_atomic_stale_and_foreign_commits_fail() {
    let mut project = imported();
    let original = project.info();
    let prepared = project
        .prepare(Edit::Remove {
            occurrence_id: OccurrenceId::new(1).unwrap(),
        })
        .unwrap();
    assert_eq!(project.info(), original);
    let mut other = Project::new();
    assert_eq!(
        other.commit(prepared).unwrap_err().code,
        ProjectErrorCode::StaleRevision
    );
    let prepared = project
        .prepare(Edit::Remove {
            occurrence_id: OccurrenceId::new(1).unwrap(),
        })
        .unwrap();
    edit(
        &mut project,
        Edit::SetPose {
            occurrence_id: OccurrenceId::new(1).unwrap(),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    assert_eq!(
        project.commit(prepared).unwrap_err().code,
        ProjectErrorCode::StaleRevision
    );
    let before = project.info();
    let bad = RigidPoseMm {
        translation_mm: [f64::NAN, 0.0, 0.0],
        ..RigidPoseMm::IDENTITY
    };
    assert_eq!(
        project
            .prepare(Edit::SetPose {
                occurrence_id: OccurrenceId::new(1).unwrap(),
                pose: bad
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::InvalidProject
    );
    assert_eq!(project.info(), before);
}
#[test]
fn undo_redo_bound_revision_and_allocator_never_rewind() {
    let mut project = imported();
    let definition_id = project.snapshot().sources.keys().next().unwrap().clone();
    edit(
        &mut project,
        Edit::Add {
            definition_id: definition_id.clone(),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    project.undo().unwrap();
    assert_eq!(project.info().revision.get(), 3);
    assert_eq!(project.capture().manifest.next_occurrence, 3);
    edit(
        &mut project,
        Edit::Add {
            definition_id,
            pose: RigidPoseMm::IDENTITY,
        },
    );
    assert!(
        project
            .snapshot()
            .occurrences
            .contains_key(&OccurrenceId::new(3).unwrap())
    );
    assert_eq!(project.redo().unwrap_err().code, ProjectErrorCode::NoRedo);
    for i in 0..80 {
        edit(
            &mut project,
            Edit::SetPose {
                occurrence_id: OccurrenceId::new(1).unwrap(),
                pose: RigidPoseMm {
                    translation_mm: [i as f64, 0.0, 0.0],
                    ..RigidPoseMm::IDENTITY
                },
            },
        );
    }
    let revision = project.info().revision;
    for _ in 0..64 {
        project.undo().unwrap();
    }
    assert_eq!(project.undo().unwrap_err().code, ProjectErrorCode::NoUndo);
    assert_eq!(project.info().revision.get(), revision.get() + 64);
    for _ in 0..64 {
        project.redo().unwrap();
    }
    assert_eq!(project.redo().unwrap_err().code, ProjectErrorCode::NoRedo);
    assert_eq!(project.info().revision.get(), revision.get() + 128);
}
#[test]
fn duplicate_import_preserves_original_provenance_and_shared_identity() {
    let mut project = imported();
    let original = project.snapshot().sources.values().next().unwrap().clone();
    let duplicate = asset(original.bytes.as_ref().clone(), "other-basename.step");
    edit(
        &mut project,
        Edit::Import {
            source: duplicate,
            pose: RigidPoseMm::IDENTITY,
        },
    );
    assert_eq!(project.snapshot().sources.len(), 1);
    assert!(Arc::ptr_eq(
        project.snapshot().sources.values().next().unwrap(),
        &original
    ));
    let mut conflicting = (*original).clone();
    conflicting.record.provenance.source_unit = SourceUnit::Inch;
    assert_eq!(
        project
            .prepare(Edit::Import {
                source: Arc::new(conflicting),
                pose: RigidPoseMm::IDENTITY
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::InvalidProject
    );
}
#[test]
fn source_history_retains_beyond_the_former_cap_and_releases_pruned_pins() {
    // Definitions have only their u32 width; their bytes are admitted by the engine.
    const SOURCES: u8 = 40;
    let mut project = Project::new();
    for i in 0..SOURCES {
        edit(
            &mut project,
            Edit::Import {
                source: asset(vec![i + 1], "source.step"),
                pose: RigidPoseMm::IDENTITY,
            },
        );
    }
    assert_eq!(project.retained_sources().len(), SOURCES as usize);
    let before = project.info();
    assert!(
        project
            .prepare(Edit::Import {
                source: asset(vec![99], "new.step"),
                pose: RigidPoseMm::IDENTITY
            })
            .is_ok()
    );
    assert_eq!(project.info(), before, "prepare never mutates");
    for _ in 0..SOURCES {
        project.undo().unwrap();
    }
    assert!(project.snapshot().occurrences.is_empty());
    // Redo still owns every distinct source until a transaction clears it.
    assert_eq!(project.retained_sources().len(), SOURCES as usize);
    // Reuse an already-owned allocation for a fitting transaction that clears redo.
    let retained = project.retained_sources().pop().unwrap();
    edit(
        &mut project,
        Edit::Import {
            source: retained.clone(),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    assert_eq!(project.retained_sources().len(), 1);
    assert!(Arc::ptr_eq(
        project.snapshot().sources.values().next().unwrap(),
        &retained
    ));
    assert!(!project.info().can_redo);
    edit(
        &mut project,
        Edit::Import {
            source: asset(vec![99], "new.step"),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    assert_eq!(project.retained_sources().len(), 2);
    assert!(!project.info().can_redo);
}
#[test]
fn persistent_counter_and_revision_exhaustion_are_atomic() {
    let mut project = imported();
    project.next_occurrence = u32::MAX;
    let id = project.snapshot().sources.keys().next().unwrap().clone();
    assert_eq!(
        project
            .prepare(Edit::Add {
                definition_id: id,
                pose: RigidPoseMm::IDENTITY
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::ResourceLimit
    );
    project.revision = ProjectRevision(u32::MAX);
    assert_eq!(
        project.undo().unwrap_err().code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(project.snapshot().occurrences.len(), 1);
}
#[test]
fn source_digest_and_definition_identity_are_checked() {
    let source = asset(vec![1, 2, 3], "part.step");
    assert_eq!(
        SourceAsset::new(source.record.clone(), vec![1, 2, 4])
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
    let mut record = source.record.clone();
    record.definition_id = asset(vec![4], "other.step").record.definition_id.clone();
    assert_eq!(
        SourceAsset::new(record, vec![1, 2, 3]).unwrap_err().code,
        ProjectErrorCode::CorruptAsset
    );
}

#[test]
fn source_validation_receipt_never_authorizes_replaced_or_mutated_bytes() {
    let source = asset(vec![1, 2, 3], "part.step");
    let mut replaced = (*source).clone();
    replaced.bytes = Arc::new(vec![1, 2, 4]);
    assert_eq!(
        replaced.validate().unwrap_err().code,
        ProjectErrorCode::CorruptAsset
    );
    let mut edited = (*source).clone();
    Arc::make_mut(&mut edited.bytes)[0] = 9;
    assert_eq!(
        edited.validate().unwrap_err().code,
        ProjectErrorCode::CorruptAsset
    );
    // A sole strong owner with only the receipt's Weak must also lose identity
    // when make_mut dissociates its allocation, even without copying the Vec.
    let mut sole = SourceAsset::new(source.record.clone(), vec![1, 2, 3]).unwrap();
    assert_eq!(Arc::strong_count(&sole.bytes), 1);
    assert!(Arc::get_mut(&mut sole.bytes).is_none());
    Arc::make_mut(&mut sole.bytes)[0] = 9;
    assert_eq!(
        sole.validate().unwrap_err().code,
        ProjectErrorCode::CorruptAsset
    );
    let mut record = (*source).clone();
    record.record.definition_id = asset(vec![4], "other.step").record.definition_id.clone();
    assert_eq!(
        record.validate().unwrap_err().code,
        ProjectErrorCode::CorruptAsset
    );
    let normalized = Arc::new(b"retained interpretation".to_vec());
    let mut provenance = source.record.provenance.clone();
    provenance.normalized = Some(NormalizedSource {
        hash: SourceHash::from_bytes(&normalized),
        format: MeshSourceFormat::Stl,
        selector: "stl:mm:surface1".into(),
        object_name: "Imported part".into(),
        findings: vec![],
    });
    let mut hybrid = SourceAsset::with_normalized(
        StoredDefinition {
            definition_id: provenance.definition_id(),
            provenance,
        },
        source.bytes.clone(),
        Some(normalized),
    )
    .unwrap();
    hybrid.validate().unwrap();
    Arc::make_mut(hybrid.normalized.as_mut().unwrap())[0] = b'!';
    assert_eq!(
        hybrid.validate().unwrap_err().code,
        ProjectErrorCode::CorruptAsset
    );
    source.validate().unwrap();
}

#[test]
fn source_retention_measures_history_without_a_fixed_small_memory_quota() {
    let mut project = Project::new();
    let mut expected = 0;
    for tag in 1..=4u8 {
        let source = asset(vec![tag; 20 * 1024 * 1024], "large.step");
        expected += source.bytes.capacity();
        edit(
            &mut project,
            Edit::Import {
                source,
                pose: RigidPoseMm::IDENTITY,
            },
        );
        edit(
            &mut project,
            Edit::Remove {
                occurrence_id: OccurrenceId::new(tag as u32).unwrap(),
            },
        );
    }
    assert!(project.snapshot().sources.is_empty());
    assert_eq!(project.retained_source_bytes().unwrap(), expected);
    // Host-selected pressure is enforced by the engine. A retained-history
    // byte count is not itself evidence that another valid source must refuse.
    edit(
        &mut project,
        Edit::Import {
            source: asset(vec![5], "next.step"),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    assert_eq!(project.retained_source_bytes().unwrap(), expected + 1);
}

pub(crate) fn manufacturing_intent() -> ManufacturingIntent {
    ManufacturingIntent {
        hardware: None,
        material_profile: None,
        printer: PrinterSpecification {
            schema_version: MANUFACTURING_SCHEMA_VERSION,
            id: "storage-cartesian".into(),
            revision: "1".into(),
            name: "Software storage fixture".into(),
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
            nozzle_diameter_mm: 0.4,
            motion_resolution: MotionResolution {
                xy_mm: 0.0125,
                z_mm: 0.0025,
            },
            deposition_limits: spiling_contracts::manufacturing::DepositionLimits {
                min_bead_width_mm: 0.4,
                max_bead_width_mm: 0.4,
                min_bead_height_mm: 0.0025,
                max_bead_height_mm: 0.3,
            },
            max_print_feed_mm_s: 100.0,
            max_travel_feed_mm_s: 100.0,
            max_volumetric_flow_mm3_s: 10.0,
            bed_exclusions: vec![],
        },
        recipe: PlanarPrintRecipe {
            id: "solid".into(),
            revision: "1".into(),
            material_id: "fixture".into(),
            material_revision: "1".into(),
            filament_diameter_mm: 1.75,
            layer_height_mm: 0.2,
            layer_height_policy: LayerHeightPolicy::ProtectedMaximum,
            bead_width_mm: 0.4,
            sparse_infill: spiling_contracts::manufacturing::SparseInfillPolicy::Fine,
            perimeter_count: 1,
            infill_fraction: 1.0,
            top_skin_thickness_mm: 0.2,
            bottom_skin_thickness_mm: 0.2,
            print_speed_mm_s: 10.0,
            travel_speed_mm_s: 20.0,
            flow_multiplier: 1.0,
            process: spiling_contracts::manufacturing::ProcessPolicy {
                first_layer_speed_factor: 1.0,
                first_layer_flow_factor: 1.0,
                fan_first_layers: 0,
                fan_after_first_layers: 0,
                fan_ramp_layers: 0,
                avoid_crossing_walls: false,
                bridge_speed_factor: 1.0,
                bridge_flow_factor: 1.0,
                bridge_fan_pwm: 0,
                max_bridge_span_mm: 10.0,
                retraction: spiling_contracts::manufacturing::RetractionPolicy::Disabled,
                minimum_layer_time_s: 0.0,
                minimum_print_speed_mm_s: 10.0,
                fan_short_layer_time_s: 0.0,
                fan_short_layer_pwm: 255,
            },
            supports: spiling_contracts::manufacturing::SupportPolicy::Disabled,
            seam_policy: spiling_contracts::manufacturing::SeamPolicy::Nearest,
            rectilinear_axis:
                spiling_contracts::manufacturing::RectilinearAxisPolicy::AlternatingXY,
            top_skin_axis: spiling_contracts::manufacturing::RectilinearAxisPolicy::AlternatingXY,
            priority: spiling_contracts::manufacturing::PrintPriority::Balanced,
            wall_order: spiling_contracts::manufacturing::WallOrderPolicy::Auto,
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
pub(crate) fn manufacturing_bundle(project: &Project) -> ManufacturingBundle {
    let manifest = project.capture().manifest;
    let intent = manifest.layouts[0]
        .manufacturing_intent
        .as_ref()
        .unwrap()
        .as_ref()
        .clone();
    let recipe = &intent.recipe;
    let path_length_mm = 1.0;
    let section_area_mm2 = path_length_mm * recipe.bead_width_mm;
    let volume = path_length_mm
        * ((recipe.bead_width_mm - recipe.layer_height_mm) * recipe.layer_height_mm
            + std::f64::consts::PI * (recipe.layer_height_mm / 2.0).powi(2))
        * recipe.flow_multiplier;
    let filament = volume / (std::f64::consts::PI * (recipe.filament_diameter_mm / 2.0).powi(2));
    let region_coverage = PlanarRegionCoverage {
        web_roof_domains: Vec::new(),
        skin_bridge_domains: Vec::new(),
        process_diaphragms: Vec::new(),
        diaphragm_area_mm2: 0.0,
        section_area_mm2,
        source_section_area_mm2: section_area_mm2,
        surface_added_area_mm2: 0.0,
        wall_area_mm2: 0.0,
        bottom_skin_area_mm2: section_area_mm2,
        top_skin_area_mm2: 0.0,
        solid_interior_area_mm2: 0.0,
        sparse_interior_area_mm2: 0.0,
        intentional_void_area_mm2: 0.0,
        protected_hole_area_mm2: 0.0,
        nominal_deposition_volume_mm3: volume,
        process_regions: vec![],
        process_interfaces: vec![],
        separator_area_mm2: 0.0,
        support_area_mm2: 0.0,
        support_nominal_deposition_volume_mm3: 0.0,
        unsupported_overhang_mm: 0.0,
        unsupported_overhang_bounds_mm: None,
        support_omitted_wall_mm: 0.0,
        thin_widened_mm: 0.0,
        thin_omitted_area_mm2: 0.0,
    };
    let end = match recipe.rectilinear_axis {
        RectilinearAxisPolicy::Y | RectilinearAxisPolicy::AlternatingYX => [1.0, 2.0, 0.2],
        RectilinearAxisPolicy::X | RectilinearAxisPolicy::AlternatingXY => [2.0, 1.0, 0.2],
    };
    ManufacturingBundle {
        schema_version: MANUFACTURING_SCHEMA_VERSION,
        provenance: ManufacturingProvenance {
            input_hash: input_fingerprint(
                &manifest.project_id,
                &manifest.definitions,
                &manifest.layouts[0].occurrences,
                &intent,
                &manifest.surface_overlays,
                &manifest.process_document,
            )
            .unwrap(),
            project_id: manifest.project_id,
            input_revision: manifest.revision,
            definitions: manifest.definitions,
            occurrences: manifest.layouts[0].occurrences.clone(),
            intent,
            surface_overlays: manifest.surface_overlays,
            process_document: manifest.process_document,
            surface_images: project
                .surface_images()
                .values()
                .map(|asset| SurfaceImageContent {
                    image_hash: asset.record().image_hash.clone(),
                    bytes: asset.bytes().clone(),
                })
                .collect(),
            kernel: KernelIdentity {
                name: "storage-metadata-fixture".into(),
                version: "1".into(),
                revision: "1".into(),
            },
            planner_version: "13".into(),
            emitter_version: "5".into(),
            verifier_version: "5".into(),
        },
        plan: NormalizedPrintPlan {
            routing_tool_orders: Vec::new(),
            interior_selection: None,
            functional_material_frame: None,
            material_frames: Vec::new(),
            material_domains: Vec::new(),
            schema_version: MANUFACTURING_SCHEMA_VERSION,
            process_resolution: vec![],
            sparse_bands: vec![],
            adhesion: Default::default(),
            resolved_seam_avoid_zones: Vec::new(),
            arena: spiling_contracts::manufacturing::CachedPlanArena::none(),
            native_geometry: NativeGeometryCoverageSummary {
                requested_shape_error_mm: 0.01,
                achieved_shape_error_mm: 0.0,
                height_merge_mm: 0.0025,
                height_analysis_count: 1,
                slab_count: 1,
                certified_layer_count: 1,
                event_count: 2,
                geometry_work: 1,
                evidence: PreflightEvidence::Certified,
                skin_coverage: SkinCoverageScope::ScheduledMaterialDistance,
                support_clearance: SupportClearanceScope::ContinuousTargetOuterOccupancy,
                source_feature_coverage: NativeFeatureCoverageSummary {
                    disjoint_source_layer_count: 1,
                    invariant_source_union_layer_count: 0,
                    native_interface_complex_layer_count: 0,
                    owned_critical_slab_count: 0,
                },
            },
            sampling_tolerance_mm: 0.001,
            surface_tolerance_mm: 0.001,
            offset_tolerance_mm: 0.001,
            layer_quantization_mm: 0.000001,
            support_grid_cell_xyz6: spiling_contracts::manufacturing::SUPPORT_GRID_CELL_XYZ6,
            surface_resolution: vec![],
            layers: vec![PrintLayer {
                skin_command_fits: Vec::new(),
                index: 0,
                hatch_course: 0,
                lower_z_mm: 0.0,
                z_mm: 0.2,
                height_mm: 0.2,
                section_z_mm: 0.1,
                paths: vec![DepositionPath {
                    material_domain: None,
                    kind: DepositionKind::BottomSkin,
                    width: spiling_contracts::manufacturing::WidthProfile::Constant {
                        width_mm: 0.4,
                    },
                    physical_z_mm: [0.0, 0.2],
                    owner: Some(
                        spiling_contracts::manufacturing::DepositionOwner::MandatorySkin {
                            skin: spiling_contracts::manufacturing::ProcessSkinKind::BottomSkin,
                        },
                    ),
                    points_mm: vec![[1.0, 1.0, 0.2], end],
                    arcs: Vec::new(),
                    exposed: false,
                    connectors: Vec::new(),
                    overhangs: Vec::new(),
                    ams_slot: None,
                }],
                region_coverage,
            }],
        },
        program: fixture_program_descriptor(FIXTURE_PROGRAM.as_bytes()),
        // Storage tests exercise schema/integrity, not an independent replay service.
        verification: VerificationReport {
            job_time: None,
            layer_height: spiling_contracts::manufacturing::LayerHeightAssessment {
                policy: spiling_contracts::manufacturing::LayerHeightPolicy::ProtectedMaximum,
                requested_mm: 0.2,
                selected_mm: 0.2,
                reason: spiling_contracts::manufacturing::LayerHeightReason::Requested,
                realized_min_mm: 0.2,
                realized_max_mm: 0.2,
                layer_count: 1,
                differing_layer_count: 0,
                first_differing_layer: None,
            },
            verified: false,
            coverage: vec!["analytic storage fixture".into()],
            limitations: vec!["not independently replayed".into()],
            deposition_segments: 1,
            travel_segments: 1,
            deposited_volume_mm3: volume,
            filament_length_mm: filament,
            max_position_error_mm: 0.0,
            max_extrusion_error_mm: 0.0,
            lifecycle_motion_count: 0,
            priming_filament_length_mm: 0.0,
            support_deposition_segments: 0,
            support_deposited_volume_mm3: 0.0,
            support_filament_length_mm: 0.0,
            adhesion_deposition_segments: 0,
            adhesion_filament_length_mm: 0.0,
            retraction_count: 0,
            retracted_filament_mm: 0.0,
            routing: None,
            flow_limited_segments: 0,
            cooling_slowed_layers: 0,
            minimum_cooling_scale: 1.0,
            estimated_seconds: None,
            ams: None,
        },
    }
}
/// Storage tests check integrity, not replay; program content is opaque here.
pub(crate) const FIXTURE_PROGRAM: &str =
    "; SOFTWARE VALIDATION ONLY, NOT MACHINE READY\nG21\nG90\nM82\nG92 E0\nG0 X1 Y1 Z0.2 F1200\n";
fn fixture_program_descriptor(program: &[u8]) -> ProgramDescriptor {
    ProgramDescriptor {
        hash: SourceHash::from_bytes(program),
        byte_count: program.len() as u64,
    }
}
pub(crate) fn fixture_program(program: &[u8]) -> spiling_chunks::ChunkSource {
    spiling_chunks::ChunkSource::from_slice(program, u64::MAX).unwrap()
}
/// Just under a quarter of the retained manufacturing allowance, so four
/// incompressible results fit and a fifth does not.
fn retained_share() -> usize {
    (MAX_MANUFACTURING_RETAINED_BYTES / 4) as usize - 2 * 1024 * 1024
}
/// Deterministic incompressible bytes, so retention counts their full size.
fn incompressible(len: usize, seed: u64) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ seed;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}
pub(crate) fn bundle_asset(bundle: &ManufacturingBundle) -> Arc<ManufacturingAsset> {
    bundle_asset_with(bundle, FIXTURE_PROGRAM.as_bytes())
}
pub(crate) fn bundle_asset_with(
    bundle: &ManufacturingBundle,
    program: &[u8],
) -> Arc<ManufacturingAsset> {
    let mut bundle = bundle.clone();
    bundle.program = fixture_program_descriptor(program);
    let bundle = &bundle;
    let mut bytes = Vec::new();
    spiling_contracts::manufacturing::encode_bundle(bundle, &mut bytes).unwrap();
    // Model exact-length file capture, not serde's geometric spare capacity.
    bytes.shrink_to_fit();
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    Arc::new(
        ManufacturingAsset::from_bytes(
            ManufacturingArtifactRecord {
                hash: SourceHash::from_digest(&digest),
                input_hash: bundle.provenance.input_hash.clone(),
                byte_count: bytes.len() as u32,
                summary: bundle.summary(),
                program: bundle.program.clone(),
            },
            &bytes,
            fixture_program(program),
        )
        .unwrap(),
    )
}

#[test]
fn exact_floating_totals_admit_durable_bundles_but_reject_changed_records() {
    let project = manufactured();
    let mut bundle = manufacturing_bundle(&project);
    // Core checks durable metadata, not physical/replay claims in this unverified fixture.
    let volume = 230.33379795276542;
    bundle.verification.deposited_volume_mm3 = volume;
    let asset = bundle_asset(&bundle);
    assert_eq!(
        asset
            .validate()
            .unwrap()
            .summary()
            .deposited_volume_mm3
            .to_bits(),
        volume.to_bits()
    );
    let mut changed = asset.record.clone();
    changed.summary.deposited_volume_mm3 = f64::from_bits(volume.to_bits() + 1);
    assert_eq!(
        ManufacturingAsset::new(changed, asset.bundle.clone(), asset.program.clone())
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset,
    );
}
pub(crate) fn manufactured() -> Project {
    let mut project = imported();
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: (manufacturing_intent()).into(),
        },
    );
    let asset = bundle_asset(&manufacturing_bundle(&project));
    edit(&mut project, Edit::PublishManufacturing { asset });
    project
}
#[test]
fn manufacturing_geometry_and_intent_history_restore_coherent_shared_assets() {
    let mut project = manufactured();
    let original = project.snapshot().manufacturing_artifact.clone().unwrap();
    let revision = project.info().revision;
    edit(
        &mut project,
        Edit::SetPose {
            occurrence_id: OccurrenceId::new(1).unwrap(),
            pose: RigidPoseMm {
                translation_mm: [3.0, 0.0, 0.0],
                ..RigidPoseMm::IDENTITY
            },
        },
    );
    assert!(project.snapshot().manufacturing_artifact.is_none());
    assert_eq!(project.retained_manufacturing_assets().len(), 1);
    project.undo().unwrap();
    assert!(Arc::ptr_eq(
        &original,
        project.snapshot().manufacturing_artifact.as_ref().unwrap()
    ));
    assert!(project.info().revision > revision);
    project.redo().unwrap();
    assert!(project.snapshot().manufacturing_artifact.is_none());
    project.undo().unwrap();
    let mut intent = manufacturing_intent();
    intent.recipe.top_skin_thickness_mm = 0.4;
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: intent.into(),
        },
    );
    assert!(project.snapshot().manufacturing_artifact.is_none());
    project.undo().unwrap();
    assert!(Arc::ptr_eq(
        &original,
        project.snapshot().manufacturing_artifact.as_ref().unwrap()
    ));
}
#[test]
fn seam_and_axis_intent_edits_invalidate_and_restore_artifacts_through_history() {
    use spiling_contracts::manufacturing::{RectilinearAxisPolicy, SeamPolicy};
    let baseline = manufacturing_intent();
    let mut seam = baseline.clone();
    seam.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy: [0.6, -0.8] };
    let mut axis = baseline.clone();
    axis.recipe.rectilinear_axis = RectilinearAxisPolicy::Y;
    let mut top_axis = baseline.clone();
    top_axis.recipe.top_skin_axis = RectilinearAxisPolicy::Y;
    for changed in [seam, axis, top_axis] {
        let mut project = manufactured();
        let original = project.snapshot().manufacturing_artifact.clone().unwrap();
        let before = project.info().revision;
        edit(
            &mut project,
            Edit::SetManufacturingIntent {
                intent: changed.clone().into(),
            },
        );
        assert!(project.info().revision > before);
        assert_eq!(
            project.snapshot().manufacturing_intent.as_deref(),
            Some(&changed)
        );
        assert!(project.snapshot().manufacturing_artifact.is_none());
        assert_ne!(
            manufacturing_bundle(&project).provenance.input_hash,
            original.record.input_hash
        );
        project.undo().unwrap();
        assert_eq!(
            project.snapshot().manufacturing_intent.as_deref(),
            Some(&baseline)
        );
        assert!(Arc::ptr_eq(
            &original,
            project.snapshot().manufacturing_artifact.as_ref().unwrap()
        ));
        project.redo().unwrap();
        assert_eq!(
            project.snapshot().manufacturing_intent.as_deref(),
            Some(&changed)
        );
        assert!(project.snapshot().manufacturing_artifact.is_none());
        project.undo().unwrap();
        assert!(Arc::ptr_eq(
            &original,
            project.snapshot().manufacturing_artifact.as_ref().unwrap()
        ));
    }
}

#[test]
fn manufacturing_publication_rejects_stale_foreign_and_semantic_mismatch_atomically() {
    let mut project = manufactured();
    let before = project.info();
    let original = project.snapshot().manufacturing_artifact.clone().unwrap();
    assert_eq!(
        project
            .prepare(Edit::PublishManufacturing { asset: original })
            .unwrap_err()
            .code,
        ProjectErrorCode::StaleRevision
    );
    let mut bundle = manufacturing_bundle(&project);
    bundle.provenance.project_id = ProjectId::new();
    bundle.provenance.input_hash = input_fingerprint(
        &bundle.provenance.project_id,
        &bundle.provenance.definitions,
        &bundle.provenance.occurrences,
        &bundle.provenance.intent,
        &bundle.provenance.surface_overlays,
        &bundle.provenance.process_document,
    )
    .unwrap();
    assert_eq!(
        project
            .prepare(Edit::PublishManufacturing {
                asset: bundle_asset(&bundle)
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
    let mut bundle = manufacturing_bundle(&project);
    bundle.provenance.intent.recipe.print_speed_mm_s = 11.0;
    bundle.provenance.input_hash = input_fingerprint(
        &bundle.provenance.project_id,
        &bundle.provenance.definitions,
        &bundle.provenance.occurrences,
        &bundle.provenance.intent,
        &bundle.provenance.surface_overlays,
        &bundle.provenance.process_document,
    )
    .unwrap();
    assert_eq!(
        project
            .prepare(Edit::PublishManufacturing {
                asset: bundle_asset(&bundle)
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
    assert_eq!(project.info(), before);
    let prepared = project
        .prepare(Edit::SetManufacturingIntent {
            intent: (manufacturing_intent()).into(),
        })
        .unwrap();
    project.undo().unwrap();
    assert_eq!(
        project.commit(prepared).unwrap_err().code,
        ProjectErrorCode::StaleRevision
    );
}
#[test]
fn manufacturing_vec_hash_count_summary_and_strict_schema_are_validated() {
    let project = manufactured();
    let asset = project.snapshot().manufacturing_artifact.clone().unwrap();
    let mut wrong = asset.record.clone();
    wrong.summary.layers += 1;
    assert_eq!(
        ManufacturingAsset::new(wrong, asset.bundle.clone(), asset.program.clone())
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
    let mut wrong = asset.record.clone();
    wrong.byte_count -= 1;
    assert_eq!(
        ManufacturingAsset::new(wrong, asset.bundle.clone(), asset.program.clone())
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
    let mut bytes = asset.bundle.to_vec().unwrap();
    bytes[0] = b'[';
    assert_eq!(
        ManufacturingAsset::from_bytes(asset.record.clone(), &bytes, asset.program.clone())
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
    // Program bytes must be exactly the ones the record and bundle name.
    assert_eq!(
        ManufacturingAsset::new(
            asset.record.clone(),
            asset.bundle.clone(),
            fixture_program(b"G28\n"),
        )
        .unwrap_err()
        .code,
        ProjectErrorCode::CorruptAsset
    );
    let mut object = serde_json::to_value(manufacturing_bundle(&project)).unwrap();
    object["unknown"] = serde_json::json!(true);
    let bytes = serde_json::to_vec(&object).unwrap();
    let mut record = asset.record.clone();
    record.hash = SourceHash::from_digest(&Sha256::digest(&bytes).into());
    record.byte_count = bytes.len() as u32;
    assert_eq!(
        ManufacturingAsset::from_bytes(record, &bytes, asset.program.clone())
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
}
#[test]
fn intent_only_project_is_semantically_dirty() {
    let mut project = Project::new();
    assert!(!project.info().dirty);
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: (manufacturing_intent()).into(),
        },
    );
    assert!(project.info().dirty);
    project.undo().unwrap();
    assert!(!project.info().dirty);
}

#[test]
fn manufacturing_retained_history_budget_is_separate_and_failed_publish_is_atomic() {
    let mut project = imported();
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: (manufacturing_intent()).into(),
        },
    );
    // Retention counts held program frames; incompressible content keeps them full size.
    for index in 0..4 {
        let bundle = manufacturing_bundle(&project);
        let asset = bundle_asset_with(&bundle, &incompressible(retained_share(), index));
        edit(&mut project, Edit::PublishManufacturing { asset });
        edit(
            &mut project,
            Edit::SetManufacturingIntent {
                intent: {
                    let mut changed = manufacturing_intent();
                    changed.recipe.print_speed_mm_s += index as f64 + 1.;
                    changed.into()
                },
            },
        );
    }
    assert!(project.snapshot().manufacturing_artifact.is_none());
    assert_eq!(project.retained_manufacturing_assets().len(), 4);
    assert_eq!(project.retained_sources().len(), 1);
    let before = project.info();
    let bundle = manufacturing_bundle(&project);
    assert_eq!(
        project
            .prepare(Edit::PublishManufacturing {
                asset: bundle_asset_with(&bundle, &incompressible(retained_share(), 4))
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(project.info(), before);
    project.undo().unwrap();
    assert!(project.snapshot().manufacturing_artifact.is_some());
}

fn surface_edit(project: &Project, scope: SurfaceScope, finish: SurfaceFinish) -> Edit {
    assert!(!project.snapshot().sources.is_empty());
    Edit::AddSurfaceFinish {
        scope,
        face_id: FaceId::from_step_entity(7).unwrap(),
        finish,
    }
}
fn definition_scope(project: &Project) -> SurfaceScope {
    SurfaceScope::Definition {
        definition_id: project.snapshot().sources.keys().next().unwrap().clone(),
    }
}
#[test]
fn surface_transactions_share_immutable_history_and_never_reuse_ids() {
    let mut project = imported();
    let original = project.snapshot().surface_overlays.clone();
    let scope = definition_scope(&project);
    let add = surface_edit(&project, scope.clone(), SurfaceFinish::Smooth);
    edit(&mut project, add);
    let authored = project.snapshot().surface_overlays.clone();
    assert!(original.layers.is_empty());
    assert!(!Arc::ptr_eq(&authored, &original));
    assert_eq!(authored.layers[0].layer_id.get(), 1);
    let prepared = project
        .prepare(Edit::SetSurfaceFinishEnabled {
            layer_id: authored.layers[0].layer_id,
            enabled: false,
        })
        .unwrap();
    edit(
        &mut project,
        Edit::SetPose {
            occurrence_id: OccurrenceId::new(1).unwrap(),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    assert!(Arc::ptr_eq(&authored, &project.snapshot().surface_overlays));
    assert_eq!(
        project.commit(prepared).unwrap_err().code,
        ProjectErrorCode::StaleRevision
    );
    project.undo().unwrap();
    project.undo().unwrap();
    assert!(Arc::ptr_eq(&original, &project.snapshot().surface_overlays));
    let add = surface_edit(&project, scope, SurfaceFinish::Smooth);
    edit(&mut project, add);
    assert_eq!(project.info().surface_overlays.layers[0].layer_id.get(), 2);
    assert_eq!(project.capture().manifest.next_surface_layer, 3);
    let before = project.info();
    assert_eq!(
        project
            .prepare(Edit::RemoveSurfaceFinish {
                layer_id: SurfaceLayerId::new(50).unwrap()
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::InvalidProject
    );
    assert_eq!(project.info(), before);
}
#[test]
fn surface_cascade_preserves_shared_definition_until_last_occurrence_and_undo_restores() {
    let mut project = imported();
    let definition_id = project.snapshot().sources.keys().next().unwrap().clone();
    edit(
        &mut project,
        Edit::Add {
            definition_id: definition_id.clone(),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    let add = surface_edit(
        &project,
        SurfaceScope::Definition {
            definition_id: definition_id.clone(),
        },
        SurfaceFinish::Smooth,
    );
    edit(&mut project, add);
    let add = surface_edit(
        &project,
        SurfaceScope::Occurrence {
            occurrence_id: OccurrenceId::new(1).unwrap(),
            expected_definition_id: definition_id,
        },
        SurfaceFinish::Smooth,
    );
    edit(&mut project, add);
    edit(
        &mut project,
        Edit::Remove {
            occurrence_id: OccurrenceId::new(1).unwrap(),
        },
    );
    assert_eq!(project.info().surface_overlays.layers.len(), 1);
    let definition_doc = project.snapshot().surface_overlays.clone();
    edit(
        &mut project,
        Edit::Remove {
            occurrence_id: OccurrenceId::new(2).unwrap(),
        },
    );
    assert!(project.info().surface_overlays.layers.is_empty());
    project.undo().unwrap();
    assert!(Arc::ptr_eq(
        &definition_doc,
        &project.snapshot().surface_overlays
    ));
    project.undo().unwrap();
    assert_eq!(project.info().surface_overlays.layers.len(), 2);
}
#[test]
fn surface_limits_unknown_targets_and_allocator_exhaustion_are_atomic() {
    let mut project = imported();
    let unknown = SurfaceScope::Definition {
        definition_id: DefinitionId::from_source_sha256(&[1; 32]),
    };
    assert_eq!(
        project
            .prepare(surface_edit(&project, unknown, SurfaceFinish::Smooth))
            .unwrap_err()
            .code,
        ProjectErrorCode::InvalidProject
    );
    let scope = definition_scope(&project);
    for _ in 0..MAX_SURFACE_LAYERS {
        let add = surface_edit(&project, scope.clone(), SurfaceFinish::Smooth);
        edit(&mut project, add);
    }
    let before = project.info();
    assert_eq!(
        project
            .prepare(surface_edit(&project, scope, SurfaceFinish::Smooth))
            .unwrap_err()
            .code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(project.info(), before);
    let mut project = imported();
    project.next_surface_layer = u32::MAX;
    assert_eq!(
        project
            .prepare(surface_edit(
                &project,
                definition_scope(&project),
                SurfaceFinish::Smooth
            ))
            .unwrap_err()
            .code,
        ProjectErrorCode::ResourceLimit
    );
}
#[test]
fn surface_edits_invalidate_exact_artifact_and_undo_restores_captured_provenance() {
    let mut project = imported();
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: manufacturing_intent().into(),
        },
    );
    let add = surface_edit(&project, definition_scope(&project), SurfaceFinish::Smooth);
    edit(&mut project, add);
    let bundle = manufacturing_bundle(&project);
    let asset = bundle_asset(&bundle);
    edit(
        &mut project,
        Edit::PublishManufacturing {
            asset: asset.clone(),
        },
    );
    let id = project.info().surface_overlays.layers[0].layer_id;
    edit(
        &mut project,
        Edit::SetSurfaceFinishEnabled {
            layer_id: id,
            enabled: false,
        },
    );
    assert!(project.snapshot().manufacturing_artifact.is_none());
    assert!(!project.info().surface_overlays.layers[0].enabled);
    project.undo().unwrap();
    assert!(Arc::ptr_eq(
        project.snapshot().manufacturing_artifact.as_ref().unwrap(),
        &asset
    ));
    assert_eq!(
        project.info().surface_overlays,
        bundle.provenance.surface_overlays
    );
    let mut foreign = manufacturing_bundle(&project);
    foreign.provenance.surface_overlays.layers[0].enabled = false;
    foreign.provenance.input_hash = input_fingerprint(
        &foreign.provenance.project_id,
        &foreign.provenance.definitions,
        &foreign.provenance.occurrences,
        &foreign.provenance.intent,
        &foreign.provenance.surface_overlays,
        &foreign.provenance.process_document,
    )
    .unwrap();
    assert_eq!(
        project
            .prepare(Edit::PublishManufacturing {
                asset: bundle_asset(&foreign)
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
}

#[test]
fn image_factory_validates_exact_canonical_content_without_copying() {
    let bytes = b"P5\n2 2\n255\n\x00\x7f\xff\x01".to_vec();
    let pointer = bytes.as_ptr();
    let record = SurfaceImageRecord {
        image_hash: SourceHash::from_bytes(&bytes),
        width: 2,
        height: 2,
        byte_count: bytes.len() as u64,
        source_name: "source.png".into(),
    };
    let image = SurfaceImageAsset::new(record.clone(), bytes).unwrap();
    assert_eq!(image.bytes().as_ptr(), pointer);
    let mut corrupt = image.bytes().as_ref().clone();
    corrupt[14] ^= 1;
    assert_eq!(
        SurfaceImageAsset::new(record.clone(), corrupt)
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
    let mut wrong_dimensions = record;
    wrong_dimensions.width = 3;
    assert!(SurfaceImageAsset::new(wrong_dimensions, image.bytes().as_ref().clone()).is_err());
}

#[test]
fn image_reimport_preserves_first_admission_across_current_undo_and_redo() {
    let mut project = imported();
    let first = image_asset([0, 64, 128, 255], "first.png");
    let incoming = image_asset([0, 64, 128, 255], "other-encoding.png");
    assert_ne!(first.record(), incoming.record());
    let add = image_edit(&project, first.clone());
    edit(&mut project, add);
    let add = image_edit(&project, incoming.clone());
    let prepared = project.prepare(add).unwrap();
    assert!(Arc::ptr_eq(
        prepared.surface_images().values().next().unwrap(),
        &first
    ));
    assert_eq!(
        prepared.surface_overlays().images,
        vec![first.record().clone()]
    );
    project.commit(prepared).unwrap();
    for id in [1, 2] {
        edit(
            &mut project,
            Edit::RemoveSurfaceFinish {
                layer_id: SurfaceLayerId::new(id).unwrap(),
            },
        );
    }
    assert!(project.surface_images().is_empty());
    let add = image_edit(&project, incoming.clone());
    edit(&mut project, add);
    assert!(Arc::ptr_eq(
        project.surface_images().values().next().unwrap(),
        &first
    ));
    project.undo().unwrap();
    assert!(project.surface_images().is_empty());
    let add = image_edit(&project, incoming);
    edit(&mut project, add);
    assert!(Arc::ptr_eq(
        project.surface_images().values().next().unwrap(),
        &first
    ));
    assert_eq!(
        project.info().surface_overlays.images,
        vec![first.record().clone()]
    );
    assert_eq!(project.retained_surface_images().len(), 1);
    assert_eq!(project.info().surface_overlays.layers[0].layer_id.get(), 4);
    // In a fresh project after one undo, only redo owns this image.
    let mut project = imported();
    let add = image_edit(&project, first.clone());
    edit(&mut project, add);
    project.undo().unwrap();
    assert!(project.current.surface_images.is_empty());
    assert!(
        project
            .undo
            .iter()
            .all(|snapshot| snapshot.surface_images.is_empty())
    );
    let prepared = project
        .prepare(image_edit(
            &project,
            image_asset([0, 64, 128, 255], "redo-reimport.png"),
        ))
        .unwrap();
    assert!(Arc::ptr_eq(
        prepared.surface_images().values().next().unwrap(),
        &first
    ));
    assert_eq!(
        prepared.surface_overlays().images,
        vec![first.record().clone()]
    );
}

#[test]
fn image_references_are_sorted_include_disabled_and_prune_only_current() {
    let mut project = imported();
    let first = image_asset([1, 2, 3, 4], "one.pgm");
    let second = image_asset([4, 3, 2, 1], "two.pgm");
    for asset in [first.clone(), second.clone(), first.clone()] {
        let add = image_edit(&project, asset);
        edit(&mut project, add);
    }
    edit(
        &mut project,
        Edit::SetSurfaceFinishEnabled {
            layer_id: SurfaceLayerId::new(2).unwrap(),
            enabled: false,
        },
    );
    let doc = project.info().surface_overlays;
    assert_eq!(doc.images.len(), 2);
    assert!(
        doc.images
            .windows(2)
            .all(|records| records[0].image_hash < records[1].image_hash)
    );
    edit(
        &mut project,
        Edit::RemoveSurfaceFinish {
            layer_id: SurfaceLayerId::new(1).unwrap(),
        },
    );
    assert_eq!(project.surface_images().len(), 2);
    edit(
        &mut project,
        Edit::RemoveSurfaceFinish {
            layer_id: SurfaceLayerId::new(3).unwrap(),
        },
    );
    assert_eq!(project.surface_images().len(), 1);
    assert!(
        project
            .surface_images()
            .contains_key(&second.record().image_hash)
    );
    edit(
        &mut project,
        Edit::Remove {
            occurrence_id: OccurrenceId::new(1).unwrap(),
        },
    );
    assert!(project.surface_images().is_empty());
    assert!(project.info().surface_overlays.images.is_empty());
    project.undo().unwrap();
    assert!(Arc::ptr_eq(
        project.surface_images().values().next().unwrap(),
        &second
    ));
    assert!(!project.info().surface_overlays.layers[0].enabled);
    assert_eq!(project.retained_surface_images().len(), 2);
}

#[test]
fn unknown_image_finish_and_invalid_mapping_fail_atomically() {
    let project = imported();
    let before = project.info();
    let finish = SurfaceFinish::ImageRelief {
        image_hash: SourceHash::from_bytes(b"unknown"),
        parameters: image_parameters(),
    };
    assert_eq!(
        project
            .prepare(surface_edit(&project, definition_scope(&project), finish))
            .unwrap_err()
            .code,
        ProjectErrorCode::InvalidProject
    );
    let mut parameters = image_parameters();
    parameters.z_phase_mm = parameters.z_period_mm;
    assert_eq!(
        project
            .prepare(Edit::AddImageSurfaceFinish {
                asset: image_asset([0; 4], "invalid.pgm"),
                scope: definition_scope(&project),
                face_id: FaceId::from_step_entity(7).unwrap(),
                parameters,
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::InvalidProject
    );
    assert_eq!(project.info(), before);
}

#[test]
fn image_capacity_budget_counts_history_and_incoming_before_deduplication() {
    let mut project = imported();
    for tag in 0..4 {
        let add = image_edit(
            &project,
            image_asset_with_capacity([tag; 4], "capacity.pgm", 1024 * 1024),
        );
        edit(&mut project, add);
        let layer_id = project.info().surface_overlays.layers[0].layer_id;
        edit(&mut project, Edit::RemoveSurfaceFinish { layer_id });
    }
    assert!(project.surface_images().is_empty());
    assert_eq!(
        project.retained_surface_image_bytes().unwrap(),
        MAX_SURFACE_IMAGE_RETAINED_BYTES
    );
    let before = project.info();
    let add = image_edit(
        &project,
        image_asset([0; 4], "same-content-new-admission.pgm"),
    );
    assert_eq!(
        project.prepare(add).unwrap_err().code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(project.info(), before);
    let retained = project.retained_surface_images().pop().unwrap();
    let add = image_edit(&project, retained.clone());
    edit(&mut project, add);
    assert!(Arc::ptr_eq(
        project.surface_images().values().next().unwrap(),
        &retained
    ));
    assert_eq!(
        project.retained_surface_image_bytes().unwrap(),
        MAX_SURFACE_IMAGE_RETAINED_BYTES
    );
}

#[test]
fn image_budget_includes_concurrent_prepared_candidates_until_released() {
    let project = imported();
    let before = project.info();
    let first = project
        .prepare(image_edit(
            &project,
            image_asset_with_capacity([1; 4], "one.pgm", 2 * 1024 * 1024),
        ))
        .unwrap();
    let second = project
        .prepare(image_edit(
            &project,
            image_asset_with_capacity([2; 4], "two.pgm", 2 * 1024 * 1024),
        ))
        .unwrap();
    assert_eq!(
        project.retained_surface_image_bytes().unwrap(),
        MAX_SURFACE_IMAGE_RETAINED_BYTES
    );
    assert_eq!(
        project
            .prepare(image_edit(&project, image_asset([3; 4], "three.pgm")))
            .unwrap_err()
            .code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(project.info(), before);
    drop(first);
    let third = project
        .prepare(image_edit(&project, image_asset([3; 4], "three.pgm")))
        .unwrap();
    assert_eq!(
        project.retained_surface_image_bytes().unwrap(),
        2 * 1024 * 1024 + 15
    );
    drop(second);
    drop(third);
    assert_eq!(project.retained_surface_image_bytes().unwrap(), 0);
}

#[test]
fn live_image_count_and_payload_are_independent_bounded_admission_gates() {
    let mut project = imported();
    for tag in 0..MAX_SURFACE_IMAGES {
        let add = image_edit(&project, image_asset([tag as u8; 4], "live.pgm"));
        edit(&mut project, add);
        let snapshot = project.snapshot();
        assert_eq!(snapshot.surface_images.len(), tag + 1);
        assert_eq!(snapshot.surface_overlays.images.len(), tag + 1);
        assert!(snapshot.surface_overlays.images.capacity() <= MAX_SURFACE_IMAGES);
    }
    let before = project.info();
    assert_eq!(
        project
            .prepare(image_edit(
                &project,
                image_asset([255; 4], "seventeenth.pgm")
            ))
            .unwrap_err()
            .code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(project.info(), before);
    let mut project = imported();
    for tag in 0..16u8 {
        let mut bytes = Vec::with_capacity(MAX_SURFACE_IMAGE_BYTES);
        bytes.extend_from_slice(b"P5\n256 256\n255\n");
        bytes.resize(MAX_SURFACE_IMAGE_BYTES, tag);
        let record = SurfaceImageRecord {
            image_hash: SourceHash::from_bytes(&bytes),
            width: 256,
            height: 256,
            byte_count: bytes.len() as u64,
            source_name: "maximum.pgm".into(),
        };
        let asset = Arc::new(SurfaceImageAsset::new(record, bytes).unwrap());
        let before = project.info();
        let result = project.prepare(image_edit(&project, asset));
        if tag == 15 {
            assert_eq!(result.unwrap_err().code, ProjectErrorCode::ResourceLimit);
            assert_eq!(project.info(), before);
        } else {
            project.commit(result.unwrap()).unwrap();
        }
    }
}

#[test]
fn image_history_restores_asset_and_coherent_bundle_content_provenance() {
    let mut project = manufactured();
    let image = image_asset([0, 128, 255, 32], "relief.png");
    let add = image_edit(&project, image.clone());
    edit(&mut project, add);
    let bundle = manufacturing_bundle(&project);
    assert!(Arc::ptr_eq(
        &bundle.provenance.surface_images[0].bytes,
        image.bytes()
    ));
    let artifact = bundle_asset(&bundle);
    edit(
        &mut project,
        Edit::PublishManufacturing {
            asset: artifact.clone(),
        },
    );
    let layer_id = project.info().surface_overlays.layers[0].layer_id;
    edit(&mut project, Edit::RemoveSurfaceFinish { layer_id });
    assert!(project.surface_images().is_empty());
    assert!(project.snapshot().manufacturing_artifact.is_none());
    project.undo().unwrap();
    assert!(Arc::ptr_eq(
        project.surface_images().values().next().unwrap(),
        &image
    ));
    assert!(Arc::ptr_eq(
        project.snapshot().manufacturing_artifact.as_ref().unwrap(),
        &artifact
    ));
    let mut wrong_input = manufacturing_bundle(&project);
    wrong_input.provenance.surface_overlays.images[0].source_name = "foreign.png".into();
    wrong_input.provenance.input_hash = input_fingerprint(
        &wrong_input.provenance.project_id,
        &wrong_input.provenance.definitions,
        &wrong_input.provenance.occurrences,
        &wrong_input.provenance.intent,
        &wrong_input.provenance.surface_overlays,
        &wrong_input.provenance.process_document,
    )
    .unwrap();
    let before = project.info();
    assert_eq!(
        project
            .prepare(Edit::PublishManufacturing {
                asset: bundle_asset(&wrong_input)
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
    assert_eq!(project.info(), before);
}

#[test]
fn occurrence_image_cascade_preserves_shared_definition_image_until_final_target() {
    let mut project = imported();
    let definition_id = project.snapshot().sources.keys().next().unwrap().clone();
    edit(
        &mut project,
        Edit::Add {
            definition_id: definition_id.clone(),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    let definition_image = image_asset([1, 4, 8, 16], "definition.pgm");
    let occurrence_image = image_asset([16, 8, 4, 1], "occurrence.pgm");
    let add = image_edit(&project, definition_image.clone());
    edit(&mut project, add);
    edit(
        &mut project,
        Edit::AddImageSurfaceFinish {
            asset: occurrence_image.clone(),
            scope: SurfaceScope::Occurrence {
                occurrence_id: OccurrenceId::new(1).unwrap(),
                expected_definition_id: definition_id,
            },
            face_id: FaceId::from_step_entity(7).unwrap(),
            parameters: image_parameters(),
        },
    );
    let original = project.snapshot();
    edit(
        &mut project,
        Edit::Remove {
            occurrence_id: OccurrenceId::new(1).unwrap(),
        },
    );
    assert_eq!(project.surface_images().len(), 1);
    assert!(Arc::ptr_eq(
        project.surface_images().values().next().unwrap(),
        &definition_image
    ));
    edit(
        &mut project,
        Edit::Remove {
            occurrence_id: OccurrenceId::new(2).unwrap(),
        },
    );
    assert!(project.surface_images().is_empty());
    project.undo().unwrap();
    project.undo().unwrap();
    assert!(Arc::ptr_eq(&project.snapshot(), &original));
    assert!(Arc::ptr_eq(
        &project.surface_images()[&occurrence_image.record().image_hash],
        &occurrence_image
    ));
}

#[test]
fn stale_image_candidate_cannot_replace_authoritative_assets_or_advance_allocators() {
    let mut project = imported();
    let first = project
        .prepare(image_edit(
            &project,
            image_asset_with_capacity([1; 4], "stale.pgm", 2 * 1024 * 1024),
        ))
        .unwrap();
    let second_image = image_asset_with_capacity([2; 4], "committed.pgm", 2 * 1024 * 1024);
    let second = project
        .prepare(image_edit(&project, second_image.clone()))
        .unwrap();
    project.commit(second).unwrap();
    let before = project.capture().manifest;
    assert_eq!(
        project.commit(first).unwrap_err().code,
        ProjectErrorCode::StaleRevision
    );
    assert_eq!(project.capture().manifest, before);
    assert!(Arc::ptr_eq(
        project.surface_images().values().next().unwrap(),
        &second_image
    ));
    assert_eq!(
        project.retained_surface_image_bytes().unwrap(),
        2 * 1024 * 1024
    );
}

#[test]
fn bundle_image_content_is_complete_even_for_disabled_layers_and_old_formats_fail() {
    let mut project = manufactured();
    let add = image_edit(&project, image_asset([0, 127, 255, 33], "bundle.pgm"));
    edit(&mut project, add);
    edit(
        &mut project,
        Edit::SetSurfaceFinishEnabled {
            layer_id: SurfaceLayerId::new(1).unwrap(),
            enabled: false,
        },
    );
    let bundle = manufacturing_bundle(&project);
    let check_rejected = |value: &serde_json::Value| {
        let bytes = serde_json::to_vec(value).unwrap();
        let record = ManufacturingArtifactRecord {
            hash: SourceHash::from_bytes(&bytes),
            input_hash: bundle.provenance.input_hash.clone(),
            byte_count: bytes.len() as u32,
            summary: bundle.summary(),
            program: bundle.program.clone(),
        };
        assert_eq!(
            ManufacturingAsset::from_bytes(
                record,
                &bytes,
                fixture_program(FIXTURE_PROGRAM.as_bytes())
            )
            .unwrap_err()
            .code,
            ProjectErrorCode::CorruptAsset
        );
    };
    let original = serde_json::to_value(&bundle).unwrap();
    let mut missing = original.clone();
    missing["provenance"]["surface_images"] = serde_json::json!([]);
    check_rejected(&missing);
    let mut corrupt = original.clone();
    corrupt["provenance"]["surface_images"][0]["bytes"][14] = serde_json::json!(34);
    check_rejected(&corrupt);
    let mut disagreement = original.clone();
    disagreement["provenance"]["surface_images"][0]["image_hash"] =
        serde_json::json!(SourceHash::from_bytes(b"wrong"));
    check_rejected(&disagreement);
    let mut old = original;
    old["schema_version"] = serde_json::json!(4);
    old["provenance"]
        .as_object_mut()
        .unwrap()
        .remove("surface_images");
    old["plan"]
        .as_object_mut()
        .unwrap()
        .remove("surface_resolution");
    check_rejected(&old);
}

fn process_set(scope: SurfaceScope, fraction: f64) -> Edit {
    Edit::Process {
        edit: ProcessEdit::AddLayer {
            scope,
            selector: ProcessSelector::WholeOwnedVolume,
            interface: None,
            action: ProcessAction::Replace {
                value: ProcessValue::SparseFraction { fraction },
            },
        },
    }
}
fn process_fraction(project: &Project, occurrence_id: OccurrenceId) -> f64 {
    project
        .info()
        .resolved_process
        .iter()
        .find(|row| row.occurrence_id == occurrence_id)
        .unwrap()
        .value
        .fraction
}
#[test]
fn process_repeated_scope_reset_inherits_once_and_undo_never_rewinds_ids() {
    let mut project = imported();
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: Arc::new(manufacturing_intent()),
        },
    );
    let definition_id = project.snapshot().sources.keys().next().unwrap().clone();
    let occurrence_id = OccurrenceId::new(1).unwrap();
    let definition = SurfaceScope::Definition {
        definition_id: definition_id.clone(),
    };
    let occurrence = SurfaceScope::Occurrence {
        occurrence_id,
        expected_definition_id: definition_id,
    };
    edit(&mut project, process_set(definition.clone(), 0.3));
    edit(&mut project, process_set(occurrence.clone(), 0.4));
    edit(&mut project, process_set(occurrence.clone(), 0.6));
    assert_eq!(process_fraction(&project, occurrence_id), 0.6);
    assert_eq!(project.info().resolved_process[0].inherited.fraction, 0.3);
    edit(&mut project, process_set(definition, 0.35));
    assert_eq!(process_fraction(&project, occurrence_id), 0.6);
    assert_eq!(project.info().resolved_process[0].inherited.fraction, 0.35);
    let captured = project.snapshot().process_document.clone();
    let high_water = project.capture().manifest;
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::Reset {
                scope: occurrence.clone(),
            },
        },
    );
    assert_eq!(process_fraction(&project, occurrence_id), 0.35);
    assert!(
        project
            .info()
            .process_document
            .layers
            .iter()
            .all(|layer| layer.scope != occurrence)
    );
    project.undo().unwrap();
    assert_eq!(process_fraction(&project, occurrence_id), 0.6);
    assert!(Arc::ptr_eq(&captured, &project.snapshot().process_document));
    assert_eq!(
        project.capture().manifest.next_process_layer,
        high_water.next_process_layer
    );
    assert_eq!(
        project.capture().manifest.next_process_operation,
        high_water.next_process_operation
    );
    project.redo().unwrap();
    edit(&mut project, process_set(occurrence, 0.7));
    let layer = project
        .info()
        .process_document
        .layers
        .last()
        .unwrap()
        .clone();
    assert_eq!(layer.layer_id.get(), high_water.next_process_layer);
    assert_eq!(
        layer.operations[0].operation_id.get(),
        high_water.next_process_operation
    );
}
#[test]
fn process_ordered_operations_erase_disable_reorder_and_update_are_real_transactions() {
    let mut project = imported();
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: Arc::new(manufacturing_intent()),
        },
    );
    let definition = definition_scope(&project);
    let occurrence_id = OccurrenceId::new(1).unwrap();
    edit(&mut project, process_set(definition.clone(), 0.3));
    edit(&mut project, process_set(definition.clone(), 0.5));
    let second = project.info().process_document.layers[1].clone();
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::AddOperation {
                layer_id: second.layer_id,
                selector: ProcessSelector::WholeOwnedVolume,
                interface: None,
                action: ProcessAction::Erase,
            },
        },
    );
    assert_eq!(process_fraction(&project, occurrence_id), 0.3);
    let erased = project.info().process_document.layers[1].operations[1].operation_id;
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::MoveOperation {
                operation_id: erased,
                index: 0,
            },
        },
    );
    assert_eq!(process_fraction(&project, occurrence_id), 0.5);
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::UpdateOperation {
                operation_id: second.operations[0].operation_id,
                selector: ProcessSelector::WholeOwnedVolume,
                interface: None,
                action: ProcessAction::Replace {
                    value: ProcessValue::SparseFraction { fraction: 0.65 },
                },
            },
        },
    );
    assert_eq!(process_fraction(&project, occurrence_id), 0.65);
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::SetLayerEnabled {
                layer_id: second.layer_id,
                enabled: false,
            },
        },
    );
    assert_eq!(process_fraction(&project, occurrence_id), 0.3);
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::SetLayerEnabled {
                layer_id: second.layer_id,
                enabled: true,
            },
        },
    );
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::MoveLayer {
                layer_id: second.layer_id,
                index: 0,
            },
        },
    );
    assert_eq!(process_fraction(&project, occurrence_id), 0.3);
    let first_layer_id = project.info().process_document.layers[1].layer_id;
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::RemoveLayer {
                layer_id: first_layer_id,
            },
        },
    );
    assert_eq!(process_fraction(&project, occurrence_id), 0.65);
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::RemoveOperation {
                operation_id: second.operations[0].operation_id,
            },
        },
    );
    assert_eq!(
        process_fraction(&project, occurrence_id),
        manufacturing_intent().recipe.infill_fraction
    );
    project.undo().unwrap();
    assert_eq!(process_fraction(&project, occurrence_id), 0.65);
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::Reset { scope: definition },
        },
    );
    assert_eq!(
        process_fraction(&project, occurrence_id),
        manufacturing_intent().recipe.infill_fraction
    );
}
#[test]
fn process_edits_invalidate_artifacts_and_reject_stale_prepare_and_publication() {
    let mut project = manufactured();
    let artifact = project.snapshot().manufacturing_artifact.clone().unwrap();
    let original_doc = project.snapshot().process_document.clone();
    let original_bundle = manufacturing_bundle(&project);
    let scope = definition_scope(&project);
    let stale_edit = project.prepare(process_set(scope.clone(), 0.4)).unwrap();
    let stale_publication = project
        .prepare(Edit::PublishManufacturing {
            asset: bundle_asset(&original_bundle),
        })
        .unwrap();
    edit(&mut project, process_set(scope, 0.6));
    assert!(project.snapshot().manufacturing_artifact.is_none());
    let current = project.info();
    assert_eq!(
        project.commit(stale_edit).unwrap_err().code,
        ProjectErrorCode::StaleRevision
    );
    assert_eq!(
        project.commit(stale_publication).unwrap_err().code,
        ProjectErrorCode::StaleRevision
    );
    assert_eq!(
        project
            .prepare(Edit::PublishManufacturing {
                asset: bundle_asset(&original_bundle)
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::StaleRevision
    );
    let mut wrong = original_bundle;
    wrong.provenance.input_revision = project.info().revision;
    assert_eq!(
        project
            .prepare(Edit::PublishManufacturing {
                asset: bundle_asset(&wrong)
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::CorruptAsset
    );
    assert_eq!(project.info(), current);
    project.undo().unwrap();
    assert!(Arc::ptr_eq(
        project.snapshot().manufacturing_artifact.as_ref().unwrap(),
        &artifact
    ));
    assert!(Arc::ptr_eq(
        &project.snapshot().process_document,
        &original_doc
    ));
}
#[test]
fn process_scope_validation_and_occurrence_deletion_cascade_preserve_other_sources() {
    let mut project = imported();
    let definition_id = project.snapshot().sources.keys().next().unwrap().clone();
    let occurrence_id = OccurrenceId::new(1).unwrap();
    let scope = SurfaceScope::Occurrence {
        occurrence_id,
        expected_definition_id: definition_id.clone(),
    };
    edit(
        &mut project,
        process_set(
            SurfaceScope::Definition {
                definition_id: definition_id.clone(),
            },
            0.3,
        ),
    );
    edit(&mut project, process_set(scope.clone(), 0.6));
    let layer_id = project.info().process_document.layers[1].layer_id;
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::SetLayerEnabled {
                layer_id,
                enabled: false,
            },
        },
    );
    edit(
        &mut project,
        Edit::Add {
            definition_id: definition_id.clone(),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    edit(&mut project, Edit::Remove { occurrence_id });
    assert_eq!(project.info().process_document.layers.len(), 1);
    assert!(
        matches!(&project.info().process_document.layers[0].scope, SurfaceScope::Definition { definition_id: id } if id == &definition_id)
    );
    edit(
        &mut project,
        Edit::Remove {
            occurrence_id: OccurrenceId::new(2).unwrap(),
        },
    );
    assert!(project.info().process_document.layers.is_empty());
    assert!(project.snapshot().sources.is_empty());
    project.undo().unwrap();
    let before = project.info();
    for invalid_scope in [
        scope,
        SurfaceScope::Definition {
            definition_id: DefinitionId::from_source_sha256(&[0; 32]),
        },
        SurfaceScope::Occurrence {
            occurrence_id: OccurrenceId::new(2).unwrap(),
            expected_definition_id: DefinitionId::from_source_sha256(&[0; 32]),
        },
    ] {
        assert!(
            project
                .prepare(process_set(invalid_scope.clone(), 0.4))
                .is_err()
        );
        assert!(
            project
                .prepare(Edit::Process {
                    edit: ProcessEdit::Reset {
                        scope: invalid_scope
                    }
                })
                .is_err()
        );
    }
    assert_eq!(project.info(), before);
}

#[test]
fn process_bounds_and_rejected_edits_leave_document_and_allocators_unchanged() {
    let mut project = imported();
    let scope = definition_scope(&project);
    edit(&mut project, process_set(scope.clone(), 0.5));
    let layer_id = project.info().process_document.layers[0].layer_id;
    for _ in 1..MAX_PROCESS_OPERATIONS {
        edit(
            &mut project,
            Edit::Process {
                edit: ProcessEdit::AddOperation {
                    layer_id,
                    selector: ProcessSelector::WholeOwnedVolume,
                    interface: None,
                    action: ProcessAction::Erase,
                },
            },
        );
    }
    let before = project.capture().manifest;
    assert_eq!(
        project
            .prepare(Edit::Process {
                edit: ProcessEdit::AddOperation {
                    layer_id,
                    selector: ProcessSelector::WholeOwnedVolume,
                    interface: None,
                    action: ProcessAction::Erase
                }
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(
        project.prepare(process_set(scope, 0.7)).unwrap_err().code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(project.capture().manifest, before);
    let mut project = imported();
    let scope = definition_scope(&project);
    for _ in 0..MAX_PROCESS_LAYERS {
        edit(&mut project, process_set(scope.clone(), 0.5));
    }
    let before = project.capture().manifest;
    assert_eq!(
        project.prepare(process_set(scope, 0.7)).unwrap_err().code,
        ProjectErrorCode::ResourceLimit
    );
    let operation_id = project.info().process_document.layers[0].operations[0].operation_id;
    assert!(
        project
            .prepare(Edit::Process {
                edit: ProcessEdit::UpdateOperation {
                    operation_id,
                    selector: ProcessSelector::WholeOwnedVolume,
                    interface: None,
                    action: ProcessAction::Replace {
                        value: ProcessValue::SparseFraction { fraction: f64::NAN }
                    }
                }
            })
            .is_err()
    );
    assert!(
        project
            .prepare(Edit::Process {
                edit: ProcessEdit::RemoveOperation {
                    operation_id: ProcessOperationId::new(u32::MAX).unwrap()
                }
            })
            .is_err()
    );
    assert!(
        project
            .prepare(Edit::Process {
                edit: ProcessEdit::MoveLayer {
                    layer_id: project.info().process_document.layers[0].layer_id,
                    index: u32::MAX
                }
            })
            .is_err()
    );
    assert_eq!(project.capture().manifest, before);
}

#[test]
fn normal_process_adjustments_reuse_winning_ids_before_intent_and_reset_inherits() {
    let mut project = imported();
    let definition_id = project.snapshot().sources.keys().next().unwrap().clone();
    let occurrence_id = OccurrenceId::new(1).unwrap();
    let definition = SurfaceScope::Definition {
        definition_id: definition_id.clone(),
    };
    let occurrence = SurfaceScope::Occurrence {
        occurrence_id,
        expected_definition_id: definition_id.clone(),
    };
    let adjust = |project: &mut Project, scope: SurfaceScope, fraction| {
        edit(
            project,
            Edit::Process {
                edit: ProcessEdit::SetSparseFraction { scope, fraction },
            },
        );
    };
    adjust(&mut project, definition.clone(), 0.3);
    let first = project.info().process_document.layers[0].clone();
    let first_counters = project.capture().manifest;
    // Normal adjustments are not layer authoring and must not exhaust the layer cap.
    for index in 0..128 {
        adjust(
            &mut project,
            definition.clone(),
            0.2 + index as f64 / 1000.0,
        );
    }
    let document = project.info().process_document;
    assert_eq!(document.layers.len(), 1);
    assert_eq!(document.layers[0].layer_id, first.layer_id);
    assert_eq!(document.layers[0].operations.len(), 1);
    assert_eq!(
        document.layers[0].operations[0].operation_id,
        first.operations[0].operation_id
    );
    assert_eq!(
        project.capture().manifest.next_process_layer,
        first_counters.next_process_layer
    );
    assert_eq!(
        project.capture().manifest.next_process_operation,
        first_counters.next_process_operation
    );
    assert!(project.snapshot().manufacturing_intent.is_none());
    adjust(&mut project, definition.clone(), 0.3);
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: Arc::new(manufacturing_intent()),
        },
    );
    edit(
        &mut project,
        Edit::Add {
            definition_id,
            pose: RigidPoseMm::IDENTITY,
        },
    );
    adjust(&mut project, occurrence.clone(), 0.4);
    let occurrence_layer = project.info().process_document.layers[1].clone();
    let counters = project.capture().manifest;
    for index in 0..128 {
        adjust(
            &mut project,
            occurrence.clone(),
            0.4 + index as f64 / 1000.0,
        );
    }
    adjust(&mut project, occurrence.clone(), 0.6);
    adjust(&mut project, definition, 0.4);
    let document = project.info().process_document;
    assert_eq!(document.layers.len(), 2);
    assert_eq!(document.layers[1].layer_id, occurrence_layer.layer_id);
    assert_eq!(document.layers[1].operations.len(), 1);
    assert_eq!(
        document.layers[1].operations[0].operation_id,
        occurrence_layer.operations[0].operation_id
    );
    assert_eq!(
        project.capture().manifest.next_process_layer,
        counters.next_process_layer
    );
    assert_eq!(
        project.capture().manifest.next_process_operation,
        counters.next_process_operation
    );
    assert_eq!(process_fraction(&project, occurrence_id), 0.6);
    assert_eq!(project.info().resolved_process[0].inherited.fraction, 0.4);
    assert_eq!(
        process_fraction(&project, OccurrenceId::new(2).unwrap()),
        0.4
    );
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::Reset {
                scope: occurrence.clone(),
            },
        },
    );
    assert_eq!(process_fraction(&project, occurrence_id), 0.4);
    project.undo().unwrap();
    assert_eq!(process_fraction(&project, occurrence_id), 0.6);
    assert_eq!(
        project.info().process_document.layers[1].layer_id,
        occurrence_layer.layer_id
    );
    project.redo().unwrap();
    adjust(&mut project, occurrence, 0.7);
    let new_layer = project.info().process_document.layers[1].clone();
    assert_eq!(new_layer.layer_id.get(), counters.next_process_layer);
    assert_eq!(
        new_layer.operations[0].operation_id.get(),
        counters.next_process_operation
    );
}

#[test]
fn box_adjustments_reuse_ids_change_bounds_and_keep_whole_values_truthful() {
    let mut project = imported();
    let definition_id = project.snapshot().sources.keys().next().unwrap().clone();
    let occurrence_id = OccurrenceId::new(1).unwrap();
    let scope = SurfaceScope::Definition {
        definition_id: definition_id.clone(),
    };
    let set = |scope, min, max, fraction, interface| Edit::Process {
        edit: ProcessEdit::SetBoxSparseFraction {
            scope,
            min,
            max,
            fraction,
            interface,
        },
    };
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::SetSparseFraction {
                scope: scope.clone(),
                fraction: 0.3,
            },
        },
    );
    edit(
        &mut project,
        set(scope.clone(), [0.0; 3], [10.0; 3], 0.6, None),
    );
    let initial = project.capture().manifest;
    let original = initial.process_document.layers[1].clone();
    for index in 0..(MAX_PROCESS_LAYERS * 2) {
        edit(
            &mut project,
            set(
                scope.clone(),
                [1.0; 3],
                [11.0; 3],
                0.4 + (index % 3) as f64 * 0.1,
                Some(ProcessInterfacePermission::SeparatorWall),
            ),
        );
    }
    let adjusted = project.capture().manifest;
    assert_eq!(adjusted.next_process_layer, initial.next_process_layer);
    assert_eq!(
        adjusted.next_process_operation,
        initial.next_process_operation
    );
    assert_eq!(adjusted.process_document.layers.len(), 2);
    assert_eq!(
        adjusted.process_document.layers[1].layer_id,
        original.layer_id
    );
    assert_eq!(
        adjusted.process_document.layers[1].operations[0].operation_id,
        original.operations[0].operation_id
    );
    assert_eq!(
        adjusted
            .process_document
            .resolve_definition(&definition_id, 0.2)
            .fraction,
        0.3
    );
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::SetSparseFraction {
                scope: scope.clone(),
                fraction: 0.35,
            },
        },
    );
    let document = project.snapshot().process_document.clone();
    assert_eq!(document.layers.len(), 2);
    assert_eq!(document.layers[1], adjusted.process_document.layers[1]);
    assert_eq!(
        document
            .resolve(&definition_id, occurrence_id, 0.2)
            .fraction,
        0.35
    );
    assert_eq!(
        document
            .resolve_at(&definition_id, occurrence_id, 0.2, [0.0; 3])
            .fraction,
        0.35
    );
    assert_eq!(
        document
            .resolve_at(&definition_id, occurrence_id, 0.2, [5.0; 3])
            .provenance
            .unwrap()
            .operation_id,
        original.operations[0].operation_id
    );
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: Arc::new(manufacturing_intent()),
        },
    );
    assert_eq!(project.info().resolved_process[0].value.fraction, 0.35);
    assert_eq!(project.info().process_document, *document);
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::Reset {
                scope: scope.clone(),
            },
        },
    );
    assert!(project.info().process_document.layers.is_empty());
    project.undo().unwrap();
    assert_eq!(project.info().process_document, *document);
    project.redo().unwrap();
    edit(&mut project, set(scope, [0.0; 3], [2.0; 3], 0.8, None));
    let replacement = project.capture().manifest;
    assert_eq!(
        replacement.process_document.layers[0].layer_id.get(),
        adjusted.next_process_layer
    );
    assert_eq!(
        replacement.process_document.layers[0].operations[0]
            .operation_id
            .get(),
        adjusted.next_process_operation
    );
}

#[test]
fn box_authoring_erases_disable_and_bad_edits_preserve_transaction_invariants() {
    let mut project = imported();
    let scope = definition_scope(&project);
    let set = |scope, min, max| Edit::Process {
        edit: ProcessEdit::SetBoxSparseFraction {
            scope,
            min,
            max,
            fraction: 0.5,
            interface: None,
        },
    };
    edit(&mut project, set(scope.clone(), [0.0; 3], [1.0; 3]));
    let first = project.info().process_document.layers[0].clone();
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::AddOperation {
                layer_id: first.layer_id,
                selector: first.operations[0].selector,
                action: ProcessAction::Erase,
                interface: None,
            },
        },
    );
    edit(&mut project, set(scope.clone(), [0.0; 3], [2.0; 3]));
    let second = project.info().process_document.layers[1].clone();
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::SetLayerEnabled {
                layer_id: second.layer_id,
                enabled: false,
            },
        },
    );
    edit(&mut project, set(scope.clone(), [0.0; 3], [3.0; 3]));
    assert_eq!(project.info().process_document.layers.len(), 3);
    let before = project.capture().manifest;
    for (min, max) in [
        ([0.0; 3], [0.0; 3]),
        ([f64::NAN; 3], [1.0; 3]),
        ([0.0; 3], [f64::INFINITY; 3]),
    ] {
        assert!(project.prepare(set(scope.clone(), min, max)).is_err());
    }
    assert!(
        project
            .prepare(set(
                SurfaceScope::Occurrence {
                    occurrence_id: OccurrenceId::new(1).unwrap(),
                    expected_definition_id: DefinitionId::from_source_sha256(&[99; 32]),
                },
                [0.0; 3],
                [1.0; 3]
            ))
            .is_err()
    );
    assert_eq!(project.capture().manifest, before);
    edit(
        &mut project,
        Edit::Process {
            edit: ProcessEdit::Reset { scope },
        },
    );
    assert!(project.info().process_document.layers.is_empty());
    project.undo().unwrap();
    assert_eq!(
        project.capture().manifest.process_document,
        before.process_document
    );
    assert_eq!(
        project.capture().manifest.next_process_operation,
        before.next_process_operation
    );
}

#[test]
fn box_adjustment_refuses_ambiguous_targets_without_mutating_allocators() {
    let mut project = imported();
    let scope = definition_scope(&project);
    for min in [[0.0; 3], [2.0; 3]] {
        edit(
            &mut project,
            Edit::Process {
                edit: ProcessEdit::AddLayer {
                    scope: scope.clone(),
                    selector: ProcessSelector::SourceBoxMm {
                        min,
                        max: min.map(|value| value + 1.0),
                    },
                    action: ProcessAction::Replace {
                        value: ProcessValue::SparseFraction { fraction: 0.5 },
                    },
                    interface: None,
                },
            },
        );
    }
    let before = project.capture().manifest;
    assert_eq!(
        project
            .prepare(Edit::Process {
                edit: ProcessEdit::SetBoxSparseFraction {
                    scope,
                    min: [0.0; 3],
                    max: [3.0; 3],
                    fraction: 0.6,
                    interface: None,
                },
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::InvalidProject
    );
    assert_eq!(project.capture().manifest, before);
}

pub(crate) fn palette_asset(name: &str) -> Arc<PaletteAsset> {
    let document = PaletteDocument {
        name: "Test catalog".into(),
        source_url: "https://example.org/catalog".into(),
        source_revision: "fixture-1".into(),
        license: "CC0-1.0".into(),
        conversion: PALETTE_CONVERSION.into(),
        rows: vec![PaletteRow {
            key: "red/catalog".into(),
            material_id: "red".into(),
            evidence_id: "catalog".into(),
            name: "Red".into(),
            evidence: AppearanceEvidence::CatalogEstimate {
                srgb: [1.0, 0.0, 0.0],
            },
        }],
    };
    let original = serde_json::to_vec_pretty(&document).unwrap();
    let canonical = document.canonical_bytes().unwrap();
    let record = PaletteRecord::new(&document, &original, &canonical, name.into()).unwrap();
    Arc::new(PaletteAsset::from_document(record, original, canonical, document).unwrap())
}

pub(crate) fn appearance_target() -> AppearanceTarget {
    AppearanceTarget {
        color: AppearanceColor::Srgb {
            channels: [1.0, 0.0, 0.0],
        },
        delta_e00_tolerance: 2.0,
        lightness_tolerance: None,
        conditions: AppearanceConditions::default(),
        evidence_scope: EvidenceScope::CatalogEstimates,
    }
}

pub(crate) fn appearance_report(
    asset: &PaletteAsset,
    target: AppearanceTarget,
) -> Arc<AppearanceReport> {
    let limits = SearchLimits::default();
    let row = &asset.document().rows[0];
    Arc::new(AppearanceReport {
        producer: APPEARANCE_PRODUCER.into(),
        input_hash: appearance_input_hash(&asset.record().canonical_hash, &target, limits).unwrap(),
        palette_hash: asset.record().canonical_hash.clone(),
        target,
        limits,
        total_rows: 1,
        visits: vec![AppearanceVisit {
            key: row.key.clone(),
            evidence_hash: row.evidence_hash().unwrap(),
            assessment: RowAssessment::Assessed {
                evidence: AssessedEvidence::CatalogEstimate,
                delta_e00: 0.0,
                delta_lightness: 0.0,
                within_tolerance: true,
            },
        }],
        alternatives: vec![AppearanceAlternative {
            key: row.key.clone(),
            name: row.name.clone(),
        }],
        alternatives_truncated: false,
        status: AppearanceStatus::Complete {
            outcome: AppearanceOutcome::AssessedMatch,
        },
    })
}

pub(crate) fn commit_appearance(project: &mut Project, edit: Edit) {
    let prepared = project.prepare(edit).unwrap();
    project.commit(prepared).unwrap();
}

#[test]
fn appearance_transactions_preserve_manufacturing_and_restore_exact_history() {
    let mut project = manufactured();
    let before = project.snapshot();
    let artifact = before.manufacturing_artifact.as_ref().unwrap().clone();
    let asset = palette_asset("first.json");
    commit_appearance(
        &mut project,
        Edit::ImportAppearancePalette {
            asset: asset.clone(),
        },
    );
    assert!(project.appearance_study().report.is_none());
    let imported_state = project.snapshot();
    let target = appearance_target();
    commit_appearance(
        &mut project,
        Edit::SetAppearanceTarget {
            target: target.clone(),
            limits: SearchLimits::default(),
        },
    );
    assert!(project.appearance_study().selection.is_none());
    let report = appearance_report(&asset, target);
    commit_appearance(
        &mut project,
        Edit::AcceptAppearanceReport {
            report: report.clone(),
            selection: Some("red/catalog".into()),
        },
    );
    let selected = project.snapshot();
    assert!(Arc::ptr_eq(
        selected.appearance_study.report.as_ref().unwrap(),
        &report
    ));
    for state in [&imported_state, &selected, &project.snapshot()] {
        assert!(Arc::ptr_eq(
            state.manufacturing_artifact.as_ref().unwrap(),
            &artifact
        ));
        assert_eq!(
            state
                .manufacturing_artifact
                .as_ref()
                .unwrap()
                .record
                .input_hash,
            artifact.record.input_hash
        );
        assert_eq!(
            state.manufacturing_artifact.as_ref().unwrap().bundle,
            artifact.bundle
        );
        assert_eq!(state.occurrences, before.occurrences);
    }
    project.undo().unwrap();
    assert!(project.appearance_study().report.is_none());
    project.redo().unwrap();
    assert!(Arc::ptr_eq(
        &project.snapshot().appearance_study,
        &selected.appearance_study
    ));
    let mut changed = appearance_target();
    changed.delta_e00_tolerance = 3.0;
    commit_appearance(
        &mut project,
        Edit::SetAppearanceTarget {
            target: changed,
            limits: SearchLimits::default(),
        },
    );
    assert!(project.appearance_study().report.is_none());
    assert!(project.appearance_study().report_record.is_none());
    assert!(project.appearance_study().selection.is_none());
    assert!(
        project
            .prepare(Edit::AcceptAppearanceReport {
                report,
                selection: None
            })
            .is_err()
    );
}

#[test]
fn appearance_first_admission_staleness_and_retained_prepared_capacity() {
    let mut project = Project::new();
    let first = palette_asset("first.json");
    let prepared = project
        .prepare(Edit::ImportAppearancePalette {
            asset: first.clone(),
        })
        .unwrap();
    let retained = project.retained_appearance_bytes().unwrap();
    assert!(
        retained
            >= first.original().capacity()
                + first.canonical().capacity()
                + first.prepared().allocated_bytes()
    );
    let candidate = project
        .prepare(Edit::ImportAppearancePalette {
            asset: palette_asset("later.json"),
        })
        .unwrap();
    assert!(Arc::ptr_eq(
        candidate
            .snapshot()
            .appearance_palettes
            .values()
            .next()
            .unwrap(),
        &first
    ));
    project.commit(candidate).unwrap();
    assert_eq!(
        project.appearance_study().palette.as_ref().unwrap().name,
        "first.json"
    );
    assert_eq!(
        project.commit(prepared).unwrap_err().code,
        ProjectErrorCode::StaleRevision
    );
    let foreign = Project::new()
        .prepare(Edit::SetAppearanceTarget {
            target: appearance_target(),
            limits: SearchLimits::default(),
        })
        .unwrap();
    assert_eq!(
        project.commit(foreign).unwrap_err().code,
        ProjectErrorCode::StaleRevision
    );
    project.undo().unwrap();
    assert!(project.appearance_study().palette.is_none());
    assert!(project.retained_appearance_bytes().unwrap() >= retained);
}

#[test]
fn appearance_rejects_corrupt_assets_incomplete_reports_and_unknown_selection() {
    let asset = palette_asset("palette.json");
    let mut bytes = asset.original().as_ref().clone();
    bytes[0] ^= 1;
    assert_eq!(
        PaletteAsset::new(
            asset.record().clone(),
            bytes,
            asset.canonical().as_ref().clone()
        )
        .unwrap_err()
        .code,
        ProjectErrorCode::CorruptAsset
    );
    let mut project = Project::new();
    commit_appearance(
        &mut project,
        Edit::ImportAppearancePalette {
            asset: asset.clone(),
        },
    );
    commit_appearance(
        &mut project,
        Edit::SetAppearanceTarget {
            target: appearance_target(),
            limits: SearchLimits::default(),
        },
    );
    let report = appearance_report(&asset, appearance_target());
    let original = project.info();
    assert!(
        project
            .prepare(Edit::AcceptAppearanceReport {
                report: report.clone(),
                selection: Some("missing".into())
            })
            .is_err()
    );
    let mut incomplete = (*report).clone();
    incomplete.status = AppearanceStatus::Cancelled;
    incomplete.visits.clear();
    incomplete.alternatives.clear();
    assert!(
        project
            .prepare(Edit::AcceptAppearanceReport {
                report: Arc::new(incomplete),
                selection: None
            })
            .is_err()
    );
    let mut bad = (*report).clone();
    bad.producer = "foreign".into();
    assert!(
        project
            .prepare(Edit::AcceptAppearanceReport {
                report: Arc::new(bad),
                selection: None
            })
            .is_err()
    );
    assert_eq!(project.info(), original);
}

#[test]
fn appearance_budget_charges_incoming_capacity_even_when_identity_is_retained() {
    let mut project = Project::new();
    let asset = palette_asset("first.json");
    commit_appearance(
        &mut project,
        Edit::ImportAppearancePalette {
            asset: asset.clone(),
        },
    );
    let mut original = Vec::with_capacity(MAX_APPEARANCE_RETAINED_BYTES);
    original.extend_from_slice(asset.original());
    let oversized = Arc::new(
        PaletteAsset::from_document(
            asset.record().clone(),
            original,
            asset.canonical().as_ref().clone(),
            asset.document().clone(),
        )
        .unwrap(),
    );
    let before = project.info();
    assert_eq!(
        project
            .prepare(Edit::ImportAppearancePalette { asset: oversized })
            .unwrap_err()
            .code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(project.info(), before);
}

#[test]
fn appearance_acceptance_rejects_complete_report_that_exceeds_aggregate_manifest_budget() {
    let mut document = palette_asset("template.json").document().clone();
    document.rows = (0..MAX_PALETTE_ROWS)
        .map(|index| {
            let material_id = format!("material-{index:04}-abcdefghijklmnop");
            let evidence_id = "evidence-abcdefghijklmnop".to_owned();
            PaletteRow {
                key: format!("{material_id}/{evidence_id}"),
                material_id,
                evidence_id,
                name: "Synthetic catalog capacity row".into(),
                evidence: AppearanceEvidence::CatalogEstimate { srgb: [0.0; 3] },
            }
        })
        .collect();
    let canonical = document.canonical_bytes().unwrap();
    let original = canonical.clone();
    let record = PaletteRecord::new(&document, &original, &canonical, "large.json".into()).unwrap();
    let asset =
        Arc::new(PaletteAsset::from_document(record, original, canonical, document).unwrap());
    let mut project = Project::new();
    commit_appearance(
        &mut project,
        Edit::ImportAppearancePalette {
            asset: asset.clone(),
        },
    );
    let target = appearance_target();
    let limits = SearchLimits::default();
    commit_appearance(
        &mut project,
        Edit::SetAppearanceTarget {
            target: target.clone(),
            limits,
        },
    );
    let report = Arc::new(AppearanceReport {
        producer: APPEARANCE_PRODUCER.into(),
        input_hash: appearance_input_hash(&asset.record().canonical_hash, &target, limits).unwrap(),
        palette_hash: asset.record().canonical_hash.clone(),
        target,
        limits,
        total_rows: MAX_PALETTE_ROWS as u32,
        visits: asset
            .document()
            .rows
            .iter()
            .map(|row| AppearanceVisit {
                key: row.key.clone(),
                evidence_hash: row.evidence_hash().unwrap(),
                assessment: RowAssessment::Assessed {
                    evidence: AssessedEvidence::CatalogEstimate,
                    delta_e00: 123.456,
                    delta_lightness: 50.0,
                    within_tolerance: false,
                },
            })
            .collect(),
        alternatives: asset
            .document()
            .rows
            .iter()
            .take(MAX_APPEARANCE_ALTERNATIVES)
            .map(|row| AppearanceAlternative {
                key: row.key.clone(),
                name: row.name.clone(),
            })
            .collect(),
        alternatives_truncated: true,
        status: AppearanceStatus::Complete {
            outcome: AppearanceOutcome::AssessedMismatch,
        },
    });
    let encoded = report.encode().unwrap();
    assert!(encoded.len() <= MAX_APPEARANCE_REPORT_BYTES);
    let mut candidate = project.capture().manifest;
    candidate.appearance_study.report = Some(report.clone());
    candidate.appearance_study.report_record = Some(report.record(&encoded).unwrap());
    assert!(
        serde_json::to_vec_pretty(&candidate).unwrap().len() > MAX_PROJECT_MANIFEST_BYTES as usize
    );
    let before = project.info();
    assert_eq!(
        project
            .prepare(Edit::AcceptAppearanceReport {
                report,
                selection: None
            })
            .unwrap_err()
            .code,
        ProjectErrorCode::ResourceLimit
    );
    assert_eq!(project.info(), before);
}

#[test]
fn appearance_distinct_assets_and_reports_are_retained_across_undo_redo_and_staging() {
    let mut project = Project::new();
    let first = palette_asset("first.json");
    commit_appearance(
        &mut project,
        Edit::ImportAppearancePalette {
            asset: first.clone(),
        },
    );
    let initial_bytes = project.retained_appearance_bytes().unwrap();
    let mut document = first.document().clone();
    document.rows[0].name = "Second admitted palette".into();
    let canonical = document.canonical_bytes().unwrap();
    let original = canonical.clone();
    let record =
        PaletteRecord::new(&document, &original, &canonical, "second.json".into()).unwrap();
    let second =
        Arc::new(PaletteAsset::from_document(record, original, canonical, document).unwrap());
    let staged = project
        .prepare(Edit::ImportAppearancePalette {
            asset: second.clone(),
        })
        .unwrap();
    assert!(project.retained_appearance_bytes().unwrap() > initial_bytes);
    drop(staged);
    assert_eq!(project.retained_appearance_bytes().unwrap(), initial_bytes);
    commit_appearance(
        &mut project,
        Edit::ImportAppearancePalette {
            asset: second.clone(),
        },
    );
    let both_bytes = project.retained_appearance_bytes().unwrap();
    assert!(
        both_bytes
            >= initial_bytes
                + second.original().capacity()
                + second.canonical().capacity()
                + second.prepared().allocated_bytes()
    );
    project.undo().unwrap();
    assert!(Arc::ptr_eq(
        project
            .snapshot()
            .appearance_palettes
            .values()
            .next()
            .unwrap(),
        &first
    ));
    assert_eq!(project.retained_appearance_bytes().unwrap(), both_bytes);
    project.redo().unwrap();
    assert!(Arc::ptr_eq(
        project
            .snapshot()
            .appearance_palettes
            .values()
            .next()
            .unwrap(),
        &second
    ));
    assert_eq!(project.retained_appearance_bytes().unwrap(), both_bytes);
}

#[test]
fn manifest_capacity_guard_reserves_counter_growth_not_a_nested_recovery_document() {
    // Isolate the serialization guard from domain validation with one variable
    // string; real report admission is exercised by the aggregate-budget test.
    let mut manifest = Project::new().capture().manifest;
    manifest.appearance_study.selection = Some(String::new());
    let base = serde_json::to_vec_pretty(&manifest).unwrap().len();
    manifest.appearance_study.selection =
        Some("x".repeat(MAX_PROJECT_MANIFEST_BYTES as usize - base - 100));
    assert!(
        serde_json::to_vec_pretty(&manifest).unwrap().len() < MAX_PROJECT_MANIFEST_BYTES as usize
    );
    assert!(validate_manifest_size(&manifest).is_ok());
    manifest.appearance_study.selection =
        Some("x".repeat(MAX_PROJECT_MANIFEST_BYTES as usize - base - 44));
    assert_eq!(
        validate_manifest_size(&manifest).unwrap_err().code,
        ProjectErrorCode::ResourceLimit
    );
}

#[test]
fn scoped_interior_policy_is_cas_bound_and_preserves_captured_settings_and_history() {
    use spiling_contracts::manufacturing::*;
    let mut project = imported();
    let mut intent: ManufacturingIntent = serde_json::from_str(include_str!(
        "../../../fixtures/manufacturing/mixed-width-combined.intent.json"
    ))
    .unwrap();
    let occurrence = project
        .snapshot()
        .occurrences
        .values()
        .next()
        .unwrap()
        .clone();
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    job.assignments[0].occurrence_id = occurrence.occurrence_id;
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: Arc::new(intent.clone()),
        },
    );
    let pin = InteriorToolOverride {
        enabled: true,
        value: InteriorToolPolicy::PrimaryOnly,
    };
    let change = InteriorToolPolicyEdit {
        occurrence_id: occurrence.occurrence_id,
        expected_definition_id: occurrence.definition_id.clone(),
        expected: None,
        value: Some(pin),
    };
    edit(
        &mut project,
        Edit::SetInteriorToolPolicy {
            edit: change.clone(),
        },
    );
    let mut expected = intent.clone();
    let JobWorkflow::FixedDualMarlin { job } = &mut expected.printer.workflow else {
        unreachable!()
    };
    job.assignments[0]
        .interior
        .as_mut()
        .unwrap()
        .policy_override = Some(pin);
    let captured_context = if let JobWorkflow::FixedDualMarlin { job } = &project
        .snapshot()
        .manufacturing_intent
        .as_ref()
        .unwrap()
        .printer
        .workflow
    {
        job.assignments[0]
            .interior
            .as_ref()
            .unwrap()
            .policy_context
            .clone()
    } else {
        unreachable!()
    };
    assert!(captured_context.is_some());
    job.assignments[0].interior.as_mut().unwrap().policy_context = captured_context;
    assert_eq!(
        project.snapshot().manufacturing_intent.as_deref(),
        Some(&expected)
    );
    let snapshot = project.snapshot();
    for bad in [
        change.clone(),
        InteriorToolPolicyEdit {
            expected_definition_id: DefinitionId::from_source_sha256(&[42; 32]),
            expected: Some(pin),
            ..change.clone()
        },
        InteriorToolPolicyEdit {
            occurrence_id: OccurrenceId::new(99).unwrap(),
            expected: Some(pin),
            ..change.clone()
        },
    ] {
        assert!(
            project
                .prepare(Edit::SetInteriorToolPolicy { edit: bad })
                .is_err()
        );
        assert!(Arc::ptr_eq(&snapshot, &project.snapshot()));
    }
    project.undo().unwrap();
    assert_eq!(
        project.snapshot().manufacturing_intent.as_deref(),
        Some(&intent)
    );
    project.redo().unwrap();
    assert_eq!(
        project.snapshot().manufacturing_intent.as_deref(),
        Some(&expected)
    );
    // Disabled and equal-default pins remain authored data; defaults remove only this pin.
    for value in [
        Some(InteriorToolOverride {
            enabled: false,
            ..pin
        }),
        Some(InteriorToolOverride {
            enabled: true,
            value: InteriorToolPolicy::Automatic,
        }),
        None,
    ] {
        let current = if let JobWorkflow::FixedDualMarlin { job } = &project
            .snapshot()
            .manufacturing_intent
            .as_ref()
            .unwrap()
            .printer
            .workflow
        {
            job.assignments[0]
                .interior
                .as_ref()
                .unwrap()
                .policy_override
        } else {
            unreachable!()
        };
        edit(
            &mut project,
            Edit::SetInteriorToolPolicy {
                edit: InteriorToolPolicyEdit {
                    expected: current,
                    value,
                    ..change.clone()
                },
            },
        );
    }
    assert_eq!(
        project.snapshot().manufacturing_intent.as_deref(),
        Some(&intent)
    );
}

#[test]
fn policy_reassessment_requires_changed_semantics_and_never_mutates_current() {
    use spiling_contracts::manufacturing::*;
    let mut project = imported();
    let intent: ManufacturingIntent = serde_json::from_str(include_str!(
        "../../../fixtures/manufacturing/mixed-width-combined.intent.json"
    ))
    .unwrap();
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: Arc::new(intent),
        },
    );
    let occurrence = project
        .snapshot()
        .occurrences
        .values()
        .next()
        .unwrap()
        .clone();
    let pin = InteriorToolOverride {
        enabled: true,
        value: InteriorToolPolicy::PrimaryOnly,
    };
    let change = InteriorToolPolicyEdit {
        occurrence_id: occurrence.occurrence_id,
        expected_definition_id: occurrence.definition_id,
        expected: None,
        value: Some(pin),
    };
    edit(
        &mut project,
        Edit::SetInteriorToolPolicy {
            edit: change.clone(),
        },
    );
    assert!(
        interior_policy_opportunity(&project.snapshot())
            .unwrap()
            .is_none(),
        "a deliberate new pin must not nag"
    );
    let mut changed = project
        .snapshot()
        .manufacturing_intent
        .as_ref()
        .unwrap()
        .as_ref()
        .clone();
    if let JobWorkflow::FixedDualMarlin { job } = &mut changed.printer.workflow {
        job.interior_goal
            .as_mut()
            .unwrap()
            .minimum_modeled_saving_seconds = 2.0;
    }
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: Arc::new(changed),
        },
    );
    let baseline = project.snapshot();
    let opportunity = interior_policy_opportunity(&baseline).unwrap().unwrap();
    let trial = interior_policy_trial(&baseline, &opportunity).unwrap();
    assert!(Arc::ptr_eq(&baseline, &project.snapshot()));
    assert!(trial.manufacturing_artifact.is_none());
    let mut released = baseline
        .manufacturing_intent
        .as_ref()
        .unwrap()
        .as_ref()
        .clone();
    if let JobWorkflow::FixedDualMarlin { job } = &mut released.printer.workflow {
        let b = job.assignments[0].interior.as_mut().unwrap();
        b.policy_override = None;
        b.policy_context = None;
    }
    assert_eq!(trial.manufacturing_intent.as_deref(), Some(&released));
    for bad in [
        InteriorPolicyOpportunity {
            input_hash: SourceHash::from_bytes(b"stale inputs"),
            ..opportunity.clone()
        },
        InteriorPolicyOpportunity {
            edit: InteriorToolPolicyEdit {
                expected_definition_id: DefinitionId::from_source_sha256(&[99; 32]),
                ..opportunity.edit.clone()
            },
            ..opportunity.clone()
        },
    ] {
        assert!(interior_policy_trial(&baseline, &bad).is_err());
    }
    // Reaffirming the same deliberate pin records the new context and suppresses it.
    edit(
        &mut project,
        Edit::SetInteriorToolPolicy {
            edit: InteriorToolPolicyEdit {
                expected: Some(pin),
                ..change
            },
        },
    );
    assert!(
        interior_policy_opportunity(&project.snapshot())
            .unwrap()
            .is_none()
    );
    assert!(interior_policy_trial(&project.snapshot(), &opportunity).is_err());
    project.undo().unwrap();
    assert_eq!(
        interior_policy_opportunity(&project.snapshot()).unwrap(),
        Some(opportunity)
    );
}

#[test]
fn cad_revision_reload_remaps_overlays_face_rules_and_analysis_with_atomic_undo() {
    let mut project = Project::new();
    let v1_source = asset(
        b"ISO-10303-21; /* bracket v1 */ END-ISO-10303-21;".to_vec(),
        "bracket-v1.step",
    );
    let v1_def = v1_source.record.definition_id.clone();
    edit(
        &mut project,
        Edit::Import {
            source: v1_source.clone(),
            pose: RigidPoseMm::IDENTITY,
        },
    );
    let occ_id = *project.snapshot().occurrences.keys().next().unwrap();
    let layout_id = project.snapshot().focused_layout.clone();

    let preserved_v1 = FaceId::from_step_entity(10).unwrap();
    let removed_v1 = FaceId::from_step_entity(20).unwrap();
    let preserved_v2 = FaceId::from_step_entity(101).unwrap();

    // Attach surface overlays on both faces.
    edit(
        &mut project,
        Edit::AddSurfaceFinish {
            scope: SurfaceScope::Occurrence {
                occurrence_id: occ_id,
                expected_definition_id: v1_def.clone(),
            },
            face_id: preserved_v1.clone(),
            finish: SurfaceFinish::Smooth,
        },
    );
    edit(
        &mut project,
        Edit::AddSurfaceFinish {
            scope: SurfaceScope::Definition {
                definition_id: v1_def.clone(),
            },
            face_id: removed_v1.clone(),
            finish: SurfaceFinish::Smooth,
        },
    );

    // Attach semantic face rules on both faces.
    let mut m_intent = manufacturing_intent();
    m_intent.recipe.face_rules = vec![
        SemanticFaceRule {
            occurrence_id: occ_id,
            face_id: preserved_v1.clone(),
            kind: FaceRuleKind::CosmeticNoSeam,
        },
        SemanticFaceRule {
            occurrence_id: occ_id,
            face_id: removed_v1.clone(),
            kind: FaceRuleKind::IronTop,
        },
    ];
    edit(
        &mut project,
        Edit::SetManufacturingIntent {
            intent: Arc::new(m_intent),
        },
    );

    // Attach an analysis case referencing both faces.
    let case_id = spiling_contracts::analysis::AnalysisCaseId::new();
    edit(
        &mut project,
        Edit::Analysis {
            edit: spiling_contracts::analysis::AnalysisEdit::Put {
                case: spiling_contracts::analysis::AnalysisCase {
                    id: case_id.clone(),
                    name: "Bracket load".into(),
                    layout_id,
                    occurrence_id: occ_id,
                    definition_id: v1_def.clone(),
                    source_hash: v1_source.record.provenance.source_hash.clone(),
                    mode: spiling_contracts::analysis::AnalysisMode::Basic,
                    loads: vec![spiling_contracts::analysis::AnalysisFaceLoad {
                        face_id: preserved_v1.clone(),
                        footprint: spiling_contracts::analysis::load::ForceFootprint::WholeFace {},
                        force_n: [0.0, 0.0, -25.0],
                        moment_n_mm: [0.0; 3],
                    }],
                    restraints: vec![spiling_contracts::analysis::AnalysisFaceRestraint {
                        face_id: removed_v1.clone(),
                        fixed_translation: [true, true, true],
                    }],
                    fasteners: Vec::new(),
                },
            },
        },
    );

    // Execute atomic v1 -> v2 CAD revision reload.
    let v2_source = asset(
        b"ISO-10303-21; /* bracket v2 */ END-ISO-10303-21;".to_vec(),
        "bracket-v2.step",
    );
    let v2_def = v2_source.record.definition_id.clone();
    let mut remapping = BTreeMap::new();
    remapping.insert(preserved_v1.clone(), Some(preserved_v2.clone()));
    remapping.insert(removed_v1.clone(), None);

    edit(
        &mut project,
        Edit::ReloadDefinition {
            old_definition_id: v1_def.clone(),
            new_source: v2_source.clone(),
            face_remapping: remapping,
        },
    );

    let snap = project.snapshot();
    assert!(!snap.sources.contains_key(&v1_def));
    assert!(snap.sources.contains_key(&v2_def));
    assert_eq!(snap.occurrences[&occ_id].definition_id, v2_def);
    assert_eq!(snap.surface_overlays.layers.len(), 1);
    assert_eq!(snap.surface_overlays.layers[0].face_id, preserved_v2);
    let rules = &snap
        .manufacturing_intent
        .as_ref()
        .unwrap()
        .recipe
        .face_rules;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].face_id, preserved_v2);
    let reloaded_case = &snap.analysis.cases[0].case;
    assert_eq!(reloaded_case.definition_id, v2_def);
    assert_eq!(reloaded_case.loads.len(), 1);
    assert_eq!(reloaded_case.loads[0].face_id, preserved_v2);
    assert!(reloaded_case.restraints.is_empty());

    // Atomic Undo restores v1 and every original face binding in one step.
    project.undo().unwrap();
    let undone = project.snapshot();
    assert!(undone.sources.contains_key(&v1_def));
    assert_eq!(undone.occurrences[&occ_id].definition_id, v1_def);
    assert_eq!(undone.surface_overlays.layers.len(), 2);
    assert_eq!(
        undone
            .manufacturing_intent
            .as_ref()
            .unwrap()
            .recipe
            .face_rules
            .len(),
        2
    );
    assert_eq!(undone.analysis.cases[0].case.loads[0].face_id, preserved_v1);
    assert_eq!(
        undone.analysis.cases[0].case.restraints[0].face_id,
        removed_v1
    );

    // Redo cleanly reapplies v2.
    project.redo().unwrap();
    let redone = project.snapshot();
    assert!(redone.sources.contains_key(&v2_def));
    assert_eq!(redone.surface_overlays.layers[0].face_id, preserved_v2);
}
