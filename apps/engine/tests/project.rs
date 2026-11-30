// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use spiling_contracts::{
    NativeOperationView, display::validate_section_chunk, geometry::*, project::*,
};
use spiling_engine_client::{ClientError, EngineClient};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::{process::Command, time::timeout};

#[path = "project/fastener.rs"]
mod fastener;
mod support;
use support::{copy_project, manifest, write_manifest};

const ENGINE: &str = env!("CARGO_BIN_EXE_spiling-engine");

#[tokio::test]
async fn headless_saved_open_preserves_content_and_can_publish_preview_without_reimport() {
    let workspace = Workspace::new();
    let source = workspace.source("through-hole.step");
    let path = workspace.path("headless.spil");
    let copied = workspace.path("headless-copy.spil");
    let mut writer = spawn().await;
    import(&mut writer, &source, RigidPoseMm::IDENTITY).await;
    let original = records(&mut writer).await;
    let saved = save(&mut writer, Some(&path)).await;
    writer.shutdown().await.unwrap();
    std::fs::remove_file(source).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mut client = spawn().await;
    for display in [SourceDisplayDemand::None, SourceDisplayDemand::Preview] {
        let summary = scene(&mut client).await;
        let ProjectResponse::OperationAccepted { operation } = client
            .project(ProjectCommand::Open {
                display,
                session_id: summary.session_id,
                base_revision: summary.revision,
                path: native(if display == SourceDisplayDemand::None {
                    &path
                } else {
                    &copied
                }),
                read_only: display == SourceDisplayDemand::Preview,
                recover_previous: false,
                discard_changes: false,
            })
            .await
            .unwrap()
        else {
            panic!("open expected")
        };
        completed_scene(wait_job(&mut client, operation.name).await);
        let current = info(&mut client).await;
        assert!(!current.dirty);
        assert_eq!(current.revision, saved.revision);
        let (definitions, occurrences) = records(&mut client).await;
        assert_eq!(definitions[0].provenance, original.0[0].provenance);
        assert_eq!(occurrences[0].pose, original.1[0].pose);
        match display {
            SourceDisplayDemand::None => {
                assert!(definitions.iter().all(|definition| matches!(
                    definition.display,
                    DefinitionDisplay::NotRequested
                )))
            }
            SourceDisplayDemand::Preview => assert!(
                definitions
                    .iter()
                    .all(|definition| matches!(definition.display, DefinitionDisplay::Mesh { .. }))
            ),
        }
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        if display == SourceDisplayDemand::None {
            assert_eq!(
                save(&mut client, Some(&copied)).await.revision,
                saved.revision
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }
    client.shutdown().await.unwrap();
}

#[test]
fn force_tool_native_disk_changes_rhs_and_survives_portable_source_absent_return() {
    std::thread::Builder::new()
        .name("native-force-tool".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(force_tool_check()));
        })
        .unwrap()
        .join()
        .unwrap();
}
async fn force_tool_check() {
    use spiling_contracts::analysis::{
        fields::AnalysisFields, load::ForceFootprint, mechanics::*, *,
    };
    let workspace = Workspace::new();
    let source = workspace.source("analysis-hook.step");
    let path = workspace.path("contact.spil");
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let scene = import(&mut client, &source, RigidPoseMm::IDENTITY).await;
    let (definitions, occurrences) = records(&mut client).await;
    let native = spiling_geometry::from_step_file(&source).unwrap();
    let prism = spiling_analysis::native::capture(
        &native,
        occurrences[0].occurrence_id,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    let edge_at = |axis: usize, value: f64| {
        prism
            .edges()
            .iter()
            .find(|edge| {
                edge.ends
                    .iter()
                    .all(|point| (point[axis] - value).abs() < 1e-7)
            })
            .unwrap()
            .face
            .clone()
    };
    let reference = FaceRef {
        session_id: scene.session_id.clone(),
        scene_revision: scene.revision,
        occurrence_id: occurrences[0].occurrence_id,
        definition_id: definitions[0].definition_id.clone(),
        face_id: edge_at(1, 24.0),
    };
    let before = info(&mut client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::PrepareAnalysisFace {
            session_id: scene.session_id.clone(),
            base_revision: before.revision,
            reference: reference.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("native preparation operation expected");
    };
    let prepared_job = wait_job(&mut client, operation.name).await;
    assert_eq!(
        prepared_job.status,
        JobStatus::Completed,
        "{prepared_job:?}"
    );
    let Some(JobResult::AnalysisFacePrepared { preparation }) = prepared_job.result else {
        panic!("prepared contact expected");
    };
    assert_eq!(info(&mut client).await.revision, before.revision);
    assert!((preparation.area_mm2 - 48.0).abs() < 1e-9);
    assert!(
        preparation
            .centroid_mm
            .into_iter()
            .zip([36.0, 24.0, 3.0])
            .all(|(actual, expected)| (actual - expected).abs() < 1e-9)
    );
    let mut case = AnalysisCase {
        id: Default::default(),
        name: "contact-tool".into(),
        layout_id: before.layout_id,
        occurrence_id: reference.occurrence_id,
        definition_id: reference.definition_id.clone(),
        source_hash: preparation.source_hash.clone(),
        mode: AnalysisMode::Basic,
        loads: vec![
            preparation
                .load_on(
                    ForceFootprint::Disk {
                        center_mm: preparation.centroid_mm,
                        diameter_mm: 2.0,
                    },
                    [0.0, -10.0, 0.0],
                    [0.0; 3],
                )
                .unwrap(),
        ],
        fasteners: vec![],
        restraints: vec![AnalysisFaceRestraint {
            face_id: edge_at(0, 0.0),
            fixed_translation: [true; 3],
        }],
    };
    let settings: AnalysisRunSettings = serde_json::from_slice(include_bytes!(
        "../../../fixtures/analysis/hook-assumptions.json"
    ))
    .unwrap();
    let mut operator = None;
    let mut prior_rhs = None;
    let mut last = None;
    for (index, (diameter, center_mm)) in [
        (2.0, preparation.centroid_mm),
        (8.0, preparation.centroid_mm),
        (2.0, preparation.origin_mm),
    ]
    .into_iter()
    .enumerate()
    {
        case.loads[0] = preparation
            .load_on(
                ForceFootprint::Disk {
                    center_mm,
                    diameter_mm: diameter,
                },
                [0.0, -10.0, 0.0],
                [0.0; 3],
            )
            .unwrap();
        let base = info(&mut client).await.revision;
        client
            .project(ProjectCommand::EditAnalysis {
                session_id: scene.session_id.clone(),
                base_revision: base,
                edit: AnalysisEdit::Put { case: case.clone() },
            })
            .await
            .unwrap();
        let base = info(&mut client).await.revision;
        let ProjectResponse::OperationAccepted { operation } = client
            .project(ProjectCommand::RunAnalysis {
                session_id: scene.session_id.clone(),
                base_revision: base,
                case_id: case.id.clone(),
                settings: std::sync::Arc::new(settings.clone()),
            })
            .await
            .unwrap()
        else {
            panic!("run operation expected");
        };
        let result = wait_job(&mut client, operation.name).await;
        assert_eq!(result.status, JobStatus::Completed, "{result:?}");
        let Some(JobResult::AnalysisCompleted {
            resource,
            input_hash,
            captured_revision,
            ..
        }) = result.result
        else {
            panic!("fields expected");
        };
        let bytes = client
            .fetch_analysis_fields(&input_hash, captured_revision, &resource)
            .await
            .unwrap();
        let fields = AnalysisFields::decode(&bytes).unwrap();
        assert_eq!(fields.summary.costs.operator_reused, index > 0);
        if let Some(hash) = &operator {
            assert_eq!(hash, &fields.summary.expected_operator_hash().unwrap());
        }
        operator = Some(fields.summary.expected_operator_hash().unwrap());
        let area: f64 = (0..fields.patch_count)
            .map(|index| fields.patch(index).unwrap().area_mm2)
            .sum();
        assert!((area - preparation.contact(&case.loads[0].footprint).unwrap().0).abs() < 1e-8);
        let rhs = (0..fields.node_count)
            .map(|index| fields.node(index).unwrap().applied_force_n)
            .collect::<Vec<_>>();
        if let Some(prior) = &prior_rhs {
            assert_ne!(prior, &rhs);
        }
        prior_rhs = Some(rhs);
        assert!(fields.summary.assessment.patch_force_error_n < 1e-9);
        assert!(fields.summary.assessment.patch_moment_error_n_mm < 1e-8);
        last = Some((input_hash, bytes));
    }
    let base = info(&mut client).await.revision;
    let mut invalid = case.clone();
    invalid.loads[0].footprint = ForceFootprint::Disk {
        center_mm: [36.0, 23.0, 3.0],
        diameter_mm: 2.0,
    };
    assert!(
        client
            .project(ProjectCommand::EditAnalysis {
                session_id: scene.session_id.clone(),
                base_revision: base,
                edit: AnalysisEdit::Put { case: invalid }
            })
            .await
            .is_err()
    );
    assert_eq!(info(&mut client).await.revision, base);
    let (input_hash, bytes) = last.unwrap();
    client
        .project(ProjectCommand::AttachAnalysisResult {
            session_id: scene.session_id.clone(),
            base_revision: base,
            input_hash,
        })
        .await
        .unwrap();
    save(&mut client, Some(&path)).await;
    client.shutdown().await.unwrap();
    client.wait_exit().await.unwrap();
    std::fs::remove_file(source).unwrap();
    let copy = workspace.path("contact-copy.spil");
    std::fs::copy(&path, &copy).unwrap();
    let mut fresh = EngineClient::spawn(ENGINE).await.unwrap();
    open(&mut fresh, &copy, false, false, true).await;
    let saved = info(&mut fresh).await;
    assert_eq!(saved.analysis.cases[0].case.loads, case.loads);
    let ProjectResponse::OperationAccepted { operation } = fresh
        .project(ProjectCommand::GetAnalysisResult {
            session_id: fresh.hello().session_id.clone(),
            base_revision: saved.revision,
            case_id: case.id,
        })
        .await
        .unwrap()
    else {
        panic!("saved return expected");
    };
    let result = wait_job(&mut fresh, operation.name).await;
    assert_eq!(result.status, JobStatus::Completed, "{result:?}");
    let Some(JobResult::AnalysisResultPrepared {
        record, resource, ..
    }) = result.result
    else {
        panic!("retained fields expected");
    };
    let returned = fresh
        .fetch_analysis_fields(&record.input_hash, record.captured_revision, &resource)
        .await
        .unwrap();
    assert_eq!(returned, bytes);
    fresh.shutdown().await.unwrap();
    fresh.wait_exit().await.unwrap();
}

#[test]
fn whole_hook_native_closed_slab_admission() {
    let source = spiling_geometry::from_step_file(fixture("analysis-hook.step")).unwrap();
    let model = spiling_analysis::native::capture(
        &source,
        OccurrenceId::new(1).unwrap(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(model.loops().len(), 2);
    assert!(!model.contains([5.0, 37.0, 3.0]));
    assert!(!model.contains([20.0, 30.0, 3.0]));
    assert!(model.contains([36.0, 20.0, 3.0]));
    let settings: spiling_contracts::analysis::mechanics::AnalysisRunSettings =
        serde_json::from_slice(include_bytes!(
            "../../../fixtures/analysis/hook-assumptions.json"
        ))
        .unwrap();
    let edge_at = |axis: usize, coordinate: f64| {
        model
            .edges()
            .iter()
            .find(|edge| {
                edge.ends
                    .iter()
                    .all(|point| (point[axis] - coordinate).abs() < 1e-7)
            })
            .unwrap()
            .face
            .clone()
    };
    let case = spiling_contracts::analysis::AnalysisCase {
        id: Default::default(),
        name: "whole native hook".into(),
        layout_id: PrintLayoutId::new(),
        occurrence_id: OccurrenceId::new(1).unwrap(),
        definition_id: source.id().clone(),
        source_hash: source.provenance().source_hash.clone(),
        mode: spiling_contracts::analysis::AnalysisMode::Basic,
        loads: vec![spiling_contracts::analysis::AnalysisFaceLoad {
            footprint: spiling_contracts::analysis::load::ForceFootprint::WholeFace {},
            face_id: edge_at(1, 24.0),
            force_n: [0.0, -10.0, 0.0],
            moment_n_mm: [30.0, 0.0, -360.0],
        }],
        fasteners: vec![],
        restraints: vec![spiling_contracts::analysis::AnalysisFaceRestraint {
            face_id: edge_at(0, 0.0),
            fixed_translation: [true; 3],
        }],
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let budget = spiling_analysis::Budget::new(&cancel, 60);
    let operator =
        spiling_analysis::prepare(&model, &settings, RigidPoseMm::IDENTITY, &case, &budget)
            .unwrap();
    let result = spiling_analysis::solve(&operator, &case, &settings, &budget).unwrap();
    eprintln!(
        "whole native hook: elements={} dofs={} construction_ms={} operator_setup_ms={} rhs_ms={} solve_ms={} assessment_ms={} fields_ms={} volumes={:?} energy={:?} assessment={:?}",
        operator.mesh.elements.len(),
        operator.mesh.nodes.len() * 3,
        operator.construction_ms,
        operator.setup_ms,
        result.rhs_ms,
        result.solve_ms,
        result.assessment_ms,
        result.fields_ms,
        result.volumes,
        result.energy,
        result.assessment
    );
    assert!(result.volumes.iter().all(|volume| *volume > 0.0));
    assert!(
        (result.volumes.iter().sum::<f64>()
            - ((40.0 * 48.0 - 22.0 * 36.0 - 8.0 * 24.0 - 4.0 * 6.0) * 6.0))
            .abs()
            < 1e-6
    );
    assert!(result.fields.iter().any(|field| field.concentration > 1.0));
}

#[test]
fn whole_hook_native_mechanics_service_reuses_operator_and_retains_fields() {
    std::thread::Builder::new()
        .name("portable-hook-workflow".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(whole_hook_service_check()));
        })
        .unwrap()
        .join()
        .unwrap();
}
async fn whole_hook_service_check() {
    use spiling_contracts::analysis::{fields::AnalysisFields, mechanics::*, *};
    let workspace = Workspace::new();
    let source = workspace.source("analysis-hook.step");
    let path = workspace.path("hook.spil");
    let store = tempfile::tempdir().unwrap();
    let spawn = || {
        let mut command = Command::new(ENGINE);
        command
            .env("TOKIO_WORKER_THREADS", "2")
            .env("RAYON_NUM_THREADS", "2");
        command
    };
    let compute = spiling_contracts::compute::ComputeSettings {
        default_backend: spiling_contracts::compute::ComputeBackend::Cpu,
        fea_backend: None,
    };
    let mut client = EngineClient::spawn_command_with_compute(spawn(), store.path(), compute)
        .await
        .unwrap();
    let authoring_start = Instant::now();
    import(&mut client, &source, RigidPoseMm::IDENTITY).await;
    let native = spiling_geometry::from_step_file(&source).unwrap();
    let prism = spiling_analysis::native::capture(
        &native,
        OccurrenceId::new(1).unwrap(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    let edge_at = |axis: usize, value: f64| {
        prism
            .edges()
            .iter()
            .find(|edge| {
                edge.ends
                    .iter()
                    .all(|point| (point[axis] - value).abs() < 1e-7)
            })
            .unwrap()
            .face
            .clone()
    };
    let session = client.hello().session_id.clone();
    let before = info(&mut client).await;
    let (definitions, occurrences) = records(&mut client).await;
    let mut case = AnalysisCase {
        id: Default::default(),
        name: "hook-service".into(),
        layout_id: before.layout_id,
        occurrence_id: occurrences[0].occurrence_id,
        definition_id: definitions[0].definition_id.clone(),
        source_hash: definitions[0].provenance.source_hash.clone(),
        mode: AnalysisMode::Basic,
        loads: vec![AnalysisFaceLoad {
            footprint: spiling_contracts::analysis::load::ForceFootprint::WholeFace {},
            face_id: edge_at(1, 24.0),
            force_n: [0.0, -10.0, 0.0],
            moment_n_mm: [30.0, 0.0, -360.0],
        }],
        fasteners: vec![],
        restraints: vec![AnalysisFaceRestraint {
            face_id: edge_at(0, 0.0),
            fixed_translation: [true; 3],
        }],
    };
    client
        .project(ProjectCommand::EditAnalysis {
            session_id: session.clone(),
            base_revision: before.revision,
            edit: AnalysisEdit::Put { case: case.clone() },
        })
        .await
        .unwrap();
    save(&mut client, Some(&path)).await;
    std::fs::remove_file(&source).unwrap();
    eprintln!(
        "native import/case/save metadata_ms={} (NOT mechanical setup)",
        authoring_start.elapsed().as_secs_f64() * 1000.0
    );
    let settings: AnalysisRunSettings = serde_json::from_slice(include_bytes!(
        "../../../fixtures/analysis/hook-assumptions.json"
    ))
    .unwrap();
    async fn run(
        client: &mut EngineClient,
        id: &AnalysisCaseId,
        settings: &AnalysisRunSettings,
    ) -> (NativeOperationView, Vec<u8>) {
        let captured = info(client).await;
        let session = client.hello().session_id.clone();
        let start = Instant::now();
        let ProjectResponse::OperationAccepted { operation } = client
            .project(ProjectCommand::RunAnalysis {
                session_id: session,
                base_revision: captured.revision,
                case_id: id.clone(),
                settings: std::sync::Arc::new(settings.clone()),
            })
            .await
            .unwrap()
        else {
            panic!("operation expected")
        };
        let job = wait_job(client, operation.name).await;
        assert_eq!(job.status, JobStatus::Completed, "{job:?}");
        let Some(JobResult::AnalysisCompleted {
            input_hash,
            captured_revision,
            resource,
            ..
        }) = &job.result
        else {
            panic!("analysis result expected")
        };
        let bytes = client
            .fetch_analysis_fields(input_hash, *captured_revision, resource)
            .await
            .unwrap();
        let fields = AnalysisFields::decode(&bytes).unwrap();
        assert_eq!(fields.summary.case.case.id, *id);
        eprintln!(
            "actual service_and_download_ms={} costs={:?} max_displacement_mm={} max_centroid_macro_mises_mpa={} bytes={}",
            start.elapsed().as_secs_f64() * 1000.0,
            fields.summary.costs,
            fields.summary.maximum_displacement_mm,
            fields.summary.maximum_macro_von_mises_mpa,
            bytes.len()
        );
        assert_eq!(
            info(client).await,
            captured,
            "a numerical read must not change project content or dirty state"
        );
        (job, bytes)
    }
    let rpc = client.rpc();
    let blocker = rpc
        .run_diagnostic(spiling_contracts::rpc::RunDiagnosticRequest {
            parent: "diagnostics/analysis-publication".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 1000,
            chunk_bytes: 64,
            input_revision: "hold-native-permit".into(),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let operation = rpc.get_operation(&blocker.name).await.unwrap();
            if spiling_contracts::metadata(&operation).unwrap().state
                == spiling_contracts::rpc::DiagnosticState::Running as i32
            {
                break;
            }
            assert!(!operation.done);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let captured = info(&mut client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::RunAnalysis {
            session_id: session.clone(),
            base_revision: captured.revision,
            case_id: case.id.clone(),
            settings: std::sync::Arc::new(settings.clone()),
        })
        .await
        .unwrap()
    else {
        panic!("queued numerical operation expected")
    };
    client.cancel_operation(&operation.name).await.unwrap();
    let cancelled = wait_job(&mut client, operation.name).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert!(cancelled.result.is_none() && cancelled.outputs.is_empty());
    assert_eq!(info(&mut client).await, captured);
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::RunAnalysis {
            session_id: session.clone(),
            base_revision: captured.revision,
            case_id: case.id.clone(),
            settings: std::sync::Arc::new(settings.clone()),
        })
        .await
        .unwrap()
    else {
        panic!("queued numerical operation expected")
    };
    case.name = "hook-service-revised".into();
    client
        .project(ProjectCommand::EditAnalysis {
            session_id: session.clone(),
            base_revision: captured.revision,
            edit: AnalysisEdit::Put { case: case.clone() },
        })
        .await
        .unwrap();
    rpc.cancel_operation(&blocker.name).await.unwrap();
    let stale = wait_job(&mut client, operation.name).await;
    project_job_error(&stale, ProjectErrorCode::StaleRevision);
    assert!(stale.result.is_none() && stale.outputs.is_empty());
    let (cold_job, cold) = run(&mut client, &case.id, &settings).await;
    let first = AnalysisFields::decode(&cold).unwrap();
    assert!(!first.summary.costs.operator_reused);
    let mut force = [0.0; 3];
    let mut moment = [0.0; 3];
    for index in 0..first.node_count {
        let node = first.node(index).unwrap();
        let [x_coordinate, y_coordinate, z_coordinate] = node.position_mm;
        let [fx, fy, fz] = node.applied_force_n;
        force[0] += fx;
        force[1] += fy;
        force[2] += fz;
        moment[0] += y_coordinate * fz - z_coordinate * fy;
        moment[1] += z_coordinate * fx - x_coordinate * fz;
        moment[2] += x_coordinate * fy - y_coordinate * fx;
    }
    for axis in 0..3 {
        assert!((force[axis] - case.loads[0].force_n[axis]).abs() < 1e-10);
        assert!((moment[axis] - case.loads[0].moment_n_mm[axis]).abs() < 1e-9);
    }
    let mut quadrature_force = [0.0; 3];
    let mut quadrature_moment = [0.0; 3];
    let mut patch_area = 0.0;
    for index in 0..first.patch_count {
        let patch = first.patch(index).unwrap();
        let [x_coordinate, y_coordinate, z_coordinate] = patch.point_mm;
        let [x_traction, y_traction, z_traction] = patch.traction_mpa;
        patch_area += patch.area_mm2;
        for (axis, force) in quadrature_force.iter_mut().enumerate() {
            *force += patch.area_mm2 * patch.traction_mpa[axis];
        }
        quadrature_moment[0] +=
            patch.area_mm2 * (y_coordinate * z_traction - z_coordinate * y_traction);
        quadrature_moment[1] +=
            patch.area_mm2 * (z_coordinate * x_traction - x_coordinate * z_traction);
        quadrature_moment[2] +=
            patch.area_mm2 * (x_coordinate * y_traction - y_coordinate * x_traction);
    }
    assert!((patch_area - 48.0).abs() < 1e-10);
    for axis in 0..3 {
        assert!((quadrature_force[axis] - case.loads[0].force_n[axis]).abs() < 1e-10);
        assert!((quadrature_moment[axis] - case.loads[0].moment_n_mm[axis]).abs() < 1e-9);
    }
    assert!(first.element(first.element_count).is_none());
    assert!(AnalysisFields::decode(&cold[..cold.len() - 1]).is_err());
    let metadata_bytes = u32::from_le_bytes(cold[8..12].try_into().unwrap()) as usize;
    let node_offset = 32 + metadata_bytes;
    let element_offset = node_offset + first.node_count * 72;
    for (offset, replacement) in [
        (24, vec![1]),
        (12, u32::MAX.to_le_bytes().to_vec()),
        (node_offset, f64::NAN.to_le_bytes().to_vec()),
        (element_offset, u32::MAX.to_le_bytes().to_vec()),
        (cold.len() - 4, 1u32.to_le_bytes().to_vec()),
    ] {
        let mut corrupted = cold.clone();
        corrupted[offset..offset + replacement.len()].copy_from_slice(&replacement);
        assert!(AnalysisFields::decode(&corrupted).is_err());
    }
    case.loads[0].force_n = case.loads[0].force_n.map(|value| 2.0 * value);
    case.loads[0].moment_n_mm = case.loads[0].moment_n_mm.map(|value| 2.0 * value);
    let base = info(&mut client).await.revision;
    client
        .project(ProjectCommand::EditAnalysis {
            session_id: session.clone(),
            base_revision: base,
            edit: AnalysisEdit::Put { case: case.clone() },
        })
        .await
        .unwrap();
    let (_, warm) = run(&mut client, &case.id, &settings).await;
    let second = AnalysisFields::decode(&warm).unwrap();
    assert!(second.summary.costs.operator_reused);
    assert_eq!(
        second.summary.expected_operator_hash().unwrap(),
        first.summary.expected_operator_hash().unwrap()
    );
    assert_ne!(second.summary.input_hash, first.summary.input_hash);
    assert_eq!(second.summary.costs.operator_setup_ms, 0.0);
    assert!(
        (second.summary.maximum_displacement_mm / first.summary.maximum_displacement_mm - 2.0)
            .abs()
            < 1e-9
    );
    let original_face = case.loads[0].face_id.clone();
    case.loads[0].face_id = edge_at(0, 40.0);
    let base_revision = info(&mut client).await.revision;
    client
        .project(ProjectCommand::EditAnalysis {
            session_id: session.clone(),
            base_revision,
            edit: AnalysisEdit::Put { case: case.clone() },
        })
        .await
        .unwrap();
    let (_, moved) = run(&mut client, &case.id, &settings).await;
    let moved = AnalysisFields::decode(&moved).unwrap();
    assert!(moved.summary.costs.operator_reused);
    assert_eq!(
        moved.summary.expected_operator_hash().unwrap(),
        first.summary.expected_operator_hash().unwrap()
    );
    assert_ne!(moved.summary.input_hash, second.summary.input_hash);
    assert!(moved.summary.assessment.patch_moment_error_n_mm < 1e-9);
    case.loads[0].face_id = original_face;
    let base_revision = info(&mut client).await.revision;
    client
        .project(ProjectCommand::EditAnalysis {
            session_id: session.clone(),
            base_revision,
            edit: AnalysisEdit::Put { case: case.clone() },
        })
        .await
        .unwrap();
    let mut incompatible = settings.clone();
    incompatible.recipe.infill_fraction = 0.4;
    assert!(incompatible.validate().is_err());
    let mut changed = settings.clone();
    changed.maximum_span_mm = 6.0;
    let (_, refined) = run(&mut client, &case.id, &changed).await;
    let refined = AnalysisFields::decode(&refined).unwrap();
    eprintln!(
        "full hook refinement: elements {} -> {}, energy_relative_change={}, displacement_relative_change={} (not an N1 receipt)",
        second.summary.elements,
        refined.summary.elements,
        (refined.summary.strain_energy_n_mm / second.summary.strain_energy_n_mm - 1.0).abs(),
        (refined.summary.maximum_displacement_mm / second.summary.maximum_displacement_mm - 1.0)
            .abs()
    );
    assert!(!refined.summary.costs.operator_reused);
    assert!(
        refined.summary.elements > second.summary.elements,
        "a changed setting without changed mesh is not refinement evidence"
    );
    let current = scene(&mut client).await;
    let project = info(&mut client).await;
    client
        .geometry(GeometryCommand::SetInstancePose {
            session_id: session.clone(),
            base_revision: current.revision,
            project_revision: project.revision,
            occurrence_id: case.occurrence_id,
            pose: RigidPoseMm {
                translation_mm: [0.0; 3],
                rotation_xyzw: [
                    std::f64::consts::FRAC_1_SQRT_2,
                    0.0,
                    0.0,
                    std::f64::consts::FRAC_1_SQRT_2,
                ],
            },
        })
        .await
        .unwrap();
    let (_, oriented_bytes) = run(&mut client, &case.id, &settings).await;
    let oriented = AnalysisFields::decode(&oriented_bytes).unwrap();
    assert_ne!(
        oriented.summary.expected_operator_hash().unwrap(),
        second.summary.expected_operator_hash().unwrap()
    );
    assert_ne!(
        oriented.summary.region_volume_mm3,
        second.summary.region_volume_mm3
    );
    assert_eq!(
        oriented.summary.case.case.loads, second.summary.case.case.loads,
        "service wrench must stay source-bound under print rotation"
    );
    let retained_bytes = oriented_bytes.clone();
    let before_attach = info(&mut client).await;
    client
        .project(ProjectCommand::AttachAnalysisResult {
            session_id: session.clone(),
            base_revision: before_attach.revision,
            input_hash: oriented.summary.input_hash.clone(),
        })
        .await
        .unwrap();
    let attached = info(&mut client).await;
    assert_eq!(attached.revision.0, before_attach.revision.0 + 1);
    assert!(attached.dirty);
    assert_eq!(attached.analysis.results.len(), 1);
    assert!(
        client
            .project(ProjectCommand::AttachAnalysisResult {
                session_id: session.clone(),
                base_revision: before_attach.revision,
                input_hash: oriented.summary.input_hash.clone(),
            })
            .await
            .is_err()
    );
    let undo_base = scene(&mut client).await.revision;
    client
        .project(ProjectCommand::Undo {
            session_id: session.clone(),
            base_revision: undo_base,
        })
        .await
        .unwrap();
    assert!(info(&mut client).await.analysis.results.is_empty());
    let redo_base = scene(&mut client).await.revision;
    client
        .project(ProjectCommand::Redo {
            session_id: session.clone(),
            base_revision: redo_base,
        })
        .await
        .unwrap();
    assert_eq!(
        info(&mut client).await.analysis.results,
        attached.analysis.results
    );
    save(&mut client, None).await;
    let portable_path = workspace.path("copied-hook-only.spil");
    copy_project(&path, &portable_path);
    let portable_record = attached.analysis.results[0].clone();
    let current = info(&mut client).await;
    case.restraints[0].fixed_translation = [true, false, false];
    client
        .project(ProjectCommand::EditAnalysis {
            session_id: session,
            base_revision: current.revision,
            edit: AnalysisEdit::Put { case: case.clone() },
        })
        .await
        .unwrap();
    let current = info(&mut client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::RunAnalysis {
            session_id: client.hello().session_id.clone(),
            base_revision: current.revision,
            case_id: case.id.clone(),
            settings: std::sync::Arc::new(settings.clone()),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let failed = wait_job(&mut client, operation.name).await;
    assert_eq!(failed.status, JobStatus::Failed);
    assert!(failed.outputs.is_empty());
    assert!(failed.result.is_none());
    assert_eq!(
        info(&mut client).await.analysis.results,
        attached.analysis.results
    );
    let changed_info = info(&mut client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::GetAnalysisResult {
            session_id: client.hello().session_id.clone(),
            base_revision: changed_info.revision,
            case_id: case.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let retained = wait_job(&mut client, operation.name).await;
    let Some(JobResult::AnalysisResultPrepared {
        record, resource, ..
    }) = retained.result
    else {
        panic!("stale result must remain inspectable")
    };
    assert_eq!(
        client
            .fetch_analysis_fields(&record.input_hash, record.captured_revision, &resource)
            .await
            .unwrap(),
        retained_bytes
    );
    assert_eq!(info(&mut client).await, changed_info);
    client.shutdown().await.unwrap();
    let mut reader = EngineClient::spawn_command_with_compute(spawn(), store.path(), compute)
        .await
        .unwrap();
    let opened = start_open(&mut reader, &path, true, false, false).await;
    completed_scene(wait_job(&mut reader, opened).await);
    let historical = reader.native_operation(&cold_job.name).await.unwrap();
    assert_eq!(historical, cold_job);
    let Some(JobResult::AnalysisCompleted {
        input_hash,
        captured_revision,
        resource,
        ..
    }) = historical.result
    else {
        panic!()
    };
    assert_eq!(
        reader
            .fetch_analysis_fields(&input_hash, captured_revision, &resource)
            .await
            .unwrap(),
        cold
    );
    let (_, reopened) = run(&mut reader, &case.id, &settings).await;
    let reopened = AnalysisFields::decode(&reopened).unwrap();
    assert_eq!(reopened.summary.pose, oriented.summary.pose);
    assert!(!reopened.summary.costs.operator_reused);
    reader.shutdown().await.unwrap();
    std::fs::remove_file(&path).unwrap();
    let empty_store = tempfile::tempdir().unwrap();
    let mut portable =
        EngineClient::spawn_command_with_compute(spawn(), empty_store.path(), compute)
            .await
            .unwrap();
    assert!(
        portable.native_operation(&cold_job.name).await.is_err(),
        "new ledger must not contain previous operations"
    );
    let opened = start_open(&mut portable, &portable_path, true, false, false).await;
    completed_scene(wait_job(&mut portable, opened).await);
    let before_read = info(&mut portable).await;
    assert!(before_read.read_only && !before_read.dirty);
    assert_eq!(before_read.analysis.results, vec![portable_record.clone()]);
    let start = Instant::now();
    let ProjectResponse::OperationAccepted { operation } = portable
        .project(ProjectCommand::GetAnalysisResult {
            session_id: portable.hello().session_id.clone(),
            base_revision: before_read.revision,
            case_id: case.id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let result = wait_job(&mut portable, operation.name).await;
    assert_eq!(result.status, JobStatus::Completed, "{result:?}");
    let Some(JobResult::AnalysisResultPrepared {
        project_id,
        read_revision,
        record,
        resource,
    }) = result.result
    else {
        panic!()
    };
    let input_hash = record.input_hash;
    let captured_revision = record.captured_revision;
    assert_eq!(read_revision, before_read.revision);
    assert_eq!(project_id, before_read.project_id);
    assert_eq!(captured_revision, portable_record.captured_revision);
    assert_eq!(
        portable
            .fetch_analysis_fields(&input_hash, captured_revision, &resource)
            .await
            .unwrap(),
        retained_bytes
    );
    eprintln!(
        "portable copied-spil read/stream/decode_ms={} (NO solve; retained numerical costs unchanged)",
        start.elapsed().as_secs_f64() * 1000.0
    );
    assert_eq!(info(&mut portable).await, before_read);
    assert!(
        matches!(portable.project(ProjectCommand::AttachAnalysisResult {
        session_id: portable.hello().session_id.clone(), base_revision: before_read.revision, input_hash,
    }).await, Err(ClientError::Project(error)) if error.code == ProjectErrorCode::ReadOnly)
    );
    let valid_manifest = manifest(&portable_path);
    for variant in 0..14 {
        let target = workspace.path(&format!("invalid-result-{variant}.spil"));
        copy_project(&portable_path, &target);
        let mut root = valid_manifest.clone();
        match variant {
            0 => support::corrupt_object(&target, &portable_record.hash),
            1 => {
                root.analysis.results.clear();
                write_manifest(&target, &root);
            }
            2 => {
                root.analysis.results[0].hash = SourceHash::from_bytes(b"absent fields");
                write_manifest(&target, &root);
            }
            3 => {
                root.analysis.results[0].captured_revision.0 -= 1;
                write_manifest(&target, &root);
            }
            7 => {
                let database = rusqlite::Connection::open(&target).unwrap();
                database.pragma_update(None, "foreign_keys", false).unwrap();
                database
                    .execute(
                        "DELETE FROM object_chunks WHERE lower(hex(object_id))=?1",
                        [portable_record.hash.as_str()],
                    )
                    .unwrap();
                database
                    .execute(
                        "DELETE FROM objects WHERE lower(hex(object_id))=?1",
                        [portable_record.hash.as_str()],
                    )
                    .unwrap();
            }
            variant => {
                let mut bytes = retained_bytes.clone();
                let metadata_bytes = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
                let node_offset = 32 + metadata_bytes;
                let node_count = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
                let element_count = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
                let element_offset = node_offset + 72 * node_count;
                let patch_offset = element_offset + 240 * element_count;
                if let Some((offset, value)) = match variant {
                    4 => Some((node_offset, 123.0f64)),
                    9 => Some((patch_offset + 24, 123.0f64)),
                    10 => Some((node_offset + 48, 123.0f64)),
                    _ => None,
                } {
                    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
                } else if variant == 8 {
                    bytes[element_offset..element_offset + 4]
                        .copy_from_slice(&(node_count as u32).to_le_bytes());
                } else if variant == 11 {
                    for node in 0..node_count {
                        for axis in 0..3 {
                            let offset = node_offset + 72 * node + 24 + 8 * axis;
                            let value =
                                f64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
                            bytes[offset..offset + 8].copy_from_slice(&(-value).to_le_bytes());
                        }
                    }
                } else {
                    let mut summary: serde_json::Value =
                        serde_json::from_slice(&bytes[32..32 + metadata_bytes]).unwrap();
                    if variant == 5 {
                        summary["project_id"] = serde_json::json!(ProjectId::new());
                    } else if variant == 6 {
                        summary["input_hash"] =
                            serde_json::json!(SourceHash::from_bytes(b"invented input"));
                    } else {
                        let mut captured: AnalysisRunSummary =
                            serde_json::from_value(summary).unwrap();
                        let absent = FaceId::from_step_entity(999999).unwrap();
                        if variant == 12 {
                            captured.case.case.loads[0].face_id = absent;
                        } else {
                            captured.case.case.restraints[0].face_id = absent;
                        }
                        captured.input_hash = captured.expected_input_hash().unwrap();
                        root.analysis.results[0].input_hash = captured.input_hash.clone();
                        summary = serde_json::to_value(captured).unwrap();
                    }
                    let metadata = serde_json::to_vec(&summary).unwrap();
                    let mut changed = bytes[..32].to_vec();
                    changed[8..12].copy_from_slice(&(metadata.len() as u32).to_le_bytes());
                    changed.extend_from_slice(&metadata);
                    changed.extend_from_slice(&bytes[32 + metadata_bytes..]);
                    bytes = changed;
                }
                root.analysis.results[0].hash = SourceHash::from_bytes(&bytes);
                root.analysis.results[0].byte_count = bytes.len() as u32;
                support::write_root(
                    &target,
                    &serde_json::to_vec(&root).unwrap(),
                    &[(portable_record.hash.clone(), bytes)],
                );
            }
        }
        assert!(
            spiling_core::storage::open(
                &target,
                true,
                false,
                &std::sync::atomic::AtomicBool::new(false)
            )
            .is_err()
                == (variant < 12),
            "invalid result closure {variant} admitted"
        );
    }
    for variant in [12, 13] {
        let invalid = workspace.path(&format!("invalid-result-{variant}.spil"));
        let rejected = start_open(&mut portable, &invalid, true, false, false).await;
        let rejected = wait_job(&mut portable, rejected).await;
        assert_eq!(
            rejected.status,
            JobStatus::Failed,
            "reused native source accepted historical face {variant}"
        );
        assert!(rejected.outputs.is_empty() && rejected.result.is_none());
        assert_eq!(info(&mut portable).await, before_read);
        let fresh_store = tempfile::tempdir().unwrap();
        let mut fresh =
            EngineClient::spawn_command_with_compute(spawn(), fresh_store.path(), compute)
                .await
                .unwrap();
        let rejected = start_open(&mut fresh, &invalid, true, false, false).await;
        let rejected = wait_job(&mut fresh, rejected).await;
        assert_eq!(
            rejected.status,
            JobStatus::Failed,
            "rebuilt native source accepted historical face {variant}"
        );
        assert!(rejected.outputs.is_empty() && rejected.result.is_none());
        fresh.shutdown().await.unwrap();
    }
    let rejected = start_open(
        &mut portable,
        &workspace.path("invalid-result-6.spil"),
        true,
        false,
        false,
    )
    .await;
    let rejected = wait_job(&mut portable, rejected).await;
    assert_eq!(rejected.status, JobStatus::Failed);
    assert!(rejected.outputs.is_empty() && rejected.result.is_none());
    assert_eq!(
        info(&mut portable).await,
        before_read,
        "failed open must preserve attached result/project"
    );
    portable.shutdown().await.unwrap();
}

#[tokio::test]
async fn analysis_cases_check_native_patches_and_survive_history_source_absent_reopen() {
    use spiling_contracts::analysis::*;
    let workspace = Workspace::new();
    let source = workspace.source("box-mm.step");
    let path = workspace.path("analysis.spil");
    let store = tempfile::tempdir().unwrap();
    let mut client = EngineClient::spawn_command_with_compute(
        Command::new(ENGINE),
        store.path(),
        spiling_contracts::compute::ComputeSettings {
            default_backend: spiling_contracts::compute::ComputeBackend::Cpu,
            fea_backend: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        client.hello().compute.default_device.backend,
        spiling_contracts::compute::ComputeBackend::Cpu
    );
    let native_setup = Instant::now();
    import(&mut client, &source, RigidPoseMm::IDENTITY).await;
    eprintln!(
        "analysis native_source_setup_us={} (not mechanical setup)",
        native_setup.elapsed().as_micros()
    );
    let original_scene = scene(&mut client).await;
    let original_native = native_snapshot(&mut client).await;
    let (definitions, occurrences) = records(&mut client).await;
    let native_faces = faces(&mut client, &definitions[0]).await;
    let initial = info(&mut client).await;
    let value = AnalysisCase {
        id: AnalysisCaseId::new(),
        name: "Bracket load".into(),
        layout_id: initial.layout_id.clone(),
        occurrence_id: occurrences[0].occurrence_id,
        definition_id: definitions[0].definition_id.clone(),
        source_hash: definitions[0].provenance.source_hash.clone(),
        mode: AnalysisMode::Basic,
        loads: vec![AnalysisFaceLoad {
            footprint: spiling_contracts::analysis::load::ForceFootprint::WholeFace {},
            face_id: native_faces[0].face_id.clone(),
            force_n: [0.0, -12.0, 0.0],
            moment_n_mm: [15.0, 0.0, 0.0],
        }],
        fasteners: vec![],
        restraints: vec![AnalysisFaceRestraint {
            face_id: native_faces[1].face_id.clone(),
            fixed_translation: [true; 3],
        }],
    };
    let setup = Instant::now();
    let ProjectResponse::Status { info: added } = client
        .project(ProjectCommand::EditAnalysis {
            session_id: original_scene.session_id.clone(),
            base_revision: initial.revision,
            edit: AnalysisEdit::Put {
                case: value.clone(),
            },
        })
        .await
        .unwrap()
    else {
        panic!("analysis case status");
    };
    eprintln!(
        "analysis case_metadata_setup_us={} (not mechanical setup)",
        setup.elapsed().as_micros()
    );
    assert_eq!(added.analysis.cases[0].case, value);
    assert_eq!(
        added.analysis.cases[0].edited_revision,
        initial.revision.next().unwrap()
    );
    assert_eq!(scene(&mut client).await, original_scene);
    assert_eq!(native_snapshot(&mut client).await, original_native);
    project_error(
        client
            .project(ProjectCommand::EditAnalysis {
                session_id: original_scene.session_id.clone(),
                base_revision: initial.revision,
                edit: AnalysisEdit::Put {
                    case: value.clone(),
                },
            })
            .await,
        ProjectErrorCode::StaleRevision,
    );
    let mut invalid = value.clone();
    invalid.loads[0].face_id = FaceId::from_step_entity(999999).unwrap();
    project_error(
        client
            .project(ProjectCommand::EditAnalysis {
                session_id: original_scene.session_id.clone(),
                base_revision: added.revision,
                edit: AnalysisEdit::Put { case: invalid },
            })
            .await,
        ProjectErrorCode::InvalidProject,
    );
    assert_eq!(info(&mut client).await, added);
    let mut wrong_source = value.clone();
    wrong_source.source_hash = SourceHash::from_digest(&[91; 32]);
    project_error(
        client
            .project(ProjectCommand::EditAnalysis {
                session_id: original_scene.session_id.clone(),
                base_revision: added.revision,
                edit: AnalysisEdit::Put { case: wrong_source },
            })
            .await,
        ProjectErrorCode::InvalidProject,
    );
    assert_eq!(info(&mut client).await, added);
    assert_eq!(scene(&mut client).await, original_scene);
    let mut current = added.clone();
    let mut samples = Vec::new();
    for index in 0..16 {
        let mut load_edit = value.clone();
        load_edit.loads[0].force_n[1] -= f64::from(index + 1);
        let started = Instant::now();
        let ProjectResponse::Status { info: edited } = client
            .project(ProjectCommand::EditAnalysis {
                session_id: original_scene.session_id.clone(),
                base_revision: current.revision,
                edit: AnalysisEdit::Put { case: load_edit },
            })
            .await
            .unwrap()
        else {
            panic!("warm case authoring status");
        };
        samples.push(started.elapsed().as_micros());
        current = edited;
    }
    samples.sort_unstable();
    eprintln!(
        "analysis CPU authored_load_edit_n=16 p50_us={} p95_us={} (no operator/RHS/solve/fields exist)",
        samples[8], samples[15]
    );
    client
        .project(ProjectCommand::EditAnalysis {
            session_id: original_scene.session_id.clone(),
            base_revision: current.revision,
            edit: AnalysisEdit::Put {
                case: value.clone(),
            },
        })
        .await
        .unwrap();
    let before_pose = info(&mut client).await;
    let old_reference = reference(&mut client).await;
    let moved_scene = pose(&mut client, value.occurrence_id, translated(15.0)).await;
    let after_pose = info(&mut client).await;
    assert_eq!(after_pose.revision, before_pose.revision.next().unwrap());
    assert_ne!(moved_scene.revision, original_scene.revision);
    assert_eq!(after_pose.analysis, before_pose.analysis);
    stale_reference(&mut client, old_reference).await;
    let fresh_reference = reference(&mut client).await;
    assert_eq!(fresh_reference.scene_revision, moved_scene.revision);
    assert_eq!(fresh_reference.definition_id, value.definition_id);
    assert_eq!(fresh_reference.face_id, value.loads[0].face_id);
    inspect(&mut client, fresh_reference).await;
    let before_change = info(&mut client).await;
    let mut changed = value.clone();
    changed.loads[0].force_n[1] = -24.0;
    changed.mode = AnalysisMode::Enhanced;
    let warm = Instant::now();
    client
        .project(ProjectCommand::EditAnalysis {
            session_id: original_scene.session_id.clone(),
            base_revision: before_change.revision,
            edit: AnalysisEdit::Put {
                case: changed.clone(),
            },
        })
        .await
        .unwrap();
    eprintln!(
        "analysis authored_load_edit_us={} (not RHS/solve/field latency)",
        warm.elapsed().as_micros()
    );
    let (undone, _) = history(&mut client, false).await;
    assert_eq!(undone.analysis.cases[0].case, value);
    let (redone, _) = history(&mut client, true).await;
    assert_eq!(redone.analysis.cases[0].case, changed);
    let saved = save(&mut client, Some(&path)).await;
    std::fs::remove_file(source).unwrap();
    let mut reader = spawn().await;
    open(&mut reader, &path, true, false, false).await;
    let read_info = info(&mut reader).await;
    assert_eq!(read_info.analysis, saved.analysis);
    project_error(
        reader
            .project(ProjectCommand::EditAnalysis {
                session_id: reader.hello().session_id.clone(),
                base_revision: read_info.revision,
                edit: AnalysisEdit::Remove {
                    case_id: changed.id.clone(),
                },
            })
            .await,
        ProjectErrorCode::ReadOnly,
    );
    reader.shutdown().await.unwrap();
    let mut corrupt = manifest(&path);
    corrupt.analysis.cases[0].case.loads[0].face_id = FaceId::from_step_entity(999999).unwrap();
    write_manifest(&path, &corrupt);
    failed_open_preserves(&mut client, &path, ProjectErrorCode::InvalidProject).await;
    let mut fresh = spawn().await;
    let job = start_open(&mut fresh, &path, true, false, false).await;
    project_job_error(
        &wait_job(&mut fresh, job).await,
        ProjectErrorCode::InvalidProject,
    );
    fresh.shutdown().await.unwrap();
    client.shutdown().await.unwrap();
}

struct Workspace(PathBuf);
impl Workspace {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("spiling-project-{}", SessionId::new().as_str()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    fn source(&self, name: &str) -> PathBuf {
        let path = self.path(name);
        std::fs::copy(fixture(name), &path).unwrap();
        path
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/geometry")
        .join(name)
}
fn native(path: &Path) -> NativePath {
    NativePath::from_os_str(path.as_os_str()).unwrap()
}
fn translated(x: f64) -> RigidPoseMm {
    RigidPoseMm {
        translation_mm: [x, 0.0, 0.0],
        ..RigidPoseMm::IDENTITY
    }
}
async fn spawn() -> EngineClient {
    EngineClient::spawn(ENGINE).await.unwrap()
}
async fn scene(client: &mut EngineClient) -> SceneSummary {
    let session_id = client.hello().session_id.clone();
    let GeometryResponse::Scene { summary } = client
        .geometry(GeometryCommand::GetScene { session_id })
        .await
        .unwrap()
    else {
        panic!("expected scene");
    };
    summary.validate().unwrap();
    summary
}
async fn info(client: &mut EngineClient) -> ProjectInfo {
    let session_id = client.hello().session_id.clone();
    let ProjectResponse::Status { info } = client
        .project(ProjectCommand::Get { session_id })
        .await
        .unwrap()
    else {
        panic!("expected project info");
    };
    info
}
async fn wait_job(client: &mut EngineClient, job_id: String) -> NativeOperationView {
    let start = Instant::now();
    loop {
        assert!(
            start.elapsed() < Duration::from_secs(70),
            "job did not terminate"
        );
        let job = client.native_operation(&job_id).await.unwrap();
        if job.status.is_terminal() {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
fn completed_scene(job: NativeOperationView) -> SceneSummary {
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    assert!(job.error.is_none(), "{job:?}");
    let Some(JobResult::Scene { summary }) = job.result else {
        panic!("expected scene job result");
    };
    summary
}
fn project_job_error(job: &NativeOperationView, code: ProjectErrorCode) {
    assert_eq!(job.status, JobStatus::Failed, "{job:?}");
    assert!(job.result.is_none(), "{job:?}");
    assert!(
        matches!(&job.error, Some(JobError::Project { error }) if error.code == code),
        "{job:?}"
    );
}
fn project_error<T: std::fmt::Debug>(result: Result<T, ClientError>, code: ProjectErrorCode) {
    match result {
        Err(ClientError::Project(error)) => assert_eq!(error.code, code),
        other => panic!("expected {code:?}, got {other:?}"),
    }
}
async fn project_rejection(
    client: &mut EngineClient,
    command: ProjectCommand,
    code: ProjectErrorCode,
) {
    match client.project(command).await {
        Ok(ProjectResponse::OperationAccepted { operation }) => {
            let job = wait_job(client, operation.name).await;
            project_job_error(&job, code);
        }
        result => project_error(result, code),
    }
}
async fn start_open(
    client: &mut EngineClient,
    path: &Path,
    read_only: bool,
    recover_previous: bool,
    discard_changes: bool,
) -> String {
    let summary = scene(client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::Open {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: summary.session_id,
            base_revision: summary.revision,
            path: native(path),
            read_only,
            recover_previous,
            discard_changes,
        })
        .await
        .unwrap()
    else {
        panic!("expected asynchronous open");
    };
    operation.name
}
async fn open(
    client: &mut EngineClient,
    path: &Path,
    read_only: bool,
    recover_previous: bool,
    discard_changes: bool,
) -> SceneSummary {
    let job_id = start_open(client, path, read_only, recover_previous, discard_changes).await;
    completed_scene(wait_job(client, job_id).await)
}
async fn start_save(client: &mut EngineClient, target: Option<&Path>) -> String {
    let summary = scene(client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::Save {
            session_id: summary.session_id,
            base_revision: summary.revision,
            target: target.map(native),
            copy_only: false,
        })
        .await
        .unwrap()
    else {
        panic!("expected asynchronous save");
    };
    operation.name
}
async fn save(client: &mut EngineClient, target: Option<&Path>) -> ProjectInfo {
    let before = scene(client).await;
    let id = start_save(client, target).await;
    let job = wait_job(client, id).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    assert!(job.error.is_none(), "{job:?}");
    let Some(JobResult::ProjectSaved { info: saved }) = job.result else {
        panic!("expected saved project result");
    };
    assert!(!saved.dirty);
    assert_eq!(saved.saved_revision, Some(saved.revision));
    assert_eq!(
        scene(client).await,
        before,
        "save must not change the scene epoch"
    );
    assert_eq!(info(client).await, saved);
    saved
}
async fn new_project(
    client: &mut EngineClient,
    discard_changes: bool,
) -> (ProjectInfo, SceneSummary) {
    let summary = scene(client).await;
    let ProjectResponse::SceneChanged { info, summary } = client
        .project(ProjectCommand::New {
            session_id: summary.session_id,
            base_revision: summary.revision,
            discard_changes,
        })
        .await
        .unwrap()
    else {
        panic!("expected new project");
    };
    (info, summary)
}
async fn history(client: &mut EngineClient, redo: bool) -> (ProjectInfo, SceneSummary) {
    let summary = scene(client).await;
    let command = if redo {
        ProjectCommand::Redo {
            session_id: summary.session_id,
            base_revision: summary.revision,
        }
    } else {
        ProjectCommand::Undo {
            session_id: summary.session_id,
            base_revision: summary.revision,
        }
    };
    match client.project(command).await.unwrap() {
        ProjectResponse::SceneChanged { info, summary } => (info, summary),
        ProjectResponse::Status { info } => (info, scene(client).await),
        _ => panic!("expected history transaction"),
    }
}
async fn import(client: &mut EngineClient, source: &Path, pose: RigidPoseMm) -> SceneSummary {
    let summary = scene(client).await;
    let GeometryResponse::OperationAccepted { operation } = client
        .geometry(GeometryCommand::ImportPart {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: summary.session_id,
            base_revision: summary.revision,
            source: native(source),
            options: spiling_contracts::geometry::ModelImportOptions::default(),
            initial_pose: pose,
        })
        .await
        .unwrap()
    else {
        panic!("expected import job");
    };
    let job_id = operation.name;
    completed_scene(wait_job(client, job_id).await)
}
async fn edit(
    client: &mut EngineClient,
    operation: impl FnOnce(SceneSummary) -> GeometryCommand,
) -> SceneSummary {
    let summary = scene(client).await;
    let GeometryResponse::SceneChanged { summary } =
        client.geometry(operation(summary)).await.unwrap()
    else {
        panic!("expected authoring transaction");
    };
    summary
}
async fn add(
    client: &mut EngineClient,
    definition_id: DefinitionId,
    pose: RigidPoseMm,
) -> SceneSummary {
    edit(client, |s| GeometryCommand::AddInstance {
        session_id: s.session_id,
        base_revision: s.revision,
        definition_id,
        pose,
    })
    .await
}
async fn pose(
    client: &mut EngineClient,
    occurrence_id: OccurrenceId,
    pose: RigidPoseMm,
) -> SceneSummary {
    let project_revision = info(client).await.revision;
    edit(client, |s| GeometryCommand::SetInstancePose {
        session_id: s.session_id,
        base_revision: s.revision,
        project_revision,
        occurrence_id,
        pose,
    })
    .await
}
async fn remove(client: &mut EngineClient, occurrence_id: OccurrenceId) -> SceneSummary {
    edit(client, |s| GeometryCommand::RemoveInstance {
        session_id: s.session_id,
        base_revision: s.revision,
        occurrence_id,
    })
    .await
}
async fn records(client: &mut EngineClient) -> (Vec<DefinitionRecord>, Vec<OccurrenceRecord>) {
    let summary = scene(client).await;
    let mut definitions = vec![];
    let mut occurrences = vec![];
    for kind in [ScenePageKind::Definitions, ScenePageKind::Occurrences] {
        let mut offset = 0;
        loop {
            let GeometryResponse::ScenePage {
                definitions: d,
                occurrences: o,
                next_offset,
            } = client
                .geometry(GeometryCommand::GetScenePage {
                    session_id: summary.session_id.clone(),
                    revision: summary.revision,
                    kind,
                    offset,
                })
                .await
                .unwrap()
            else {
                panic!("expected scene records");
            };
            definitions.extend(d);
            occurrences.extend(o);
            match next_offset {
                Some(next) => {
                    assert!(next > offset);
                    offset = next;
                }
                None => break,
            }
        }
    }
    definitions.sort_by(|a, b| a.definition_id.cmp(&b.definition_id));
    occurrences.sort_by_key(|o| o.occurrence_id);
    assert_eq!(definitions.len(), summary.definition_count as usize);
    assert_eq!(occurrences.len(), summary.occurrence_count as usize);
    (definitions, occurrences)
}
async fn faces(client: &mut EngineClient, definition: &DefinitionRecord) -> Vec<FaceIndexRow> {
    let mut result = vec![];
    let mut offset = 0;
    loop {
        let GeometryResponse::FaceIndexPage { faces, next_offset } = client
            .geometry(GeometryCommand::GetFaceIndexPage {
                session_id: client.hello().session_id.clone(),
                definition_id: definition.definition_id.clone(),
                offset,
            })
            .await
            .unwrap()
        else {
            panic!("expected native face index");
        };
        result.extend(faces);
        match next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(result.len(), definition.face_count as usize);
    result
}
#[derive(Debug, PartialEq)]
struct NativeSnapshot {
    definitions: Vec<(StoredDefinition, AabbMm, Vec<FaceIndexRow>)>,
    occurrences: Vec<OccurrenceRecord>,
}
async fn native_snapshot(client: &mut EngineClient) -> NativeSnapshot {
    let (definitions, occurrences) = records(client).await;
    let mut native_definitions = vec![];
    for definition in definitions {
        let face_table = faces(client, &definition).await;
        native_definitions.push((
            StoredDefinition {
                definition_id: definition.definition_id,
                provenance: definition.provenance,
            },
            definition.bounds_mm,
            face_table,
        ));
    }
    NativeSnapshot {
        definitions: native_definitions,
        occurrences,
    }
}
async fn reference(client: &mut EngineClient) -> FaceRef {
    let summary = scene(client).await;
    let (definitions, occurrences) = records(client).await;
    let occurrence = &occurrences[0];
    let definition = definitions
        .iter()
        .find(|d| d.definition_id == occurrence.definition_id)
        .unwrap();
    let face_id = faces(client, definition).await[0].face_id.clone();
    FaceRef {
        session_id: summary.session_id,
        scene_revision: summary.revision,
        occurrence_id: occurrence.occurrence_id,
        definition_id: occurrence.definition_id.clone(),
        face_id,
    }
}
async fn inspect(client: &mut EngineClient, reference: FaceRef) -> FaceInspection {
    let GeometryResponse::FaceInspection { inspection } = client
        .geometry(GeometryCommand::InspectFace { reference })
        .await
        .unwrap()
    else {
        panic!("expected native face inspection");
    };
    inspection
}
async fn stale_reference(client: &mut EngineClient, reference: FaceRef) {
    assert!(
        matches!(client.geometry(GeometryCommand::InspectFace { reference }).await.unwrap(), GeometryResponse::Error { error } if error.code == GeometryErrorCode::StaleRevision)
    );
    client.ping().await.unwrap();
}
async fn section_areas(client: &mut EngineClient) -> BTreeMap<OccurrenceId, f64> {
    let before = scene(client).await;
    let GeometryResponse::OperationAccepted { operation } = client
        .geometry(GeometryCommand::StartSection {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            plane: PlaneMm {
                origin_mm: [0.0, 0.0, 4.0],
                normal: [0.0, 0.0, 1.0],
            },
        })
        .await
        .unwrap()
    else {
        panic!("expected native section job");
    };
    let job_id = operation.name;
    let job = wait_job(client, job_id).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let Some(JobResult::Section { artifact_id }) = job.result else {
        panic!("expected section artifact");
    };
    let mut rows = vec![];
    let mut chunks = vec![];
    let mut section = None;
    for kind in [ArtifactPageKind::Loops, ArtifactPageKind::Chunks] {
        let mut offset = 0;
        loop {
            let GeometryResponse::ArtifactPage {
                summary,
                chunks: c,
                resources,
                loops,
                next_offset,
            } = client
                .geometry(GeometryCommand::GetArtifactPage {
                    session_id: before.session_id.clone(),
                    artifact_id,
                    kind,
                    offset,
                })
                .await
                .unwrap()
            else {
                panic!("expected section page");
            };
            let ArtifactSummary::Section { summary } = summary else {
                panic!("expected section summary");
            };
            assert_eq!(summary.revision, before.revision);
            section = Some(summary);
            rows.extend(loops);
            assert_eq!(resources.len(), c.len());
            chunks.extend(c.into_iter().zip(resources));
            match next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
    }
    let summary = section.unwrap();
    let mut result = BTreeMap::new();
    let mut loop_count = 0;
    let dot = |a: [f64; 3], b: [f64; 3]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
    let artifact_summary = ArtifactSummary::Section {
        summary: summary.clone(),
    };
    for (chunk, resource) in chunks {
        let bytes = client
            .read_geometry_chunk(&resource, &chunk, &artifact_summary)
            .await
            .unwrap();
        let ArtifactChunkMetadata::Section { metadata } = chunk else {
            panic!("expected section chunk");
        };
        let decoded = validate_section_chunk(
            &bytes,
            &metadata,
            &summary,
            &before.session_id,
            artifact_id,
            metadata.chunk_index,
        )
        .unwrap();
        for local in 0..metadata.loop_count as usize {
            let start = decoded.loop_offsets.get(local).unwrap() as usize;
            let end = decoded.loop_offsets.get(local + 1).unwrap() as usize;
            let points: Vec<_> = (start..end)
                .map(|index| decoded.points_relative_mm.get(index).unwrap())
                .collect();
            let area = points
                .windows(2)
                .map(|p| {
                    dot(p[0], summary.frame.x_axis) * dot(p[1], summary.frame.y_axis)
                        - dot(p[1], summary.frame.x_axis) * dot(p[0], summary.frame.y_axis)
                })
                .sum::<f64>()
                / 2.0;
            let row = &rows[loop_count];
            assert_eq!(row.ordinal as usize, loop_count);
            assert_eq!(row.point_count as usize, points.len());
            assert_eq!(row.is_hole, area < 0.0);
            *result.entry(row.occurrence_id).or_insert(0.0) += area;
            loop_count += 1;
        }
    }
    assert_eq!(loop_count, summary.total_loop_count as usize);
    assert!(matches!(
        client
            .geometry(GeometryCommand::ReleaseArtifact {
                session_id: before.session_id,
                artifact_id
            })
            .await
            .unwrap(),
        GeometryResponse::Released {}
    ));
    result
}
fn assert_analytic_sections(snapshot: &NativeSnapshot, areas: &BTreeMap<OccurrenceId, f64>) {
    assert_eq!(areas.len(), snapshot.occurrences.len());
    for occurrence in &snapshot.occurrences {
        let definition = snapshot
            .definitions
            .iter()
            .find(|d| d.0.definition_id == occurrence.definition_id)
            .unwrap();
        let (expected, perimeter) = if definition.2.len() == 6 {
            (200.0, 60.0)
        } else {
            (25.0 * std::f64::consts::PI, 10.0 * std::f64::consts::PI)
        };
        let tolerance = perimeter * SECTION_SAMPLING_TOLERANCE_MM
            + std::f64::consts::PI * SECTION_SAMPLING_TOLERANCE_MM.powi(2);
        assert!((areas[&occurrence.occurrence_id] - expected).abs() <= tolerance);
    }
}

#[tokio::test]
async fn durable_authoring_roundtrip_preserves_sources_occurrences_faces_and_native_sections() {
    let workspace = Workspace::new();
    let project_path = workspace.path("assembly");
    let box_path = workspace.source("box-mm.step");
    let cylinder_path = workspace.source("cylinder.step");
    let mut client = spawn().await;
    let initial = info(&mut client).await;
    assert!(!initial.read_only);
    assert!(!initial.can_undo);
    assert!(initial.path_label.is_none());
    let (created, empty) = new_project(&mut client, false).await;
    assert_ne!(created.project_id, initial.project_id);
    assert_eq!(empty.occurrence_count, 0);
    project_rejection(
        &mut client,
        ProjectCommand::Save {
            session_id: empty.session_id.clone(),
            base_revision: empty.revision,
            target: None,
            copy_only: false,
        },
        ProjectErrorCode::NoSavedPath,
    )
    .await;
    assert_eq!(info(&mut client).await, created);
    import(&mut client, &box_path, RigidPoseMm::IDENTITY).await;
    import(&mut client, &cylinder_path, translated(40.0)).await;
    let (definitions, _) = records(&mut client).await;
    let box_id = definitions
        .iter()
        .find(|d| d.face_count == 6)
        .unwrap()
        .definition_id
        .clone();
    let rotated = RigidPoseMm {
        translation_mm: [80.0, 0.0, 0.0],
        rotation_xyzw: [
            0.0,
            0.0,
            std::f64::consts::FRAC_1_SQRT_2,
            std::f64::consts::FRAC_1_SQRT_2,
        ],
    };
    add(&mut client, box_id, rotated).await;
    let (_, occurrences) = records(&mut client).await;
    let third = occurrences[2].occurrence_id;
    let before_pose = info(&mut client).await;
    let moved = RigidPoseMm {
        translation_mm: [100.0, 0.0, 0.0],
        ..rotated
    };
    pose(&mut client, third, moved).await;
    let edited = info(&mut client).await;
    assert!(edited.revision > before_pose.revision);
    let (undone, _) = history(&mut client, false).await;
    assert!(undone.revision > edited.revision);
    assert_eq!(records(&mut client).await.1[2].pose, rotated);
    let (redone, _) = history(&mut client, true).await;
    assert!(redone.revision > undone.revision);
    assert_eq!(records(&mut client).await.1[2].pose, moved);
    let saved = save(&mut client, Some(&project_path)).await;
    assert!(saved.can_undo);
    remove(&mut client, third).await;
    assert!(info(&mut client).await.dirty);
    let (equal_to_saved, _) = history(&mut client, false).await;
    assert!(
        !equal_to_saved.dirty,
        "semantic equality, not revision equality, owns dirty"
    );
    assert!(equal_to_saved.revision > saved.revision);
    assert!(equal_to_saved.can_redo);
    let checkpoint = save(&mut client, None).await;
    assert!(
        checkpoint.can_undo && checkpoint.can_redo,
        "save retains both history stacks"
    );
    let (removed_again, _) = history(&mut client, true).await;
    assert!(removed_again.dirty);
    history(&mut client, false).await;
    assert!(!info(&mut client).await.dirty);
    let captured = native_snapshot(&mut client).await;
    assert_eq!(captured.definitions.len(), 2);
    assert_eq!(captured.occurrences.len(), 3);
    let sections = section_areas(&mut client).await;
    assert_analytic_sections(&captured, &sections);
    let old_reference = reference(&mut client).await;
    let native_face = inspect(&mut client, old_reference.clone()).await;
    let old_session = client.hello().session_id.clone();
    client.shutdown().await.unwrap();
    std::fs::remove_file(box_path).unwrap();
    std::fs::remove_file(cylinder_path).unwrap();
    let mut reopened = spawn().await;
    assert_ne!(reopened.hello().session_id, old_session);
    open(&mut reopened, &project_path, false, false, false).await;
    let loaded = info(&mut reopened).await;
    assert_eq!(loaded.project_id, checkpoint.project_id);
    assert_eq!(loaded.revision, checkpoint.revision);
    assert!(!loaded.dirty && !loaded.can_undo && !loaded.can_redo);
    assert_eq!(native_snapshot(&mut reopened).await, captured);
    let reopened_sections = section_areas(&mut reopened).await;
    assert_analytic_sections(&captured, &reopened_sections);
    for (occurrence, area) in sections {
        assert!((reopened_sections[&occurrence] - area).abs() <= SECTION_SAMPLING_TOLERANCE_MM);
    }
    stale_reference(&mut reopened, old_reference).await;
    let fresh_reference = reference(&mut reopened).await;
    let fresh_face = inspect(&mut reopened, fresh_reference).await;
    assert_eq!(fresh_face.face, native_face.face);
    assert_eq!(fresh_face.provenance, native_face.provenance);
    assert_eq!(fresh_face.pose, native_face.pose);
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn dirty_replacement_requires_discard_and_same_path_writer_reopen_invalidates_old_references()
{
    let workspace = Workspace::new();
    let path = workspace.path("project");
    let mut client = spawn().await;
    import(&mut client, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    save(&mut client, Some(&path)).await;
    let saved = native_snapshot(&mut client).await;
    let occurrence = saved.occurrences[0].occurrence_id;
    pose(&mut client, occurrence, translated(15.0)).await;
    let before = scene(&mut client).await;
    let dirty = info(&mut client).await;
    project_error(
        client
            .project(ProjectCommand::New {
                session_id: before.session_id.clone(),
                base_revision: before.revision,
                discard_changes: false,
            })
            .await,
        ProjectErrorCode::DirtyProject,
    );
    project_rejection(
        &mut client,
        ProjectCommand::Open {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            path: native(&path),
            read_only: false,
            recover_previous: false,
            discard_changes: false,
        },
        ProjectErrorCode::DirtyProject,
    )
    .await;
    assert_eq!(scene(&mut client).await, before);
    assert_eq!(info(&mut client).await, dirty);
    history(&mut client, false).await;
    let clean_epoch = scene(&mut client).await;
    let old_reference = reference(&mut client).await;
    let reopened = open(&mut client, &path, false, false, false).await;
    assert_eq!(reopened.session_id, clean_epoch.session_id);
    assert!(reopened.revision > clean_epoch.revision);
    assert_eq!(native_snapshot(&mut client).await, saved);
    stale_reference(&mut client, old_reference).await;
    import(&mut client, &fixture("cylinder.step"), translated(40.0)).await;
    let discarded_id = records(&mut client).await.1[1].occurrence_id;
    let discarded_revision = info(&mut client).await.revision;
    let discarded_reference = reference(&mut client).await;
    assert!(info(&mut client).await.dirty);
    open(&mut client, &path, false, false, true).await;
    assert_eq!(native_snapshot(&mut client).await, saved);
    assert!(
        info(&mut client).await.revision >= discarded_revision,
        "same-project replacement cannot rewind authoring revision"
    );
    stale_reference(&mut client, discarded_reference).await;
    add(
        &mut client,
        saved.occurrences[0].definition_id.clone(),
        translated(60.0),
    )
    .await;
    assert!(records(&mut client).await.1[1].occurrence_id > discarded_id);
    assert!(info(&mut client).await.revision > discarded_revision);
    open(&mut client, &path, false, false, true).await;
    let old = reference(&mut client).await;
    pose(&mut client, occurrence, translated(20.0)).await;
    let old_id = info(&mut client).await.project_id;
    let (new, empty) = new_project(&mut client, true).await;
    assert_ne!(new.project_id, old_id);
    assert_eq!(empty.occurrence_count, 0);
    assert!(!new.can_undo && !new.can_redo);
    stale_reference(&mut client, old).await;
    // Replacing the attached project releases the lock; another writer can now open it.
    let mut another = spawn().await;
    open(&mut another, &path, false, false, false).await;
    another.shutdown().await.unwrap();
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_history_pins_survive_final_removal_and_history_is_bounded_without_id_reuse() {
    let workspace = Workspace::new();
    let mut client = spawn().await;
    import(&mut client, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    save(&mut client, Some(&workspace.path("project"))).await;
    let original = native_snapshot(&mut client).await;
    let occurrence = original.occurrences[0].occurrence_id;
    let definition_id = original.occurrences[0].definition_id.clone();
    let original_areas = section_areas(&mut client).await;
    let empty = remove(&mut client, occurrence).await;
    assert_eq!(empty.occurrence_count, 0);
    assert_eq!(empty.definition_count, 0);
    let removed = info(&mut client).await;
    assert!(removed.can_undo && removed.dirty);
    let (restored, _) = history(&mut client, false).await;
    assert!(restored.revision > removed.revision);
    assert!(!restored.dirty);
    assert_eq!(native_snapshot(&mut client).await, original);
    assert_eq!(section_areas(&mut client).await, original_areas);
    let current_reference = reference(&mut client).await;
    inspect(&mut client, current_reference).await;
    history(&mut client, true).await;
    history(&mut client, false).await;
    add(&mut client, definition_id.clone(), translated(40.0)).await;
    assert!(!info(&mut client).await.can_redo);
    let allocated = records(&mut client).await.1[1].occurrence_id;
    history(&mut client, false).await;
    add(&mut client, definition_id, translated(60.0)).await;
    let next = records(&mut client).await.1[1].occurrence_id;
    assert!(
        next > allocated,
        "undo cannot rewind the occurrence allocator"
    );
    let revision = info(&mut client).await.revision;
    for index in 1..=70 {
        pose(&mut client, occurrence, translated(index as f64)).await;
    }
    let saved = save(&mut client, None).await;
    assert!(saved.can_undo);
    let mut last_revision = saved.revision;
    let mut count = 0;
    while info(&mut client).await.can_undo {
        let (undone, _) = history(&mut client, false).await;
        assert!(undone.revision > last_revision);
        last_revision = undone.revision;
        count += 1;
        assert!(count <= MAX_PROJECT_HISTORY);
    }
    assert_eq!(count, MAX_PROJECT_HISTORY);
    assert!(last_revision > revision);
    assert_eq!(records(&mut client).await.1[0].pose, translated(6.0));
    let summary = scene(&mut client).await;
    project_error(
        client
            .project(ProjectCommand::Undo {
                session_id: summary.session_id,
                base_revision: summary.revision,
            })
            .await,
        ProjectErrorCode::NoUndo,
    );
    for _ in 0..MAX_PROJECT_HISTORY {
        history(&mut client, true).await;
    }
    assert!(!info(&mut client).await.dirty);
    assert!(!info(&mut client).await.can_redo);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn writer_lock_read_only_snapshot_and_killed_writer_have_actual_process_lifetimes() {
    let workspace = Workspace::new();
    let path = workspace.path("project");
    let mut writer = spawn().await;
    import(&mut writer, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    let saved = save(&mut writer, Some(&path)).await;
    let original = native_snapshot(&mut writer).await;
    let mut contender = spawn().await;
    import(
        &mut contender,
        &fixture("cylinder.step"),
        RigidPoseMm::IDENTITY,
    )
    .await;
    let contender_scene = scene(&mut contender).await;
    let contender_info = info(&mut contender).await;
    let id = start_open(&mut contender, &path, false, false, true).await;
    project_job_error(
        &wait_job(&mut contender, id).await,
        ProjectErrorCode::ProjectLocked,
    );
    assert_eq!(scene(&mut contender).await, contender_scene);
    assert_eq!(info(&mut contender).await, contender_info);
    contender.ping().await.unwrap();
    let mut reader = spawn().await;
    open(&mut reader, &path, true, false, false).await;
    let read_info = info(&mut reader).await;
    assert!(read_info.read_only && !read_info.dirty);
    assert_eq!(read_info.project_id, saved.project_id);
    assert_eq!(native_snapshot(&mut reader).await, original);
    assert_analytic_sections(&original, &section_areas(&mut reader).await);
    let before = scene(&mut reader).await;
    let occurrence = original.occurrences[0].occurrence_id;
    let definition = original.occurrences[0].definition_id.clone();
    for operation in [
        GeometryCommand::ImportPart {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            source: native(&fixture("cylinder.step")),
            options: spiling_contracts::geometry::ModelImportOptions::default(),
            initial_pose: RigidPoseMm::IDENTITY,
        },
        GeometryCommand::AddInstance {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            definition_id: definition,
            pose: translated(40.0),
        },
        GeometryCommand::SetInstancePose {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            project_revision: read_info.revision,
            occurrence_id: occurrence,
            pose: translated(20.0),
        },
        GeometryCommand::RemoveInstance {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            occurrence_id: occurrence,
        },
    ] {
        match reader.geometry(operation).await {
            Ok(GeometryResponse::OperationAccepted { operation }) => {
                let job = wait_job(&mut reader, operation.name).await;
                project_job_error(&job, ProjectErrorCode::ReadOnly);
            }
            result => project_error(result, ProjectErrorCode::ReadOnly),
        }
    }
    for operation in [
        ProjectCommand::Undo {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
        },
        ProjectCommand::Redo {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
        },
        ProjectCommand::Save {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            target: None,
            copy_only: false,
        },
        ProjectCommand::Save {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            target: Some(native(&workspace.path("read-only-copy"))),
            copy_only: false,
        },
    ] {
        project_rejection(&mut reader, operation, ProjectErrorCode::ReadOnly).await;
    }
    assert_eq!(scene(&mut reader).await, before);
    assert_eq!(info(&mut reader).await, read_info);
    pose(&mut writer, occurrence, translated(25.0)).await;
    let later = save(&mut writer, None).await;
    assert!(later.revision > read_info.revision);
    assert_eq!(
        native_snapshot(&mut reader).await,
        original,
        "read-only snapshot must not mix later commits"
    );
    writer.terminate().await.unwrap();
    assert!(!writer.status().await.unwrap());
    open(&mut contender, &path, false, false, true).await;
    assert_eq!(info(&mut contender).await.revision, later.revision);
    assert_eq!(records(&mut contender).await.1[0].pose, translated(25.0));
    reader.ping().await.unwrap();
    reader.shutdown().await.unwrap();
    contender.shutdown().await.unwrap();
}

async fn failed_open_preserves(client: &mut EngineClient, path: &Path, code: ProjectErrorCode) {
    let before_scene = scene(client).await;
    let before_info = info(client).await;
    let before_native = native_snapshot(client).await;
    let old_face = reference(client).await;
    let id = start_open(client, path, false, false, true).await;
    project_job_error(&wait_job(client, id).await, code);
    assert_eq!(scene(client).await, before_scene);
    assert_eq!(info(client).await, before_info);
    assert_eq!(native_snapshot(client).await, before_native);
    inspect(client, old_face).await;
    client.ping().await.unwrap();
}

#[tokio::test]
async fn invalid_manifests_assets_and_native_admission_preserve_the_entire_live_project() {
    let workspace = Workspace::new();
    let valid = workspace.path("valid");
    let mut client = spawn().await;
    import(&mut client, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    save(&mut client, Some(&valid)).await;
    // Keep this writer attachment and history alive across every failed replacement.
    let occurrence = records(&mut client).await.1[0].occurrence_id;
    pose(&mut client, occurrence, translated(10.0)).await;
    let baseline = manifest(&valid);
    for (name, code) in [
        ("invalid-json", ProjectErrorCode::InvalidProject),
        ("unsupported-format", ProjectErrorCode::UnsupportedFormat),
        ("invalid-identity", ProjectErrorCode::InvalidProject),
        ("duplicate-occurrence", ProjectErrorCode::InvalidProject),
        ("invalid-pose", ProjectErrorCode::InvalidProject),
        ("invalid-counter", ProjectErrorCode::InvalidProject),
        ("dangling-definition", ProjectErrorCode::InvalidProject),
        ("provenance-mismatch", ProjectErrorCode::InvalidProject),
        ("missing-asset", ProjectErrorCode::InvalidProject),
        ("corrupt-asset", ProjectErrorCode::InvalidProject),
    ] {
        let path = workspace.path(name);
        copy_project(&valid, &path);
        let mut changed = baseline.clone();
        match name {
            "invalid-json" => {
                support::write_root(&path, b"{\"format_version\":", &[]);
            }
            "unsupported-format" => {
                changed.format_version += 1;
                write_manifest(&path, &changed);
            }
            "invalid-identity" => {
                changed.definitions[0].definition_id = DefinitionId::parse("a".repeat(64)).unwrap();
                write_manifest(&path, &changed);
            }
            "duplicate-occurrence" => {
                let duplicate = changed.layouts[0].occurrences[0].clone();
                changed.layouts[0].occurrences.push(duplicate);
                write_manifest(&path, &changed);
            }
            "invalid-pose" => {
                changed.layouts[0].occurrences[0].pose.rotation_xyzw = [0.0; 4];
                write_manifest(&path, &changed);
            }
            "invalid-counter" => {
                changed.next_occurrence = changed.layouts[0].occurrences[0].occurrence_id.get();
                write_manifest(&path, &changed);
            }
            "dangling-definition" => {
                changed.layouts[0].occurrences[0].definition_id =
                    DefinitionId::parse("a".repeat(64)).unwrap();
                write_manifest(&path, &changed);
            }
            "provenance-mismatch" => {
                changed.definitions[0].provenance.source_unit = SourceUnit::Inch;
                write_manifest(&path, &changed);
            }
            "missing-asset" => {
                support::remove_source_membership(&path);
            }
            "corrupt-asset" => {
                support::corrupt_object(&path, &changed.definitions[0].provenance.source_hash);
            }
            _ => unreachable!(),
        }
        failed_open_preserves(&mut client, &path, code).await;
    }
    // The original lock survived all failures, and the attached save path still works.
    let mut contender = spawn().await;
    let id = start_open(&mut contender, &valid, false, false, false).await;
    project_job_error(
        &wait_job(&mut contender, id).await,
        ProjectErrorCode::ProjectLocked,
    );
    contender.shutdown().await.unwrap();
    save(&mut client, None).await;
    client.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn project_file_symlinks_hardlinks_and_directories_are_not_project_inputs() {
    use std::os::unix::fs::symlink;
    let workspace = Workspace::new();
    let valid = workspace.path("valid");
    let mut client = spawn().await;
    import(&mut client, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    save(&mut client, Some(&valid)).await;
    for name in ["project-symlink", "project-hardlink", "project-directory"] {
        let path = workspace.path(name);
        if name == "project-directory" {
            std::fs::create_dir(&path).unwrap();
            failed_open_preserves(&mut client, &path, ProjectErrorCode::UnsupportedFormat).await;
        } else if name == "project-hardlink" {
            let original = workspace.path("hardlink-original.spil");
            copy_project(&valid, &original);
            std::fs::hard_link(original, &path).unwrap();
            failed_open_preserves(&mut client, &path, ProjectErrorCode::InvalidProject).await;
        } else {
            symlink(&valid, &path).unwrap();
            failed_open_preserves(&mut client, &path, ProjectErrorCode::InvalidProject).await;
        }
    }
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_open_preserves_project_scene_history_and_writer_attachment() {
    let workspace = Workspace::new();
    let heavy_path = workspace.path("heavy");
    let mut builder = spawn().await;
    import(
        &mut builder,
        &fixture("perforated-plate.step"),
        RigidPoseMm::IDENTITY,
    )
    .await;
    save(&mut builder, Some(&heavy_path)).await;
    builder.shutdown().await.unwrap();
    let original_path = workspace.path("original");
    let mut client = spawn().await;
    import(&mut client, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    save(&mut client, Some(&original_path)).await;
    let occurrence = records(&mut client).await.1[0].occurrence_id;
    pose(&mut client, occurrence, translated(15.0)).await;
    let before_scene = scene(&mut client).await;
    let before_info = info(&mut client).await;
    let before_native = native_snapshot(&mut client).await;
    let pid = client.pid();
    let old_face = reference(&mut client).await;
    let job_id = start_open(&mut client, &heavy_path, false, false, true).await;
    let started = Instant::now();
    client.rpc().cancel_operation(&job_id).await.unwrap();
    let job = client.native_operation(&job_id).await.unwrap();
    assert!(started.elapsed() < Duration::from_millis(500));
    assert!(matches!(
        job.status,
        JobStatus::Cancelling | JobStatus::Cancelled
    ));
    let cancelled = wait_job(&mut client, job_id).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled, "{cancelled:?}");
    assert!(cancelled.result.is_none());
    assert_eq!(scene(&mut client).await, before_scene);
    assert_eq!(info(&mut client).await, before_info);
    assert_eq!(native_snapshot(&mut client).await, before_native);
    assert_eq!(client.pid(), pid);
    inspect(&mut client, old_face).await;
    let (undone, _) = history(&mut client, false).await;
    assert!(!undone.dirty);
    let mut contender = spawn().await;
    let id = start_open(&mut contender, &original_path, false, false, false).await;
    project_job_error(
        &wait_job(&mut contender, id).await,
        ProjectErrorCode::ProjectLocked,
    );
    // A cancelled staged open releases its candidate writer lock as well.
    open(&mut contender, &heavy_path, false, false, false).await;
    // Cancellation before a first-save commit preserves the attached checkpoint;
    // cancellation after commit must truthfully report the committed outcome.
    let heavy_occurrence = records(&mut contender).await.1[0].occurrence_id;
    pose(&mut contender, heavy_occurrence, translated(5.0)).await;
    let save_before = info(&mut contender).await;
    let save_scene = scene(&mut contender).await;
    let save_target = workspace.path("cancel-save");
    let save_id = start_save(&mut contender, Some(&save_target)).await;
    contender.rpc().cancel_operation(&save_id).await.unwrap();
    let outcome = wait_job(&mut contender, save_id).await;
    assert_eq!(scene(&mut contender).await, save_scene);
    assert!(
        matches!(outcome.status, JobStatus::Cancelled | JobStatus::Completed),
        "{outcome:?}"
    );
    if outcome.status == JobStatus::Cancelled {
        assert!(outcome.result.is_none());
        assert_eq!(info(&mut contender).await, save_before);
        assert!(!save_target.exists());
        save(&mut contender, None).await;
    } else {
        assert!(outcome.error.is_none());
        let Some(JobResult::ProjectSaved { info: committed }) = outcome.result else {
            panic!("a commit cannot be reported as cancellation");
        };
        assert!(!committed.dirty && committed.can_undo);
        assert_eq!(committed.revision, save_before.revision);
        assert_eq!(info(&mut contender).await, committed);
        let mut observer = spawn().await;
        open(&mut observer, &save_target, true, false, false).await;
        assert_eq!(records(&mut observer).await.1[0].pose, translated(5.0));
        observer.shutdown().await.unwrap();
    }
    // A cancellation arriving after observed native ACK/commit cannot change the
    // durable receipt or report rollback through the actual gRPC consumer surface.
    let committed_id = start_save(&mut contender, None).await;
    let committed = wait_job(&mut contender, committed_id.clone()).await;
    assert_eq!(committed.status, JobStatus::Completed, "{committed:?}");
    assert!(matches!(
        committed.result,
        Some(JobResult::ProjectSaved { .. })
    ));
    let before_late_cancel = contender.rpc().get_operation(&committed_id).await.unwrap();
    contender
        .rpc()
        .cancel_operation(&committed_id)
        .await
        .unwrap();
    let after_late_cancel = contender.rpc().get_operation(&committed_id).await.unwrap();
    assert_eq!(after_late_cancel, before_late_cancel);
    contender.shutdown().await.unwrap();
    save(&mut client, None).await;
    client.shutdown().await.unwrap();
}

// Scoped fault injection keeps process environment private to this supervised child.
// Authoring, observation and recovery use the same authenticated public gRPC API.
struct FaultChild {
    client: EngineClient,
    store: tempfile::TempDir,
}
impl FaultChild {
    async fn spawn(stage: &str) -> Self {
        let store = tempfile::tempdir().unwrap();
        let mut command = Command::new(ENGINE);
        command.env("SPILING_PROJECT_FAULT", stage);
        let client = EngineClient::spawn_command(command, store.path())
            .await
            .unwrap();
        assert_eq!(Some(client.hello().pid), client.pid());
        Self { client, store }
    }
    async fn open(&mut self, path: &Path) -> SceneSummary {
        open(&mut self.client, path, false, false, false).await
    }
    async fn import(&mut self, source: &Path) -> SceneSummary {
        import(&mut self.client, source, translated(40.0)).await
    }
    async fn crash_save(mut self, target: Option<&Path>) {
        let operation_name = start_save(&mut self.client, target).await;
        let rpc = self.client.rpc();
        let observation = async {
            // A crash may beat subscription; any delivered snapshot must remain unfinished.
            if let Ok(mut stream) = rpc.watch_operation(&operation_name).await {
                while let Ok(Some(operation)) = stream.message().await {
                    assert!(
                        !operation.done,
                        "save completion must not precede injected exit"
                    );
                    let view = spiling_contracts::native_operation_view(&operation).unwrap();
                    assert!(view.result.is_none() && view.error.is_none());
                }
            }
        };
        let exit = async {
            while self.client.status().await.unwrap() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            self.client.wait_exit().await.unwrap()
        };
        let (_, status) = timeout(Duration::from_secs(70), async {
            tokio::join!(observation, exit)
        })
        .await
        .unwrap();
        assert_eq!(
            status.code(),
            Some(86),
            "fault must kill the actual engine process"
        );
        // Restart observation proves no successful save was durably acknowledged before exit.
        let mut observer = EngineClient::spawn_in(ENGINE, self.store.path())
            .await
            .unwrap();
        let retained = observer.native_operation(&operation_name).await.unwrap();
        assert_eq!(retained.status, JobStatus::Interrupted, "{retained:?}");
        assert!(
            retained.result.is_none(),
            "save completion must not precede injected exit"
        );
        observer.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn actual_save_process_faults_publish_only_complete_current_or_explicit_previous_snapshots() {
    let workspace = Workspace::new();
    for stage in [
        "candidate_staged",
        "rows_inserted",
        "before_commit",
        "after_commit",
    ] {
        let path = workspace.path(stage);
        let mut seed = spawn().await;
        import(&mut seed, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
        let original = native_snapshot(&mut seed).await;
        save(&mut seed, Some(&path)).await;
        let occurrence = records(&mut seed).await.1[0].occurrence_id;
        pose(&mut seed, occurrence, translated(5.0)).await;
        pose(&mut seed, occurrence, RigidPoseMm::IDENTITY).await;
        let saved = save(&mut seed, None).await;
        let (_, current_root, previous_root) = support::heads(&path);
        assert_ne!(Some(current_root), previous_root);
        seed.shutdown().await.unwrap();
        let mut fault = FaultChild::spawn(stage).await;
        fault.open(&path).await;
        let staged = fault.import(&fixture("cylinder.step")).await;
        assert_eq!(staged.occurrence_count, 2);
        fault.crash_save(None).await;
        let mut current = spawn().await;
        let visible = open(&mut current, &path, false, false, false).await;
        let visible_info = info(&mut current).await;
        assert_eq!(visible_info.project_id, saved.project_id);
        assert!(!visible_info.dirty && !visible_info.recovered_previous);
        if stage == "after_commit" {
            assert_eq!(visible.occurrence_count, 2);
            assert_eq!(visible_info.revision.get(), saved.revision.get() + 1);
            assert_analytic_sections(
                &native_snapshot(&mut current).await,
                &section_areas(&mut current).await,
            );
        } else {
            assert_eq!(visible.occurrence_count, 1);
            assert_eq!(visible_info.revision, saved.revision);
            assert_eq!(native_snapshot(&mut current).await, original);
        }
        current.shutdown().await.unwrap();
        let mut recovered = spawn().await;
        open(&mut recovered, &path, false, true, false).await;
        let recovered_info = info(&mut recovered).await;
        assert!(recovered_info.recovered_previous && recovered_info.dirty);
        assert_eq!(recovered_info.project_id, saved.project_id);
        assert!(
            recovered_info.revision > saved.revision,
            "recovery cannot rewind the persistent revision"
        );
        assert!(!recovered_info.can_undo && !recovered_info.can_redo);
        assert_eq!(native_snapshot(&mut recovered).await, original);
        assert_analytic_sections(&original, &section_areas(&mut recovered).await);
        recovered.shutdown().await.unwrap();
        support::corrupt_root(&path, false);
        let mut live = spawn().await;
        import(&mut live, &fixture("cylinder.step"), translated(40.0)).await;
        failed_open_preserves(&mut live, &path, ProjectErrorCode::InvalidProject).await;
        open(&mut live, &path, false, true, true).await;
        assert!(info(&mut live).await.recovered_previous);
        assert_eq!(native_snapshot(&mut live).await, original);
        let before = info(&mut live).await;
        let operation = start_save(&mut live, None).await;
        project_job_error(
            &wait_job(&mut live, operation).await,
            ProjectErrorCode::ResourceLimit,
        );
        assert_eq!(info(&mut live).await, before);
        assert!(support::inspect_and_remove_interrupted_scratch(&workspace.0) > 0);
        let recovery_saved = save(&mut live, None).await;
        assert!(!recovery_saved.recovered_previous);
        open(&mut live, &path, false, true, false).await;
        assert!(info(&mut live).await.revision > recovery_saved.revision);
        assert_eq!(native_snapshot(&mut live).await, original);
        let recovery_scene = scene(&mut live).await;
        let recovery_info = info(&mut live).await;
        support::corrupt_root(&path, true);
        let id = start_open(&mut live, &path, false, true, true).await;
        project_job_error(
            &wait_job(&mut live, id).await,
            ProjectErrorCode::InvalidProject,
        );
        assert_eq!(scene(&mut live).await, recovery_scene);
        assert_eq!(info(&mut live).await, recovery_info);
        assert_eq!(native_snapshot(&mut live).await, original);
        live.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn first_save_faults_do_not_strand_the_destination_or_overwrite_foreign_files() {
    let workspace = Workspace::new();
    for stage in [
        "candidate_staged",
        "rows_inserted",
        "after_commit",
        "before_publish",
        "before_commit",
        "target_published",
    ] {
        let target = workspace.path(stage);
        let mut fault = FaultChild::spawn(stage).await;
        fault.import(&fixture("cylinder.step")).await;
        fault.crash_save(Some(&target)).await;
        let mut retry = spawn().await;
        if stage == "target_published" {
            open(&mut retry, &target, false, false, false).await;
            assert_eq!(scene(&mut retry).await.occurrence_count, 1);
            assert!(support::inspect_and_remove_interrupted_scratch(&workspace.0) > 0);
        } else {
            assert!(
                !target.exists(),
                "precommit first-save crash must not occupy the target"
            );
            import(&mut retry, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
            let before = info(&mut retry).await;
            let operation = start_save(&mut retry, Some(&target)).await;
            project_job_error(
                &wait_job(&mut retry, operation).await,
                ProjectErrorCode::ResourceLimit,
            );
            assert_eq!(info(&mut retry).await, before);
            assert!(support::inspect_and_remove_interrupted_scratch(&workspace.0) > 0);
            save(&mut retry, Some(&target)).await;
        }
        retry.shutdown().await.unwrap();
    }
    let foreign = workspace.path("foreign");
    std::fs::create_dir(&foreign).unwrap();
    std::fs::write(foreign.join("keep"), b"foreign content").unwrap();
    let mut client = spawn().await;
    import(&mut client, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    let before = info(&mut client).await;
    let job_id = start_save(&mut client, Some(&foreign)).await;
    let job = wait_job(&mut client, job_id).await;
    project_job_error(&job, ProjectErrorCode::Io);
    assert_eq!(info(&mut client).await, before);
    assert_eq!(
        std::fs::read(foreign.join("keep")).unwrap(),
        b"foreign content"
    );
    assert_eq!(std::fs::read_dir(&foreign).unwrap().count(), 1);
    let occupied = workspace.path("occupied.spil");
    std::fs::write(&occupied, b"foreign file").unwrap();
    let operation = start_save(&mut client, Some(&occupied)).await;
    project_job_error(
        &wait_job(&mut client, operation).await,
        ProjectErrorCode::Io,
    );
    assert_eq!(info(&mut client).await, before);
    assert_eq!(std::fs::read(occupied).unwrap(), b"foreign file");
    save(&mut client, Some(&workspace.path("retry"))).await;
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn directories_and_foreign_sqlite_files_are_refused_without_mutation() {
    let workspace = Workspace::new();
    let legacy = workspace.path("legacy.spil");
    std::fs::create_dir(&legacy).unwrap();
    std::fs::write(legacy.join("manifest.json"), b"{}").unwrap();
    let foreign = workspace.path("foreign.spil");
    let connection = rusqlite::Connection::open(&foreign).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE foreign_data(value TEXT); INSERT INTO foreign_data VALUES('keep')",
        )
        .unwrap();
    drop(connection);
    let foreign_bytes = std::fs::read(&foreign).unwrap();
    let mut client = spawn().await;
    import(&mut client, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    for path in [&legacy, &foreign] {
        failed_open_preserves(&mut client, path, ProjectErrorCode::UnsupportedFormat).await;
    }
    assert_eq!(std::fs::read(&foreign).unwrap(), foreign_bytes);
    assert_eq!(std::fs::read(legacy.join("manifest.json")).unwrap(), b"{}");
    assert_eq!(std::fs::read_dir(legacy).unwrap().count(), 1);
    client.shutdown().await.unwrap();
}

async fn maintain(
    client: &mut EngineClient,
    action: StorageMaintenanceAction,
    target: Option<&Path>,
) -> NativeOperationView {
    let session_id = client.hello().session_id.clone();
    let base_revision = info(client).await.revision;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::StorageMaintenance {
            session_id,
            base_revision,
            action,
            target: target.map(native),
        })
        .await
        .unwrap()
    else {
        panic!("maintenance must use Jobs");
    };
    wait_job(client, operation.name).await
}

fn maintenance_stats(
    operation: NativeOperationView,
    action: StorageMaintenanceAction,
) -> ProjectStorageStats {
    assert_eq!(operation.status, JobStatus::Completed, "{operation:?}");
    assert!(operation.outputs.is_empty());
    let Some(JobResult::ProjectStorageMaintained {
        action: completed,
        stats,
    }) = operation.result
    else {
        panic!("missing typed maintenance result");
    };
    assert_eq!(completed, action);
    stats.validate().unwrap();
    stats
}

#[tokio::test]
async fn storage_maintenance_preserves_live_history_scene_and_both_committed_roots() {
    let workspace = Workspace::new();
    let path = workspace.path("maintenance.spil");
    let compact = workspace.path("compact.spil");
    let mut client = spawn().await;
    let session_id = client.hello().session_id.clone();
    project_rejection(
        &mut client,
        ProjectCommand::StorageMaintenance {
            session_id,
            base_revision: ProjectRevision(0),
            action: StorageMaintenanceAction::Stats,
            target: None,
        },
        ProjectErrorCode::NoSavedPath,
    )
    .await;
    import(&mut client, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    save(&mut client, Some(&path)).await;
    let occurrence = records(&mut client).await.1[0].occurrence_id;
    for offset in [1.0, 2.0] {
        pose(&mut client, occurrence, translated(offset)).await;
        save(&mut client, None).await;
    }
    pose(&mut client, occurrence, translated(3.0)).await;
    let before = info(&mut client).await;
    let before_scene = scene(&mut client).await;
    let heads = support::heads(&path);
    let stats = maintenance_stats(
        maintain(&mut client, StorageMaintenanceAction::Stats, None).await,
        StorageMaintenanceAction::Stats,
    );
    assert!(stats.snapshots > 2 && stats.unreachable_payload_bytes > 0);
    assert_eq!(stats.retained_roots, 2);
    assert_eq!(stats.limits.chunk_bytes, 262144);
    assert_eq!(info(&mut client).await, before);
    let collected = maintenance_stats(
        maintain(
            &mut client,
            StorageMaintenanceAction::CollectUnreachable,
            None,
        )
        .await,
        StorageMaintenanceAction::CollectUnreachable,
    );
    assert_eq!(collected.snapshots, 2);
    assert_eq!(collected.unreachable_payload_bytes, 0);
    assert_eq!(support::heads(&path), heads);
    let copied = maintenance_stats(
        maintain(
            &mut client,
            StorageMaintenanceAction::CompactToNew,
            Some(&compact),
        )
        .await,
        StorageMaintenanceAction::CompactToNew,
    );
    assert_eq!(copied.snapshots, 2);
    assert_eq!(copied.unreachable_payload_bytes, 0);
    let compact_heads = support::heads(&compact);
    assert_eq!((compact_heads.1, compact_heads.2), (heads.1, heads.2));
    assert_eq!(support::guard(&compact), support::guard(&path));
    assert!(compact.is_file());
    assert_eq!(info(&mut client).await, before);
    assert_eq!(scene(&mut client).await, before_scene);
    let compact_bytes = std::fs::read(&compact).unwrap();
    project_job_error(
        &maintain(
            &mut client,
            StorageMaintenanceAction::CompactToNew,
            Some(&compact),
        )
        .await,
        ProjectErrorCode::Io,
    );
    assert_eq!(std::fs::read(&compact).unwrap(), compact_bytes);
    assert_eq!(info(&mut client).await, before);
    client
        .project(ProjectCommand::Undo {
            session_id: before_scene.session_id.clone(),
            base_revision: before_scene.revision,
        })
        .await
        .unwrap();
    assert_eq!(records(&mut client).await.1[0].pose, translated(2.0));
    client.shutdown().await.unwrap();
    let mut observer = spawn().await;
    open(&mut observer, &compact, true, false, false).await;
    assert_eq!(records(&mut observer).await.1[0].pose, translated(2.0));
    let read_only_info = info(&mut observer).await;
    maintenance_stats(
        maintain(&mut observer, StorageMaintenanceAction::Stats, None).await,
        StorageMaintenanceAction::Stats,
    );
    for (action, target) in [
        (StorageMaintenanceAction::CollectUnreachable, None),
        (
            StorageMaintenanceAction::CompactToNew,
            Some(workspace.path("refused.spil")),
        ),
    ] {
        let session_id = observer.hello().session_id.clone();
        project_rejection(
            &mut observer,
            ProjectCommand::StorageMaintenance {
                session_id,
                base_revision: read_only_info.revision,
                action,
                target: target.as_deref().map(native),
            },
            ProjectErrorCode::ReadOnly,
        )
        .await;
    }
    assert_eq!(info(&mut observer).await, read_only_info);
    open(&mut observer, &compact, true, true, false).await;
    assert_eq!(records(&mut observer).await.1[0].pose, translated(1.0));
    observer.shutdown().await.unwrap();
}

#[tokio::test]
async fn retired_manifest_fault_hooks_are_not_accepted() {
    for stage in [
        "after_assets",
        "before_manifest_replace",
        "after_manifest_replace",
    ] {
        let store = tempfile::tempdir().unwrap();
        let mut command = Command::new(ENGINE);
        command.env("SPILING_PROJECT_FAULT", stage);
        assert!(
            EngineClient::spawn_command(command, store.path())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn corrupt_recovery_guard_refuses_normal_and_previous_open_without_state_loss() {
    let workspace = Workspace::new();
    let path = workspace.path("guard.spil");
    let mut seed = spawn().await;
    import(&mut seed, &fixture("box-mm.step"), RigidPoseMm::IDENTITY).await;
    save(&mut seed, Some(&path)).await;
    let occurrence = records(&mut seed).await.1[0].occurrence_id;
    pose(&mut seed, occurrence, translated(10.0)).await;
    save(&mut seed, None).await;
    seed.shutdown().await.unwrap();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute("UPDATE container SET guard=?1", [b"{}".as_slice()])
        .unwrap();
    let mut live = spawn().await;
    import(&mut live, &fixture("cylinder.step"), RigidPoseMm::IDENTITY).await;
    failed_open_preserves(&mut live, &path, ProjectErrorCode::InvalidProject).await;
    let before = info(&mut live).await;
    let before_native = native_snapshot(&mut live).await;
    let operation = start_open(&mut live, &path, false, true, true).await;
    project_job_error(
        &wait_job(&mut live, operation).await,
        ProjectErrorCode::InvalidProject,
    );
    assert_eq!(info(&mut live).await, before);
    assert_eq!(native_snapshot(&mut live).await, before_native);
    live.shutdown().await.unwrap();
}

#[tokio::test]
async fn source_face_surface_metadata_checks_identity_history_and_native_open_targets() {
    use spiling_contracts::surface::{SurfaceFinish, SurfaceScope, SurfaceScopeKind};
    let workspace = Workspace::new();
    let source = workspace.source("box-mm.step");
    let path = workspace.path("surface-project");
    let mut client = spawn().await;
    import(&mut client, &source, RigidPoseMm::IDENTITY).await;
    let original_scene = scene(&mut client).await;
    let original_native = native_snapshot(&mut client).await;
    let face = reference(&mut client).await;
    let initial = info(&mut client).await;
    let mut invalid = vec![];
    let mut wrong = face.clone();
    wrong.session_id = SessionId::new();
    invalid.push((wrong, ProjectErrorCode::StaleRevision));
    let mut wrong = face.clone();
    wrong.scene_revision = face.scene_revision.next().unwrap();
    invalid.push((wrong, ProjectErrorCode::StaleRevision));
    let mut wrong = face.clone();
    wrong.occurrence_id = OccurrenceId::new(999).unwrap();
    invalid.push((wrong, ProjectErrorCode::InvalidProject));
    let mut wrong = face.clone();
    wrong.definition_id = DefinitionId::parse("0".repeat(64)).unwrap();
    invalid.push((wrong, ProjectErrorCode::InvalidProject));
    let mut wrong = face.clone();
    wrong.face_id = FaceId::parse("step:999999").unwrap();
    invalid.push((wrong, ProjectErrorCode::InvalidProject));
    for (face_ref, code) in invalid {
        let result = client
            .project(ProjectCommand::AddSurfaceFinish {
                session_id: face.session_id.clone(),
                base_revision: initial.revision,
                face_ref,
                scope: SurfaceScopeKind::Occurrence,
                finish: SurfaceFinish::Smooth,
            })
            .await;
        project_error(result, code);
        assert_eq!(info(&mut client).await, initial);
        assert_eq!(scene(&mut client).await, original_scene);
    }
    let ProjectResponse::Status { info: added } = client
        .project(ProjectCommand::AddSurfaceFinish {
            session_id: face.session_id.clone(),
            base_revision: initial.revision,
            face_ref: face.clone(),
            scope: SurfaceScopeKind::Occurrence,
            finish: SurfaceFinish::Smooth,
        })
        .await
        .unwrap()
    else {
        panic!("surface metadata status");
    };
    assert!(added.revision > initial.revision);
    assert_eq!(added.surface_overlays.layers.len(), 1);
    let layer = added.surface_overlays.layers[0].clone();
    assert_eq!(layer.face_id, face.face_id);
    assert_eq!(
        layer.scope,
        SurfaceScope::Occurrence {
            occurrence_id: face.occurrence_id,
            expected_definition_id: face.definition_id.clone(),
        }
    );
    assert_eq!(scene(&mut client).await, original_scene);
    assert_eq!(native_snapshot(&mut client).await, original_native);
    inspect(&mut client, face.clone()).await;
    project_error(
        client
            .project(ProjectCommand::RemoveSurfaceFinish {
                session_id: face.session_id.clone(),
                base_revision: initial.revision,
                layer_id: layer.layer_id,
            })
            .await,
        ProjectErrorCode::StaleRevision,
    );
    assert_eq!(info(&mut client).await, added);
    let ProjectResponse::Status { info: disabled } = client
        .project(ProjectCommand::SetSurfaceFinishEnabled {
            session_id: face.session_id.clone(),
            base_revision: added.revision,
            layer_id: layer.layer_id,
            enabled: false,
        })
        .await
        .unwrap()
    else {
        panic!("surface enable status");
    };
    assert!(!disabled.surface_overlays.layers[0].enabled);
    let ProjectResponse::Status { info: undone } = client
        .project(ProjectCommand::Undo {
            session_id: face.session_id.clone(),
            base_revision: original_scene.revision,
        })
        .await
        .unwrap()
    else {
        panic!("metadata-only undo status");
    };
    assert!(undone.surface_overlays.layers[0].enabled);
    let ProjectResponse::Status { info: redone } = client
        .project(ProjectCommand::Redo {
            session_id: face.session_id.clone(),
            base_revision: original_scene.revision,
        })
        .await
        .unwrap()
    else {
        panic!("metadata-only redo status");
    };
    assert_eq!(redone.surface_overlays, disabled.surface_overlays);
    assert_eq!(scene(&mut client).await, original_scene);
    let saved = save(&mut client, Some(&path)).await;
    std::fs::remove_file(source).unwrap();
    let mut reader = spawn().await;
    open(&mut reader, &path, true, false, false).await;
    let read_info = info(&mut reader).await;
    assert_eq!(read_info.surface_overlays, saved.surface_overlays);
    let read_face = reference(&mut reader).await;
    for command in [
        ProjectCommand::AddSurfaceFinish {
            session_id: read_face.session_id.clone(),
            base_revision: read_info.revision,
            face_ref: read_face.clone(),
            scope: SurfaceScopeKind::Definition,
            finish: SurfaceFinish::Smooth,
        },
        ProjectCommand::RemoveSurfaceFinish {
            session_id: read_face.session_id.clone(),
            base_revision: read_info.revision,
            layer_id: layer.layer_id,
        },
        ProjectCommand::SetSurfaceFinishEnabled {
            session_id: read_face.session_id.clone(),
            base_revision: read_info.revision,
            layer_id: layer.layer_id,
            enabled: true,
        },
    ] {
        project_error(reader.project(command).await, ProjectErrorCode::ReadOnly);
        assert_eq!(info(&mut reader).await, read_info);
    }
    reader.shutdown().await.unwrap();
    // Even a disabled, structurally canonical target must exist in the source table.
    // Same-path open exercises reuse; a fresh reader exercises source rebuilding.
    let mut corrupt = manifest(&path);
    corrupt.surface_overlays.layers[0].face_id = FaceId::parse("step:999999").unwrap();
    write_manifest(&path, &corrupt);
    failed_open_preserves(&mut client, &path, ProjectErrorCode::InvalidProject).await;
    let mut fresh = spawn().await;
    let open_job = start_open(&mut fresh, &path, true, false, false).await;
    project_job_error(
        &wait_job(&mut fresh, open_job).await,
        ProjectErrorCode::InvalidProject,
    );
    fresh.shutdown().await.unwrap();
    client.shutdown().await.unwrap();
}

fn image_parameters() -> spiling_contracts::surface::ImageReliefParameters {
    spiling_contracts::surface::ImageReliefParameters {
        depth_mm: 0.12,
        u_repeats: 2,
        u_phase_fraction: 0.125,
        z_period_mm: 2.0,
        z_phase_mm: 0.25,
        edge_margin_mm: 1.0,
        vertical_error_mm: 0.02,
    }
}

async fn start_image_import(client: &mut EngineClient, path: &Path) -> String {
    let reference = reference(client).await;
    let before = info(client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::ImportSurfaceImageFinish {
            session_id: reference.session_id.clone(),
            base_revision: before.revision,
            reference,
            scope: spiling_contracts::surface::SurfaceScopeKind::Occurrence,
            source: native(path),
            parameters: image_parameters(),
        })
        .await
        .unwrap()
    else {
        panic!("image import operation");
    };
    operation.name
}

async fn start_image_get(client: &mut EngineClient, hash: &SourceHash) -> String {
    let before = info(client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::GetSurfaceImage {
            session_id: client.hello().session_id.clone(),
            base_revision: before.revision,
            image_hash: hash.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("image retrieval operation");
    };
    operation.name
}

#[tokio::test]
async fn image_finish_atomic_history_and_fresh_read_only_asset_resource() {
    let workspace = Workspace::new();
    let source = workspace.source("box-mm.step");
    let image_path = workspace.path("asymmetric.png");
    let canonical = b"P5\n3 2\n255\n\x00\x20\xff\x80\x01\x40";
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, 3, 2);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&canonical[11..])
            .unwrap();
    }
    std::fs::write(&image_path, encoded).unwrap();
    let checkpoint = workspace.path("image-project");
    let mut client = spawn().await;
    import(&mut client, &source, RigidPoseMm::IDENTITY).await;
    let before = info(&mut client).await;
    let before_scene = scene(&mut client).await;
    let before_native = native_snapshot(&mut client).await;
    let id = start_image_import(&mut client, &image_path).await;
    let completed = wait_job(&mut client, id).await;
    assert_eq!(completed.status, JobStatus::Completed, "{completed:?}");
    assert!(
        completed.outputs.is_empty(),
        "authoring receipt must not transfer scene or pixels"
    );
    let Some(JobResult::SurfaceImageImported {
        info: authored,
        image,
        layer_id,
    }) = completed.result
    else {
        panic!("image authoring receipt");
    };
    assert!(authored.revision > before.revision);
    assert_eq!(authored.surface_overlays.images, vec![image.clone()]);
    assert_eq!(authored.surface_overlays.layers[0].layer_id, layer_id);
    image.validate_content(canonical).unwrap();
    assert_eq!(info(&mut client).await, authored);
    assert_eq!(scene(&mut client).await, before_scene);
    assert_eq!(native_snapshot(&mut client).await, before_native);
    let (undone, _) = history(&mut client, false).await;
    assert!(undone.surface_overlays.images.is_empty() && undone.surface_overlays.layers.is_empty());
    let (redone, _) = history(&mut client, true).await;
    assert_eq!(redone.surface_overlays, authored.surface_overlays);
    // Equal pixels under another selected filename reuse the complete retained
    // first-admission provenance, not merely the hash or dimensions.
    let duplicate = workspace.path("different-name.pgm");
    std::fs::write(&duplicate, canonical).unwrap();
    let id = start_image_import(&mut client, &duplicate).await;
    let duplicate_result = wait_job(&mut client, id).await;
    let Some(JobResult::SurfaceImageImported {
        image: retained, ..
    }) = duplicate_result.result
    else {
        panic!("deduplicated image receipt");
    };
    assert_eq!(retained, image);
    let saved = save(&mut client, Some(&checkpoint)).await;
    client.shutdown().await.unwrap();
    std::fs::remove_file(source).unwrap();
    std::fs::remove_file(image_path).unwrap();
    std::fs::remove_file(duplicate).unwrap();

    let mut reader = spawn().await;
    open(&mut reader, &checkpoint, true, false, false).await;
    let before_read = info(&mut reader).await;
    let reader_scene = scene(&mut reader).await;
    assert!(before_read.read_only);
    assert_eq!(before_read.surface_overlays, saved.surface_overlays);
    let id = start_image_get(&mut reader, &image.image_hash).await;
    let prepared = wait_job(&mut reader, id.clone()).await;
    assert_eq!(prepared.status, JobStatus::Completed, "{prepared:?}");
    let Some(JobResult::SurfaceImagePrepared {
        project_id,
        captured_revision,
        record,
        resource,
    }) = &prepared.result
    else {
        panic!("image retrieval receipt");
    };
    assert_eq!(project_id, &before_read.project_id);
    assert_eq!(*captured_revision, before_read.revision);
    assert_eq!(record, &image);
    assert_eq!(prepared.outputs, vec![resource.clone()]);
    assert_eq!(
        resource.name,
        format!("artifacts/{}", image.image_hash.as_str())
    );
    assert_eq!(resource.media_type, "image/x-portable-graymap");
    assert_eq!(resource.size_bytes, canonical.len().to_string());
    assert_eq!(
        reader.fetch_surface_image(record, resource).await.unwrap(),
        canonical
    );
    assert_eq!(
        info(&mut reader).await,
        before_read,
        "read-only asset publication must not mutate Core/history"
    );
    assert_eq!(scene(&mut reader).await, reader_scene);
    reader.cancel_operation(&id).await.unwrap();
    assert_eq!(reader.native_operation(&id).await.unwrap(), prepared);
    let face = reference(&mut reader).await;
    project_rejection(
        &mut reader,
        ProjectCommand::ImportSurfaceImageFinish {
            session_id: face.session_id.clone(),
            base_revision: before_read.revision,
            reference: face,
            scope: spiling_contracts::surface::SurfaceScopeKind::Definition,
            source: native(&workspace.path("deleted-source.pgm")),
            parameters: image_parameters(),
        },
        ProjectErrorCode::ReadOnly,
    )
    .await;
    assert_eq!(info(&mut reader).await, before_read);
    reader.shutdown().await.unwrap();

    // Stored canonical bytes, including disabled/history-independent image
    // assets, are validated on fresh open before replacing the active state.
    support::corrupt_object(&checkpoint, &image.image_hash);
    let mut fresh = spawn().await;
    let unchanged = info(&mut fresh).await;
    let id = start_open(&mut fresh, &checkpoint, true, false, false).await;
    let rejected = wait_job(&mut fresh, id).await;
    assert_eq!(rejected.status, JobStatus::Failed);
    assert!(rejected.result.is_none() && rejected.outputs.is_empty());
    assert!(matches!(rejected.error, Some(JobError::Project { .. })));
    assert_eq!(info(&mut fresh).await, unchanged);
    fresh.shutdown().await.unwrap();
}

#[tokio::test]
async fn image_import_errors_queued_cancel_and_stale_preserve_committed_state() {
    use spiling_contracts::rpc::{DiagnosticState, RunDiagnosticRequest};
    use spiling_contracts::surface::SurfaceScopeKind;
    let workspace = Workspace::new();
    let mut client = spawn().await;
    import(
        &mut client,
        &workspace.source("box-mm.step"),
        RigidPoseMm::IDENTITY,
    )
    .await;
    let valid = workspace.path("valid.pgm");
    std::fs::write(&valid, b"P5\n2 2\n255\n\x00\xff\x40\x80").unwrap();
    let before = info(&mut client).await;
    let original_scene = scene(&mut client).await;
    let face = reference(&mut client).await;
    for (name, bytes, code) in [
        (
            "malformed.pgm",
            b"P5\n2 2\n255\n\xff".to_vec(),
            ProjectErrorCode::InvalidProject,
        ),
        (
            "oversized.png",
            vec![0; 1024 * 1024 + 1],
            ProjectErrorCode::ResourceLimit,
        ),
    ] {
        let path = workspace.path(name);
        std::fs::write(&path, bytes).unwrap();
        let id = start_image_import(&mut client, &path).await;
        project_job_error(&wait_job(&mut client, id).await, code);
        assert_eq!(info(&mut client).await, before);
        assert_eq!(scene(&mut client).await, original_scene);
    }
    for path in [workspace.path("missing.png"), workspace.0.clone()] {
        let id = start_image_import(&mut client, &path).await;
        let rejected = wait_job(&mut client, id).await;
        assert_eq!(rejected.status, JobStatus::Failed);
        assert!(matches!(rejected.error, Some(JobError::Project { .. })));
        assert!(rejected.result.is_none() && rejected.outputs.is_empty());
        assert_eq!(info(&mut client).await, before);
    }
    let mut wrong = face.clone();
    wrong.face_id = FaceId::parse("step:999999").unwrap();
    project_rejection(
        &mut client,
        ProjectCommand::ImportSurfaceImageFinish {
            session_id: face.session_id.clone(),
            base_revision: before.revision,
            reference: wrong,
            scope: SurfaceScopeKind::Definition,
            source: native(&valid),
            parameters: image_parameters(),
        },
        ProjectErrorCode::InvalidProject,
    )
    .await;
    assert_eq!(info(&mut client).await, before);
    let rpc = client.rpc();
    let blocker = rpc
        .run_diagnostic(RunDiagnosticRequest {
            parent: "diagnostics/image-boundary".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 1000,
            chunk_bytes: 64,
            input_revision: "hold-native-permit".into(),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let operation = rpc.get_operation(&blocker.name).await.unwrap();
            if spiling_contracts::metadata(&operation).unwrap().state
                == DiagnosticState::Running as i32
            {
                break;
            }
            assert!(!operation.done);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let id = start_image_import(&mut client, &valid).await;
    client.cancel_operation(&id).await.unwrap();
    let cancelled = wait_job(&mut client, id).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert!(cancelled.result.is_none() && cancelled.outputs.is_empty());
    assert_eq!(info(&mut client).await, before);
    let id = start_image_import(&mut client, &valid).await;
    let ProjectResponse::Status { info: changed } = client
        .project(ProjectCommand::AddSurfaceFinish {
            session_id: face.session_id.clone(),
            base_revision: before.revision,
            face_ref: face,
            scope: SurfaceScopeKind::Definition,
            finish: spiling_contracts::surface::SurfaceFinish::Smooth,
        })
        .await
        .unwrap()
    else {
        panic!("metadata revision change");
    };
    rpc.cancel_operation(&blocker.name).await.unwrap();
    let stale = wait_job(&mut client, id).await;
    project_job_error(&stale, ProjectErrorCode::StaleRevision);
    assert!(stale.outputs.is_empty());
    assert_eq!(info(&mut client).await, changed);
    assert!(changed.surface_overlays.images.is_empty());
    assert_eq!(scene(&mut client).await, original_scene);
    let id = start_image_import(&mut client, &valid).await;
    let imported = wait_job(&mut client, id).await;
    let Some(JobResult::SurfaceImageImported {
        image,
        info: with_image,
        layer_id,
    }) = imported.result
    else {
        panic!("valid image import after failures");
    };
    let blocker = rpc
        .run_diagnostic(RunDiagnosticRequest {
            parent: "diagnostics/image-read-boundary".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 1000,
            chunk_bytes: 64,
            input_revision: "hold-native-permit".into(),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let operation = rpc.get_operation(&blocker.name).await.unwrap();
            if spiling_contracts::metadata(&operation).unwrap().state
                == DiagnosticState::Running as i32
            {
                break;
            }
            assert!(!operation.done);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let id = start_image_get(&mut client, &image.image_hash).await;
    client.cancel_operation(&id).await.unwrap();
    let cancelled = wait_job(&mut client, id).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert!(cancelled.result.is_none() && cancelled.outputs.is_empty());
    assert_eq!(info(&mut client).await, with_image);
    let id = start_image_get(&mut client, &image.image_hash).await;
    let ProjectResponse::Status { info: disabled } = client
        .project(ProjectCommand::SetSurfaceFinishEnabled {
            session_id: original_scene.session_id.clone(),
            base_revision: with_image.revision,
            layer_id,
            enabled: false,
        })
        .await
        .unwrap()
    else {
        panic!("disable image layer");
    };
    rpc.cancel_operation(&blocker.name).await.unwrap();
    let stale = wait_job(&mut client, id).await;
    project_job_error(&stale, ProjectErrorCode::StaleRevision);
    assert!(stale.outputs.is_empty());
    assert_eq!(info(&mut client).await, disabled);
    assert_eq!(scene(&mut client).await, original_scene);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn appearance_cancelled_report_is_transient_and_stale_comparisons_cannot_publish() {
    use spiling_contracts::appearance::{AppearanceStatus, AppearanceTarget, SearchLimits};
    use spiling_contracts::{metadata, rpc};
    let mut client = spawn().await;
    let session = client.hello().session_id.clone();
    let original_scene = scene(&mut client).await;
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/appearance");
    let initial = info(&mut client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::ImportAppearancePalette {
            session_id: session.clone(),
            base_revision: initial.revision,
            source: native(&fixtures.join("palette.json")),
        })
        .await
        .unwrap()
    else {
        panic!("palette import operation");
    };
    let imported = wait_job(&mut client, operation.name).await;
    assert!(matches!(
        imported.result,
        Some(JobResult::AppearancePaletteImported { .. })
    ));
    let target: AppearanceTarget =
        serde_json::from_slice(&std::fs::read(fixtures.join("target-orange.json")).unwrap())
            .unwrap();
    let revision = info(&mut client).await.revision;
    client
        .project(ProjectCommand::SetAppearanceTarget {
            session_id: session.clone(),
            base_revision: revision,
            target: target.clone(),
            limits: SearchLimits::default(),
        })
        .await
        .unwrap();
    let revision = info(&mut client).await.revision;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::CompareAppearance {
            session_id: session.clone(),
            base_revision: revision,
        })
        .await
        .unwrap()
    else {
        panic!("comparison operation");
    };
    let compared = wait_job(&mut client, operation.name).await;
    let Some(JobResult::AppearanceCompared {
        record, resource, ..
    }) = compared.result
    else {
        panic!("checked comparison result");
    };
    let rpc = client.rpc();
    let report = rpc
        .fetch_appearance_report(&record, &resource)
        .await
        .unwrap();
    let selection = report.alternatives[0].key.clone();
    client
        .project(ProjectCommand::AcceptAppearanceReport {
            session_id: session.clone(),
            base_revision: revision,
            report_hash: record.hash,
            selection: Some(selection),
        })
        .await
        .unwrap();
    let baseline = info(&mut client).await;

    // Exercise actual standard Operations cancellation while the shared service
    // execution lease is held by an independently cancellable diagnostic.
    let blocker = rpc
        .run_diagnostic(rpc::RunDiagnosticRequest {
            parent: "diagnostics/appearance-cancel-control".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 500,
            chunk_bytes: 64,
            input_revision: "lease-control".into(),
        })
        .await
        .unwrap();
    loop {
        let operation = rpc.get_operation(&blocker.name).await.unwrap();
        if metadata(&operation).unwrap().state == rpc::DiagnosticState::Running as i32 {
            break;
        }
        assert!(
            !operation.done,
            "diagnostic did not hold the execution lease"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::CompareAppearance {
            session_id: session.clone(),
            base_revision: baseline.revision,
        })
        .await
        .unwrap()
    else {
        panic!("queued comparison");
    };
    rpc.cancel_operation(&operation.name).await.unwrap();
    rpc.cancel_operation(&blocker.name).await.unwrap();
    let cancelled = wait_job(&mut client, operation.name).await;
    assert_eq!(cancelled.status, JobStatus::Completed, "{cancelled:?}");
    let Some(JobResult::AppearanceCompared {
        record, resource, ..
    }) = cancelled.result
    else {
        panic!("cancelled traversal must deliver its bounded report");
    };
    let report = rpc
        .fetch_appearance_report(&record, &resource)
        .await
        .unwrap();
    assert_eq!(report.status, AppearanceStatus::Cancelled);
    assert!(!record.complete);
    assert!(report.visits.is_empty());
    assert_eq!(info(&mut client).await, baseline);
    project_rejection(
        &mut client,
        ProjectCommand::AcceptAppearanceReport {
            session_id: session.clone(),
            base_revision: baseline.revision,
            report_hash: record.hash,
            selection: None,
        },
        ProjectErrorCode::StaleRevision,
    )
    .await;

    // A queued comparison is bound to its admission revision, not whatever
    // target happens to exist when the shared execution lease becomes free.
    let blocker = rpc
        .run_diagnostic(rpc::RunDiagnosticRequest {
            parent: "diagnostics/appearance-stale-control".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 500,
            chunk_bytes: 64,
            input_revision: "lease-control".into(),
        })
        .await
        .unwrap();
    loop {
        let operation = rpc.get_operation(&blocker.name).await.unwrap();
        if metadata(&operation).unwrap().state == rpc::DiagnosticState::Running as i32 {
            break;
        }
        assert!(
            !operation.done,
            "diagnostic did not hold the execution lease"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::CompareAppearance {
            session_id: session.clone(),
            base_revision: baseline.revision,
        })
        .await
        .unwrap()
    else {
        panic!("queued comparison");
    };
    let mut changed = target;
    changed.delta_e00_tolerance += 1.0;
    client
        .project(ProjectCommand::SetAppearanceTarget {
            session_id: session.clone(),
            base_revision: baseline.revision,
            target: changed,
            limits: SearchLimits::default(),
        })
        .await
        .unwrap();
    let changed = info(&mut client).await;
    rpc.cancel_operation(&blocker.name).await.unwrap();
    let stale = wait_job(&mut client, operation.name).await;
    project_job_error(&stale, ProjectErrorCode::StaleRevision);
    assert!(stale.outputs.is_empty());
    assert_eq!(info(&mut client).await, changed);
    assert_eq!(scene(&mut client).await, original_scene);
    client
        .project(ProjectCommand::Undo {
            session_id: session,
            base_revision: original_scene.revision,
        })
        .await
        .unwrap();
    assert_eq!(
        info(&mut client).await.appearance_study,
        baseline.appearance_study
    );
    assert_eq!(scene(&mut client).await, original_scene);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn optical_cancelled_report_is_transient_and_stale_comparisons_cannot_publish() {
    use spiling_contracts::appearance::{AppearanceStatus, MAX_APPEARANCE_REPORT_BYTES};
    use spiling_contracts::optical::{OpticalAssessment, OpticalRequest, OpticalSelection};
    use spiling_contracts::{metadata, rpc};
    let mut client = spawn().await;
    let session = client.hello().session_id.clone();
    let original_scene = scene(&mut client).await;
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/appearance");
    let initial = info(&mut client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::ImportAppearancePalette {
            session_id: session.clone(),
            base_revision: initial.revision,
            source: native(&fixtures.join("palette.json")),
        })
        .await
        .unwrap()
    else {
        panic!("palette import operation");
    };
    let imported = wait_job(&mut client, operation.name).await;
    assert!(matches!(
        imported.result,
        Some(JobResult::AppearancePaletteImported { .. })
    ));
    let request =
        OpticalRequest::decode(&std::fs::read(fixtures.join("optical-layer-cycle.json")).unwrap())
            .unwrap();
    let revision = info(&mut client).await.revision;
    client
        .project(ProjectCommand::SetOpticalStudy {
            session_id: session.clone(),
            base_revision: revision,
            request: request.clone(),
        })
        .await
        .unwrap();
    let revision = info(&mut client).await.revision;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::CompareOptical {
            session_id: session.clone(),
            base_revision: revision,
        })
        .await
        .unwrap()
    else {
        panic!("optical comparison operation");
    };
    let compared = wait_job(&mut client, operation.name).await;
    assert_eq!(compared.status, JobStatus::Completed, "{compared:?}");
    let Some(JobResult::OpticalCompared {
        project_id,
        captured_revision,
        record,
        resource,
    }) = compared.result
    else {
        panic!("checked optical comparison result");
    };
    assert_eq!(project_id, initial.project_id);
    assert_eq!(captured_revision, revision);
    assert!(record.complete && record.byte_count <= MAX_APPEARANCE_REPORT_BYTES as u64);
    let rpc = client.rpc();
    let report = rpc.fetch_optical_report(&record, &resource).await.unwrap();
    assert!(matches!(
        report.requested,
        OpticalAssessment::Estimate { .. }
    ));
    assert_eq!(report.request.as_ref(), &request);
    client
        .project(ProjectCommand::AcceptOpticalReport {
            session_id: session.clone(),
            base_revision: revision,
            report_hash: record.hash,
            selection: Some(OpticalSelection::Requested),
        })
        .await
        .unwrap();
    let baseline = info(&mut client).await;
    assert_eq!(
        baseline
            .appearance_study
            .optical
            .as_ref()
            .unwrap()
            .selection,
        Some(OpticalSelection::Requested)
    );

    // Initial cancellation must still traverse the worker/ACK report path,
    // even when the operation was queued behind the shared execution lease.
    let blocker = rpc
        .run_diagnostic(rpc::RunDiagnosticRequest {
            parent: "diagnostics/optical-cancel-control".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 500,
            chunk_bytes: 64,
            input_revision: "lease-control".into(),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let operation = rpc.get_operation(&blocker.name).await.unwrap();
            if metadata(&operation).unwrap().state == rpc::DiagnosticState::Running as i32 {
                break;
            }
            assert!(
                !operation.done,
                "diagnostic did not hold the execution lease"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::CompareOptical {
            session_id: session.clone(),
            base_revision: baseline.revision,
        })
        .await
        .unwrap()
    else {
        panic!("queued optical comparison");
    };
    rpc.cancel_operation(&operation.name).await.unwrap();
    rpc.cancel_operation(&blocker.name).await.unwrap();
    let cancelled = wait_job(&mut client, operation.name).await;
    assert_eq!(cancelled.status, JobStatus::Completed, "{cancelled:?}");
    let Some(JobResult::OpticalCompared {
        project_id,
        captured_revision,
        record,
        resource,
    }) = cancelled.result
    else {
        panic!("cancelled optical traversal must deliver its bounded report");
    };
    assert_eq!(project_id, baseline.project_id);
    assert_eq!(captured_revision, baseline.revision);
    assert!(!record.complete && record.byte_count <= MAX_APPEARANCE_REPORT_BYTES as u64);
    assert_eq!(cancelled.outputs.len(), 1);
    let report = rpc.fetch_optical_report(&record, &resource).await.unwrap();
    assert_eq!(report.status, AppearanceStatus::Cancelled);
    assert!(report.visits.is_empty() && report.alternatives.is_empty());
    assert_eq!(report.request.as_ref(), &request);
    assert_eq!(info(&mut client).await, baseline);
    project_rejection(
        &mut client,
        ProjectCommand::AcceptOpticalReport {
            session_id: session.clone(),
            base_revision: baseline.revision,
            report_hash: record.hash,
            selection: Some(OpticalSelection::Requested),
        },
        ProjectErrorCode::StaleRevision,
    )
    .await;

    // Changing the independent optical query while queued cannot rebind the
    // captured comparison to the new request or replace its committed state.
    let blocker = rpc
        .run_diagnostic(rpc::RunDiagnosticRequest {
            parent: "diagnostics/optical-stale-control".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 500,
            chunk_bytes: 64,
            input_revision: "lease-control".into(),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let operation = rpc.get_operation(&blocker.name).await.unwrap();
            if metadata(&operation).unwrap().state == rpc::DiagnosticState::Running as i32 {
                break;
            }
            assert!(
                !operation.done,
                "diagnostic did not hold the execution lease"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::CompareOptical {
            session_id: session.clone(),
            base_revision: baseline.revision,
        })
        .await
        .unwrap()
    else {
        panic!("queued optical comparison");
    };
    let mut changed_request = request;
    changed_request.patch.width_mm += 1.0;
    client
        .project(ProjectCommand::SetOpticalStudy {
            session_id: session.clone(),
            base_revision: baseline.revision,
            request: changed_request.clone(),
        })
        .await
        .unwrap();
    let changed = info(&mut client).await;
    assert_eq!(
        changed
            .appearance_study
            .optical
            .as_ref()
            .unwrap()
            .request
            .as_ref(),
        &changed_request
    );
    assert!(
        changed
            .appearance_study
            .optical
            .as_ref()
            .unwrap()
            .report
            .is_none()
    );
    rpc.cancel_operation(&blocker.name).await.unwrap();
    let stale = wait_job(&mut client, operation.name).await;
    project_job_error(&stale, ProjectErrorCode::StaleRevision);
    assert!(stale.outputs.is_empty());
    assert_eq!(info(&mut client).await, changed);
    assert_eq!(scene(&mut client).await, original_scene);
    client
        .project(ProjectCommand::Undo {
            session_id: session,
            base_revision: original_scene.revision,
        })
        .await
        .unwrap();
    assert_eq!(
        info(&mut client).await.appearance_study,
        baseline.appearance_study
    );
    assert_eq!(scene(&mut client).await, original_scene);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn optical_application_uses_ack_revision_fences_and_no_scene_outputs() {
    use spiling_contracts::{manufacturing::*, metadata, optical::*, rpc};
    use std::sync::Arc;
    let mut client = spawn().await;
    let session = client.hello().session_id.clone();
    import(
        &mut client,
        &fixture("box-mm.step"),
        RigidPoseMm {
            translation_mm: [20.0, 20.0, 0.0],
            ..RigidPoseMm::IDENTITY
        },
    )
    .await;
    let (definitions, occurrences) = records(&mut client).await;
    let mut intent: ManufacturingIntent = serde_json::from_str(include_str!(
        "../../../fixtures/manufacturing/surface-color-box.intent.json"
    ))
    .unwrap();
    let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow else {
        unreachable!()
    };
    job.assignments[0].occurrence_id = occurrences[0].occurrence_id;
    let construction = &mut job.surface_constructions[0];
    construction.occurrence_id = occurrences[0].occurrence_id;
    construction.definition_id = definitions[0].definition_id.clone();
    construction.source_hash = definitions[0].provenance.source_hash.clone();
    let tools = job.tools.clone();
    let current = info(&mut client).await;
    let base = current.revision;
    client
        .manufacturing(ManufacturingCommand::SetIntent {
            layout_id: current.layout_id,
            session_id: session.clone(),
            base_revision: base,
            intent: Arc::new(intent),
        })
        .await
        .unwrap();
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/appearance");
    let base = info(&mut client).await.revision;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::ImportAppearancePalette {
            session_id: session.clone(),
            base_revision: base,
            source: native(&fixtures.join("surface-color.palette.json")),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        wait_job(&mut client, operation.name).await.status,
        JobStatus::Completed
    );
    let mut request =
        OpticalRequest::decode(&std::fs::read(fixtures.join("optical-layer-cycle.json")).unwrap())
            .unwrap();
    request.materials = vec![
        "software-blue/catalog".into(),
        "software-white/catalog".into(),
    ];
    request.recipe = LayerCycle {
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
    };
    let base = info(&mut client).await.revision;
    client
        .project(ProjectCommand::SetOpticalStudy {
            session_id: session.clone(),
            base_revision: base,
            request: request.clone(),
        })
        .await
        .unwrap();
    let base = info(&mut client).await.revision;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::CompareOptical {
            session_id: session.clone(),
            base_revision: base,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let Some(JobResult::OpticalCompared {
        record, resource, ..
    }) = wait_job(&mut client, operation.name).await.result
    else {
        panic!()
    };
    let rpc = client.rpc();
    let report = rpc.fetch_optical_report(&record, &resource).await.unwrap();
    assert_eq!(report.material_evidence_hashes.len(), 2);
    client
        .project(ProjectCommand::AcceptOpticalReport {
            session_id: session.clone(),
            base_revision: base,
            report_hash: record.hash.clone(),
            selection: Some(OpticalSelection::Requested),
        })
        .await
        .unwrap();
    let application = ApplyOpticalConstruction {
        construction_index: 0,
        report_hash: record.hash,
        selection: OpticalSelection::Requested,
        bindings: std::array::from_fn(|i| OpticalMaterialBinding {
            evidence_key: request.materials[i].clone(),
            loaded_material_id: tools[i].material.id.clone(),
        }),
    };
    let original_scene = scene(&mut client).await;
    let baseline = info(&mut client).await;
    // Force both publication fences through the real shared execution lease.
    for cancel in [true, false] {
        let blocker = rpc
            .run_diagnostic(rpc::RunDiagnosticRequest {
                parent: "diagnostics/optical-application-fence".into(),
                request_id: String::new(),
                chunk_count: 4,
                delay_ms: 500,
                chunk_bytes: 64,
                input_revision: "lease-control".into(),
            })
            .await
            .unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                let op = rpc.get_operation(&blocker.name).await.unwrap();
                if metadata(&op).unwrap().state == rpc::DiagnosticState::Running as i32 {
                    break;
                }
                assert!(!op.done);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let base = info(&mut client).await.revision;
        let ProjectResponse::OperationAccepted { operation } = client
            .project(ProjectCommand::ApplyOpticalConstruction {
                session_id: session.clone(),
                base_revision: base,
                application: application.clone(),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        if cancel {
            rpc.cancel_operation(&operation.name).await.unwrap();
        } else {
            client
                .project(ProjectCommand::SetOpticalStudy {
                    session_id: session.clone(),
                    base_revision: base,
                    request: request.clone(),
                })
                .await
                .unwrap();
        }
        let result = wait_job(&mut client, operation.name).await;
        if cancel {
            assert_eq!(result.status, JobStatus::Cancelled);
            assert_eq!(info(&mut client).await, baseline);
        } else {
            project_job_error(&result, ProjectErrorCode::StaleRevision);
        }
        assert!(result.outputs.is_empty());
        assert_eq!(scene(&mut client).await, original_scene);
        if !cancel {
            let base = info(&mut client).await.revision;
            let ProjectResponse::OperationAccepted { operation } = client
                .project(ProjectCommand::CompareOptical {
                    session_id: session.clone(),
                    base_revision: base,
                })
                .await
                .unwrap()
            else {
                panic!()
            };
            assert_eq!(
                wait_job(&mut client, operation.name).await.status,
                JobStatus::Completed
            );
            client
                .project(ProjectCommand::AcceptOpticalReport {
                    session_id: session.clone(),
                    base_revision: base,
                    report_hash: application.report_hash.clone(),
                    selection: Some(OpticalSelection::Requested),
                })
                .await
                .unwrap();
        }
    }
    let base = info(&mut client).await.revision;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::ApplyOpticalConstruction {
            session_id: session.clone(),
            base_revision: base,
            application,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let result = wait_job(&mut client, operation.name).await;
    assert_eq!(result.status, JobStatus::Completed, "{result:?}");
    assert!(result.outputs.is_empty());
    let Some(JobResult::OpticalConstructionApplied {
        info: applied,
        construction_index: 0,
    }) = result.result
    else {
        panic!()
    };
    assert_eq!(applied.revision.0, base.0 + 1);
    assert_eq!(scene(&mut client).await, original_scene);
    client.shutdown().await.unwrap();
}
