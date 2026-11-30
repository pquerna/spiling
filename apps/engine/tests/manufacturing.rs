// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use spiling_contracts::{NativeOperationView, geometry::*, manufacturing::*, project::*};
use spiling_engine_client::{ClientError, EngineClient};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[allow(dead_code)]
mod support;

const ENGINE: &str = env!("CARGO_BIN_EXE_spiling-engine");
struct Workspace(PathBuf);
impl Workspace {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "spiling-manufacturing-{}",
            SessionId::new().as_str()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn source(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/geometry")
                .join(name),
            &path,
        )
        .unwrap();
        path
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
/// Absolute E after each program line, as firmware accumulates it: relative
/// (`M83`) words add their exact E8 delta, absolute (`M82`) words replace it.
fn absolute_e_by_line(program: &str) -> Vec<Option<f64>> {
    let mut relative = false;
    let mut units = 0i64;
    program
        .lines()
        .map(|line| {
            let code = line.split(';').next().unwrap_or("").trim();
            match code {
                "M83" => relative = true,
                "M82" => relative = false,
                "G92 E0" => units = 0,
                _ => {}
            }
            let word = code
                .split_ascii_whitespace()
                .skip(1)
                .find_map(|w| w.strip_prefix('E'))
                .filter(|_| code.starts_with('G'))?;
            let value = (word.parse::<f64>().ok()? * 100_000_000.0).round() as i64;
            units = if relative { units + value } else { value };
            Some(units as f64 / 100_000_000.0)
        })
        .collect()
}

fn native(path: &Path) -> NativePath {
    NativePath::from_os_str(path.as_os_str()).unwrap()
}
fn intent() -> ManufacturingIntent {
    serde_json::from_value(serde_json::json!({
        "hardware": null,
        "material_profile": null,
        "printer": {
            "schema_version":MANUFACTURING_SCHEMA_VERSION,"id":"software-test","revision":"1","name":"Software only",
            "coordinate_frame":"right_handed_millimetres",
            "build_envelope":{"min":[-20.0,-20.0,0.0],"max":[200.0,200.0,100.0]},
            "components":[{"id":"bed","role":"bed","pose":{"translation_mm":[0.0,0.0,0.0],"rotation_xyzw":[0.0,0.0,0.0,1.0]},"shape":{"kind":"box","bounds_mm":{"min":[-20.0,-20.0,-1.0],"max":[200.0,200.0,0.0]}}}],
            "capabilities":{"motion_space":"cartesian_xyz","extruders":1,"output_dialect":"cartesian_absolute_gcode_v1","generated_supports":false,"arc_moves":false},
            "workflow":{"kind":"diagnostic_body_only"},
            "motion_resolution":{"xy_mm":0.0125,"z_mm":0.0025},
            "deposition_limits":{"min_bead_width_mm":0.3,"max_bead_width_mm":0.75,"min_bead_height_mm":0.0025,"max_bead_height_mm":0.3},
            "nozzle_diameter_mm":0.4,"max_print_feed_mm_s":150.0,"max_travel_feed_mm_s":150.0,"max_volumetric_flow_mm3_s":20.0,"bed_exclusions":[]
        },
        "recipe":{"id":"solid","revision":"1","material_id":"nominal","material_revision":"1","filament_diameter_mm":1.75,"layer_height_mm":0.2, "layer_height_policy": "protected_maximum","bead_width_mm":0.4,"perimeter_count":1,"infill_fraction":1.0,"top_skin_thickness_mm":0.2,"bottom_skin_thickness_mm":0.2,"print_speed_mm_s":20.0,"travel_speed_mm_s":80.0,"flow_multiplier":1.0,
            "process":{"first_layer_speed_factor":1.0,"first_layer_flow_factor":1.0,"fan_first_layers":0,"fan_after_first_layers":0,"bridge_speed_factor":1.0,"bridge_flow_factor":1.0,"bridge_fan_pwm":0,"max_bridge_span_mm":5.0,"retraction":{"kind":"disabled"},"minimum_layer_time_s":0.0,"minimum_print_speed_mm_s":10.0,"fan_short_layer_time_s":0.0,"fan_short_layer_pwm":255,"fan_ramp_layers":0,"avoid_crossing_walls":false},
            "supports":{"kind":"disabled"},
            "seam_policy":{"kind":"nearest"},"rectilinear_axis":"alternating_xy","top_skin_axis":"alternating_xy","sparse_infill":{"kind":"fine"},"role_speeds":null,"first_layer_height_mm":null,"skirt":null,"brim":null,"road_tolerances":{"surface_mm":0.01,"structure_mm":0.05,"sparse_mm":0.1,"support_mm":0.2},
            "priority":"balanced","wall_order":"auto","role_accelerations":null,"top_surface":{"monotonic":false,"one_wall_top":false,"ironing":null,"uniform_outer_sheen":false},"scarf_seam":{"kind":"disabled"},"compensation":{"elephant_foot_mm":0.0,"hole_compensation_mm":0.0,"small_hole_max_diameter_mm":12.0,"xy_scale_factor":1.0,"z_scale_factor":1.0},"face_rules":[]}
    })).unwrap()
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
        panic!("scene")
    };
    summary
}
async fn current_layout(client: &EngineClient) -> PrintLayoutId {
    let ProjectResponse::Status { info } = client
        .project(ProjectCommand::Get {
            session_id: client.hello().session_id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("project info")
    };
    info.layout_id
}
async fn status(client: &mut EngineClient) -> (ProjectInfo, Option<ManufacturingArtifactRecord>) {
    let session_id = client.hello().session_id.clone();
    let ManufacturingResponse::Status { info, artifact, .. } = client
        .manufacturing(ManufacturingCommand::Get {
            layout_id: current_layout(client).await,
            session_id,
        })
        .await
        .unwrap()
    else {
        panic!("status")
    };
    (info, artifact)
}
async fn fetch_bundle(
    client: &mut EngineClient,
    record: &ManufacturingArtifactRecord,
) -> Result<ManufacturingBundle, ClientError> {
    let session_id = client.hello().session_id.clone();
    let ManufacturingResponse::Status {
        resource: Some(resource),
        ..
    } = client
        .manufacturing(ManufacturingCommand::Get {
            layout_id: current_layout(client).await,
            session_id,
        })
        .await?
    else {
        panic!("expected immutable manufacturing ByteStream descriptor");
    };
    client.fetch_manufacturing_bundle(record, &resource).await
}
/// The exact emitted program, fetched as its own artifact.
async fn fetch_program(
    client: &EngineClient,
    record: &ManufacturingArtifactRecord,
) -> spiling_engine_client::ChunkSource {
    client.fetch_manufacturing_program(record).await.unwrap()
}
async fn fetch_program_text(client: &EngineClient, record: &ManufacturingArtifactRecord) -> String {
    String::from_utf8(fetch_program(client, record).await.to_vec().unwrap()).unwrap()
}
async fn wait(client: &mut EngineClient, job_id: String) -> NativeOperationView {
    let start = Instant::now();
    loop {
        assert!(start.elapsed() < Duration::from_secs(70), "job deadline");
        let job = client.native_operation(&job_id).await.unwrap();
        if job.status.is_terminal() {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
async fn import(client: &mut EngineClient, source: &Path) {
    let s = scene(client).await;
    let GeometryResponse::OperationAccepted { operation } = client
        .geometry(GeometryCommand::ImportPart {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: s.session_id,
            base_revision: s.revision,
            source: native(source),
            options: spiling_contracts::geometry::ModelImportOptions::default(),
            initial_pose: RigidPoseMm::IDENTITY,
        })
        .await
        .unwrap()
    else {
        panic!("import")
    };
    let job_id = operation.name;
    let job = wait(client, job_id).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
}
async fn set_intent(client: &mut EngineClient, intent: ManufacturingIntent) {
    let (info, _) = status(client).await;
    let session_id = client.hello().session_id.clone();
    assert!(matches!(
        client
            .manufacturing(ManufacturingCommand::SetIntent {
                layout_id: current_layout(client).await,
                session_id,
                base_revision: info.revision,
                intent: intent.into(),
            })
            .await
            .unwrap(),
        ManufacturingResponse::Status { .. }
    ));
}
async fn start_compile(client: &mut EngineClient) -> String {
    let (info, _) = status(client).await;
    let session_id = client.hello().session_id.clone();
    let ManufacturingResponse::OperationAccepted { operation } = client
        .manufacturing(ManufacturingCommand::Compile {
            layout_id: current_layout(client).await,
            session_id,
            base_revision: info.revision,
        })
        .await
        .unwrap()
    else {
        panic!("compile")
    };
    operation.name
}
async fn compile(client: &mut EngineClient) -> ManufacturingArtifactRecord {
    let id = start_compile(client).await;
    let job = wait(client, id).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let Some(JobResult::ManufacturingCompiled { record, .. }) = job.result else {
        panic!("compiled")
    };
    record
}
async fn start_alternative(client: &mut EngineClient, intent: ManufacturingIntent) -> String {
    let ManufacturingResponse::Status {
        info, context_hash, ..
    } = client
        .manufacturing(ManufacturingCommand::Get {
            layout_id: current_layout(client).await,
            session_id: client.hello().session_id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("Current context")
    };
    let ManufacturingResponse::OperationAccepted { operation } = client
        .manufacturing(ManufacturingCommand::EvaluateAlternative {
            layout_id: current_layout(client).await,
            session_id: client.hello().session_id.clone(),
            base_revision: info.revision,
            expected_context_hash: context_hash,
            intent: intent.into(),
        })
        .await
        .unwrap()
    else {
        panic!("alternative accepted")
    };
    operation.name
}

// The in-process fresh verification below needs more than a default test
// thread's stack in debug builds.
#[test]
fn alternatives_preserve_current_replay_and_survive_named_option_reopen() {
    std::thread::Builder::new()
        .name("alternatives-reopen".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(Box::pin(alternatives_check()));
        })
        .unwrap()
        .join()
        .unwrap();
}
async fn alternatives_check() {
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let project = work.0.join("alternatives.spil");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    set_intent(&mut client, intent()).await;
    let baseline_record = compile(&mut client).await;
    let baseline_bundle = fetch_bundle(&mut client, &baseline_record).await.unwrap();
    save(&mut client, &project).await;
    let baseline = status(&mut client).await;
    let baseline_scene = scene(&mut client).await;
    let mut candidate = intent();
    candidate.recipe.seam_policy = SeamPolicy::Distributed;
    let name = start_alternative(&mut client, candidate.clone()).await;
    let job = wait(&mut client, name).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let Some(JobResult::ManufacturingAlternativeEvaluated { evaluation }) = job.result else {
        panic!("alternative receipt")
    };
    assert_eq!(*evaluation.intent, candidate);
    assert_eq!(evaluation.captured_revision, baseline.0.revision);
    assert!(evaluation.changed_inputs_complete);
    assert!(
        evaluation
            .changed_inputs
            .iter()
            .any(|change| change.path == "recipe/seam_policy/kind")
    );
    assert_eq!(status(&mut client).await, baseline);
    assert_eq!(scene(&mut client).await, baseline_scene);
    let candidate_bundle = client
        .fetch_manufacturing_bundle(&evaluation.record, &evaluation.resource)
        .await
        .unwrap();
    let replay = client
        .fetch_replay_display(&evaluation.record, &evaluation.replay_display)
        .await
        .unwrap();
    assert!(!replay.is_empty());
    assert_ne!(candidate_bundle.program, baseline_bundle.program);
    assert_eq!(candidate_bundle.provenance.intent, candidate);
    let candidate_result = spiling_manufacturing::ManufacturingResult::new(
        candidate_bundle.clone(),
        fetch_program(&client, &evaluation.record).await,
    )
    .unwrap();
    let fresh = spiling_manufacturing::inspect_bundle(
        &candidate_result,
        &evaluation.record.hash,
        VerificationOutput::ReportOnly,
        &std::sync::atomic::AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(fresh.report, evaluation.report);
    assert_eq!(
        fetch_bundle(&mut client, &baseline_record).await.unwrap(),
        baseline_bundle
    );
    let mut refused = candidate.clone();
    refused.printer.build_envelope.max = [1.0, 1.0, 1.0];
    let name = start_alternative(&mut client, refused).await;
    let failed = wait(&mut client, name).await;
    assert_eq!(failed.status, JobStatus::Failed, "{failed:?}");
    assert!(failed.result.is_none() && failed.outputs.is_empty());
    assert_eq!(status(&mut client).await, baseline);
    let option = ManufacturingOption::new(
        "Distributed".into(),
        evaluation.context_hash.clone(),
        evaluation.intent.clone(),
    )
    .unwrap();
    let id = option.id.clone();
    let session_id = client.hello().session_id.clone();
    let ProjectResponse::Status { info: retained } = client
        .project(ProjectCommand::RetainManufacturingOption {
            layout_id: current_layout(&client).await,
            session_id: session_id.clone(),
            base_revision: baseline.0.revision,
            option: option.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("retained")
    };
    assert_eq!(status(&mut client).await.1, Some(baseline_record.clone()));
    assert_eq!(retained.manufacturing_options, vec![option.info()]);
    let ProjectResponse::Status { info: removed } = client
        .project(ProjectCommand::RemoveManufacturingOption {
            layout_id: current_layout(&client).await,
            session_id: session_id.clone(),
            base_revision: retained.revision,
            id: id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("removed")
    };
    assert!(removed.manufacturing_options.is_empty());
    assert_eq!(status(&mut client).await.1, Some(baseline_record.clone()));
    let base_revision = scene(&mut client).await.revision;
    client
        .project(ProjectCommand::Undo {
            session_id: session_id.clone(),
            base_revision,
        })
        .await
        .unwrap();
    let retained = status(&mut client).await.0;
    assert_eq!(retained.manufacturing_options, vec![option.info()]);
    let ProjectResponse::Status { info: adopted } = client
        .project(ProjectCommand::ApplyManufacturingOption {
            layout_id: current_layout(&client).await,
            session_id: session_id.clone(),
            base_revision: retained.revision,
            id: id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("adopted")
    };
    assert!(status(&mut client).await.1.is_none());
    let base_revision = scene(&mut client).await.revision;
    client
        .project(ProjectCommand::Undo {
            session_id: session_id.clone(),
            base_revision,
        })
        .await
        .unwrap();
    assert_eq!(status(&mut client).await.1, Some(baseline_record));
    assert!(status(&mut client).await.0.revision > adopted.revision);
    let current = status(&mut client).await.0;
    let captured_scene = scene(&mut client).await;
    client
        .geometry(GeometryCommand::SetInstancePose {
            session_id: session_id.clone(),
            base_revision: captured_scene.revision,
            project_revision: current.revision,
            occurrence_id: OccurrenceId::new(1).unwrap(),
            pose: RigidPoseMm {
                translation_mm: [1.0, 0.0, 0.0],
                ..RigidPoseMm::IDENTITY
            },
        })
        .await
        .unwrap();
    let changed_context = status(&mut client).await;
    let ManufacturingResponse::OperationAccepted { operation } = client
        .manufacturing(ManufacturingCommand::EvaluateAlternative {
            layout_id: current_layout(&client).await,
            session_id: session_id.clone(),
            base_revision: changed_context.0.revision,
            expected_context_hash: option.context_hash.clone(),
            intent: option.intent.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("alternative operation")
    };
    let refused = wait(&mut client, operation.name).await;
    assert_eq!(refused.status, JobStatus::Failed);
    assert!(
        matches!(refused.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::StaleRevision)
    );
    assert!(refused.result.is_none() && refused.outputs.is_empty());
    let adoption = client
        .project(ProjectCommand::ApplyManufacturingOption {
            layout_id: current_layout(&client).await,
            session_id: session_id.clone(),
            base_revision: changed_context.0.revision,
            id: id.clone(),
        })
        .await;
    assert!(
        matches!(&adoption, Err(ClientError::Project(error)) if error.message.contains("different source or manufacturing context")),
        "{adoption:?}"
    );
    assert_eq!(status(&mut client).await, changed_context);
    let base_revision = scene(&mut client).await.revision;
    client
        .project(ProjectCommand::Undo {
            session_id: session_id.clone(),
            base_revision,
        })
        .await
        .unwrap();
    let saved_revision = scene(&mut client).await.revision;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::Save {
            session_id,
            base_revision: saved_revision,
            target: None,
            copy_only: false,
        })
        .await
        .unwrap()
    else {
        panic!("save")
    };
    assert_eq!(
        wait(&mut client, operation.name).await.status,
        JobStatus::Completed
    );
    client.shutdown().await.unwrap();
    std::fs::remove_file(&source).unwrap();
    let mut reader = spawn().await;
    assert_eq!(
        open(&mut reader, &project, true).await.status,
        JobStatus::Completed
    );
    let state = status(&mut reader).await;
    assert_eq!(state.0.manufacturing_options, vec![option.info()]);
    let ProjectResponse::ManufacturingOption { option: fetched } = reader
        .project(ProjectCommand::GetManufacturingOption {
            layout_id: current_layout(&reader).await,
            session_id: reader.hello().session_id.clone(),
            base_revision: state.0.revision,
            id,
        })
        .await
        .unwrap()
    else {
        panic!("option getter")
    };
    assert_eq!(fetched, option);
    let name = start_alternative(&mut reader, candidate).await;
    assert_eq!(wait(&mut reader, name).await.status, JobStatus::Completed);
    assert_eq!(status(&mut reader).await, state);
    reader.shutdown().await.unwrap();
}

#[tokio::test]
async fn alternatives_cancel_and_reject_stale_revision_or_context_without_publication() {
    use spiling_contracts::rpc::{DiagnosticState, RunDiagnosticRequest};
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    set_intent(&mut client, intent()).await;
    compile(&mut client).await;
    let before = status(&mut client).await;
    let ManufacturingResponse::OperationAccepted { operation } = client
        .manufacturing(ManufacturingCommand::EvaluateAlternative {
            layout_id: current_layout(&client).await,
            session_id: client.hello().session_id.clone(),
            base_revision: before.0.revision,
            expected_context_hash: SourceHash::from_bytes(b"wrong captured source context"),
            intent: intent().into(),
        })
        .await
        .unwrap()
    else {
        panic!("alternative operation")
    };
    let refused = wait(&mut client, operation.name).await;
    assert_eq!(refused.status, JobStatus::Failed);
    assert!(
        matches!(refused.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::StaleRevision)
    );
    assert!(refused.result.is_none() && refused.outputs.is_empty());
    assert_eq!(status(&mut client).await, before);
    let rpc = client.rpc();
    let blocker = rpc
        .run_diagnostic(RunDiagnosticRequest {
            parent: "diagnostics/alternative-boundary".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 1000,
            chunk_bytes: 64,
            input_revision: "hold-native-permit".into(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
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
    let name = start_alternative(&mut client, intent()).await;
    client.cancel_operation(&name).await.unwrap();
    let cancelled = wait(&mut client, name).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert!(cancelled.result.is_none() && cancelled.outputs.is_empty());
    assert_eq!(status(&mut client).await, before);
    let name = start_alternative(&mut client, intent()).await;
    let mut edited = intent();
    edited.recipe.revision = "edited".into();
    set_intent(&mut client, edited).await;
    let changed = status(&mut client).await;
    rpc.cancel_operation(&blocker.name).await.unwrap();
    let stale = wait(&mut client, name).await;
    assert_eq!(stale.status, JobStatus::Failed);
    assert!(
        matches!(stale.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::StaleRevision)
    );
    assert!(stale.result.is_none() && stale.outputs.is_empty());
    assert_eq!(status(&mut client).await, changed);
    client.shutdown().await.unwrap();
}
async fn inspect(client: &mut EngineClient) -> (ManufacturingArtifactRecord, VerificationReport) {
    let (info, _) = status(client).await;
    let session_id = client.hello().session_id.clone();
    let ManufacturingResponse::OperationAccepted { operation } = client
        .manufacturing(ManufacturingCommand::Inspect {
            layout_id: current_layout(client).await,
            session_id,
            base_revision: info.revision,
            output: VerificationOutput::ReportOnly,
        })
        .await
        .unwrap()
    else {
        panic!("inspect")
    };
    let job_id = operation.name;
    let job = wait(client, job_id).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let Some(JobResult::ManufacturingVerified { record, report, .. }) = job.result else {
        panic!("verified")
    };
    assert!(report.verified);
    (record, report)
}
async fn save(client: &mut EngineClient, path: &Path) {
    let s = scene(client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::Save {
            session_id: s.session_id,
            base_revision: s.revision,
            target: Some(native(path)),
            copy_only: false,
        })
        .await
        .unwrap()
    else {
        panic!("save")
    };
    let job_id = operation.name;
    let job = wait(client, job_id).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
}
async fn open(client: &mut EngineClient, path: &Path, read_only: bool) -> NativeOperationView {
    let s = scene(client).await;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::Open {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: s.session_id,
            base_revision: s.revision,
            path: native(path),
            read_only,
            recover_previous: false,
            discard_changes: true,
        })
        .await
        .unwrap()
    else {
        panic!("open")
    };
    let job_id = operation.name;
    wait(client, job_id).await
}
fn typed<T: std::fmt::Debug>(result: Result<T, ClientError>, code: ManufacturingErrorCode) {
    assert!(
        matches!(&result, Err(ClientError::Manufacturing(error)) if error.code == code),
        "{result:?}"
    );
}
async fn history(client: &mut EngineClient, undo: bool) {
    let s = scene(client).await;
    let command = if undo {
        ProjectCommand::Undo {
            session_id: s.session_id,
            base_revision: s.revision,
        }
    } else {
        ProjectCommand::Redo {
            session_id: s.session_id,
            base_revision: s.revision,
        }
    };
    assert!(matches!(
        client.project(command).await.unwrap(),
        ProjectResponse::Status { .. }
    ));
}

async fn preflight(client: &mut EngineClient) -> NativeOperationView {
    let (info, _) = status(client).await;
    let session_id = client.hello().session_id.clone();
    let ManufacturingResponse::OperationAccepted { operation } = client
        .manufacturing(ManufacturingCommand::Preflight {
            layout_id: current_layout(client).await,
            session_id,
            base_revision: info.revision,
        })
        .await
        .unwrap()
    else {
        panic!("preflight must be a durable native operation")
    };
    wait(client, operation.name).await
}

fn actual_closed_wall_starts(bytes: &[u8]) -> Vec<(u32, u32, [f64; 3])> {
    let mut strokes: Vec<(u32, u32, Vec<[f64; 3]>)> = Vec::new();
    let mut previous = None;
    let mut active = false;
    for event in bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
    {
        let rec = ReplayRecord::decode(event);
        let position = rec.position_mm();
        let layer = rec.layer;
        let tool = u32::from(rec.tool);
        let wall = matches!(rec.kind, 1 | 8) && rec.has_association() && rec.owner == u32::MAX - 2;
        if wall {
            if !active
                || strokes
                    .last()
                    .is_none_or(|stroke| (stroke.0, stroke.1) != (layer, tool))
            {
                strokes.push((layer, tool, vec![previous.expect("wall entry travel")]));
            }
            strokes.last_mut().unwrap().2.push(position);
        }
        active = wall;
        previous = Some(position);
    }
    strokes
        .into_iter()
        .filter(|(_, _, points)| points.len() >= 4 && points.first() == points.last())
        .map(|(layer, tool, points)| (layer, tool, points[0]))
        .collect()
}

fn deposition_edge_inventory(plan: &NormalizedPrintPlan) -> Vec<String> {
    let mut edges = Vec::new();
    for layer in &plan.layers {
        for path in &layer.paths {
            for edge in path.checked_edges().unwrap() {
                let mut points = [edge.points_mm[0], edge.points_mm[1]];
                points.sort_by(|left, right| left.partial_cmp(right).unwrap());
                edges.push(
                    serde_json::to_string(&(
                        layer.index,
                        path.kind,
                        &path.owner,
                        &path.material_domain,
                        edge.width_mm,
                        path.physical_z_mm,
                        points,
                    ))
                    .unwrap(),
                );
            }
        }
    }
    edges.sort();
    edges
}

async fn seam_motion(
    client: &mut EngineClient,
    record: &ManufacturingArtifactRecord,
) -> (
    Vec<u8>,
    VerificationReport,
    ManufacturingInspectionProvenance,
) {
    let before = status(client).await;
    let ManufacturingResponse::OperationAccepted { operation } = client
        .manufacturing(ManufacturingCommand::Inspect {
            layout_id: current_layout(client).await,
            session_id: client.hello().session_id.clone(),
            base_revision: before.0.revision,
            output: VerificationOutput::ReportAndMotion,
        })
        .await
        .unwrap()
    else {
        panic!("seam actual-program inspection")
    };
    let completed = wait(client, operation.name).await;
    assert_eq!(completed.status, JobStatus::Completed, "{completed:?}");
    let Some(JobResult::ManufacturingVerified {
        record: verified,
        report,
        provenance,
        replay_display: Some(display),
        ..
    }) = completed.result
    else {
        panic!("fresh seam report and motion")
    };
    assert_eq!(&verified, record);
    assert!(report.verified);
    assert_eq!(provenance.input_hash, record.input_hash);
    let bytes = client.fetch_replay_display(record, &display).await.unwrap();
    assert_eq!(status(client).await, before);
    (bytes, report, provenance)
}

#[tokio::test]
async fn distributed_seams_change_actual_closed_wall_starts_and_survive_fresh_replay() {
    use spiling_engine_client::export::OutputDirectory;

    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let project = work.0.join("distributed.spil");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    let captured = scene(&mut client).await;
    let GeometryResponse::ScenePage { occurrences, .. } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: captured.session_id.clone(),
            revision: captured.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("seam source occurrence")
    };
    let mut nearest: ManufacturingIntent = serde_json::from_slice(
        &std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/manufacturing/complete-sparse.intent.json"),
        )
        .unwrap(),
    )
    .unwrap();
    nearest.recipe.perimeter_count = 1;
    assert_eq!(nearest.recipe.seam_policy, SeamPolicy::Nearest);
    set_intent(&mut client, nearest.clone()).await;
    let revision = status(&mut client).await.0.revision;
    client
        .place_on_bed(
            &captured,
            revision,
            Some(occurrences[0].occurrence_id),
            true,
        )
        .await
        .unwrap();
    let unchanged_scene = scene(&mut client).await;
    let baseline_record = compile(&mut client).await;
    let baseline = fetch_bundle(&mut client, &baseline_record).await.unwrap();
    let (baseline_motion, baseline_report, _) = seam_motion(&mut client, &baseline_record).await;
    let baseline_starts = actual_closed_wall_starts(&baseline_motion);

    let mut distributed = nearest;
    distributed.recipe.seam_policy = SeamPolicy::Distributed;
    set_intent(&mut client, distributed.clone()).await;
    assert!(status(&mut client).await.1.is_none());
    history(&mut client, true).await;
    assert_eq!(status(&mut client).await.1, Some(baseline_record));
    history(&mut client, false).await;
    assert!(status(&mut client).await.1.is_none());
    assert_eq!(scene(&mut client).await, unchanged_scene);
    let record = compile(&mut client).await;
    let bundle = fetch_bundle(&mut client, &record).await.unwrap();
    assert_eq!(bundle.provenance.intent, distributed);
    assert_eq!(
        bundle.provenance.definitions,
        baseline.provenance.definitions
    );
    assert_ne!(record.input_hash, baseline.provenance.input_hash);
    assert_eq!(
        deposition_edge_inventory(&bundle.plan),
        deposition_edge_inventory(&baseline.plan)
    );
    let (motion, report, provenance) = seam_motion(&mut client, &record).await;
    let starts = actual_closed_wall_starts(&motion);
    assert!(starts.len() > 8);
    for (captured_bundle, observed) in [(&baseline, &baseline_starts), (&bundle, &starts)] {
        let closed_walls = captured_bundle
            .plan
            .layers
            .iter()
            .flat_map(|layer| &layer.paths)
            .filter(|path| {
                path.owner == Some(DepositionOwner::Wall)
                    && path.points_mm.first() == path.points_mm.last()
            })
            .count();
        assert_eq!(observed.len(), closed_walls);
        assert_eq!(observed.len(), captured_bundle.plan.layers.len());
    }
    // A Distributed wall faces compass entry (7 * layer + loop identity)
    // mod 16 on every layer, so its starts turn across layers and leave the
    // Nearest seams; no seam history is carried.
    assert!(
        starts
            .iter()
            .zip(&baseline_starts)
            .filter(|(distributed, nearest)| distributed != nearest)
            .count()
            > 1,
        "distributed seams must turn across layers"
    );
    assert!(
        starts
            .windows(2)
            .any(|pair| pair[0].2[..2] != pair[1].2[..2]),
        "distributed seams must not repeat one start"
    );
    assert!((report.deposited_volume_mm3 - baseline_report.deposited_volume_mm3).abs() < 0.001);
    assert_eq!(
        report.deposition_segments,
        baseline_report.deposition_segments
    );
    assert_eq!(provenance.workflow, distributed.printer.workflow);
    assert!(record.summary.software_only);
    save(&mut client, &project).await;
    let first_session = client.hello().session_id.clone();
    client.shutdown().await.unwrap();
    std::fs::remove_file(source).unwrap();

    let mut reader = spawn().await;
    assert_ne!(reader.hello().session_id, first_session);
    assert_eq!(
        open(&mut reader, &project, true).await.status,
        JobStatus::Completed
    );
    let before = status(&mut reader).await;
    assert!(before.0.read_only && !before.0.dirty && !before.0.can_undo);
    assert_eq!(fetch_bundle(&mut reader, &record).await.unwrap(), bundle);
    let (fresh_motion, fresh_report, fresh_provenance) = seam_motion(&mut reader, &record).await;
    assert_eq!(fresh_motion, motion);
    assert_eq!(fresh_report, report);
    assert_eq!(fresh_provenance, provenance);
    let destination = work.0.join("fresh-export");
    let program = fetch_program(&reader, &record).await;
    let mut output = OutputDirectory::create(&destination).unwrap();
    output
        .write_manufacturing_bundle(&bundle, &program, &fresh_report, &fresh_provenance)
        .unwrap();
    output.commit();
    drop(output);
    assert_eq!(
        std::fs::read(destination.join("program.gcode")).unwrap(),
        program.to_vec().unwrap()
    );
    assert_eq!(
        SourceHash::from_bytes(&std::fs::read(destination.join("program.gcode")).unwrap()),
        bundle.program.hash
    );
    assert_eq!(status(&mut reader).await, before);
    reader.shutdown().await.unwrap();
}

#[tokio::test]
async fn preferred_goal_survives_history_and_source_independent_fresh_replay() {
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let project = work.0.join("goal.spil");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    let unchanged_scene = scene(&mut client).await;
    let mut goal = intent();
    goal.printer.deposition_limits.min_bead_height_mm = 0.1;
    goal.recipe.layer_height_mm = 0.05;
    goal.recipe.layer_height_policy = LayerHeightPolicy::Preferred;
    set_intent(&mut client, goal.clone()).await;
    assert_eq!(scene(&mut client).await, unchanged_scene);
    let record = compile(&mut client).await;
    let (_, fresh) = inspect(&mut client).await;
    assert_eq!(record.summary.layer_height, fresh.layer_height);
    assert_eq!(fresh.layer_height.reason, LayerHeightReason::ProcessMinimum);
    let captured = fetch_bundle(&mut client, &record).await.unwrap();
    assert_eq!(captured.provenance.intent, goal);

    let mut revised = goal.clone();
    revised.recipe.layer_height_mm = 0.15;
    set_intent(&mut client, revised).await;
    assert!(status(&mut client).await.1.is_none());
    history(&mut client, true).await;
    assert_eq!(status(&mut client).await.1, Some(record.clone()));
    history(&mut client, false).await;
    assert!(status(&mut client).await.1.is_none());
    history(&mut client, true).await;
    let before = status(&mut client).await;
    let mut protected = goal;
    protected.recipe.layer_height_policy = LayerHeightPolicy::ProtectedMaximum;
    typed(
        client
            .manufacturing(ManufacturingCommand::SetIntent {
                layout_id: current_layout(&client).await,
                session_id: client.hello().session_id.clone(),
                base_revision: before.0.revision,
                intent: protected.into(),
            })
            .await,
        ManufacturingErrorCode::InvalidSpecification,
    );
    assert_eq!(status(&mut client).await, before);
    save(&mut client, &project).await;
    std::fs::remove_file(source).unwrap();
    client.shutdown().await.unwrap();

    let mut reader = spawn().await;
    assert_eq!(
        open(&mut reader, &project, true).await.status,
        JobStatus::Completed
    );
    let (returned, report) = inspect(&mut reader).await;
    assert_eq!(returned, record);
    assert_eq!(report, fresh);
    assert_eq!(fetch_bundle(&mut reader, &record).await.unwrap(), captured);
    assert!(status(&mut reader).await.0.read_only);
    reader.shutdown().await.unwrap();
}

#[tokio::test]
async fn preflight_is_durable_nonmutating_and_reports_software_eligibility() {
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let store = work.0.join("operations");
    let checkpoint = work.0.join("project");
    let mut client = EngineClient::spawn_in(ENGINE, &store).await.unwrap();
    import(&mut client, &source).await;
    set_intent(&mut client, intent()).await;
    let before = status(&mut client).await;
    let scene_before = scene(&mut client).await;
    let result = preflight(&mut client).await;
    assert_eq!(result.status, JobStatus::Completed, "{result:?}");
    assert!(
        result.outputs.is_empty(),
        "preflight must not publish artifacts"
    );
    let Some(JobResult::ManufacturingPreflight { report }) = result.result else {
        panic!("preflight report missing")
    };
    report.validate().unwrap();
    assert_eq!(report.input_revision, before.0.revision);
    assert!(report.software_only);
    assert_eq!(report.disposition, PreflightDisposition::Admitted);
    assert_eq!(status(&mut client).await, before);
    assert_eq!(scene(&mut client).await, scene_before);
    let retained = client.native_operation(result.name.clone()).await.unwrap();
    assert!(matches!(
        retained.result,
        Some(JobResult::ManufacturingPreflight { .. })
    ));
    assert_eq!(retained.outputs, result.outputs);
    save(&mut client, &checkpoint).await;
    client.shutdown().await.unwrap();
    let mut reader = EngineClient::spawn_in(ENGINE, &store).await.unwrap();
    let historical = reader.native_operation(result.name).await.unwrap();
    assert_eq!(historical.result, retained.result);
    assert!(historical.outputs.is_empty());
    assert_eq!(
        open(&mut reader, &checkpoint, true).await.status,
        JobStatus::Completed
    );
    let read_only_before = status(&mut reader).await;
    assert!(read_only_before.0.read_only);
    let read_only_report = preflight(&mut reader).await;
    assert_eq!(read_only_report.status, JobStatus::Completed);
    assert!(read_only_report.outputs.is_empty());
    assert_eq!(status(&mut reader).await, read_only_before);
    reader.shutdown().await.unwrap();
}

#[tokio::test]
async fn queued_preflight_cancellation_and_revision_staleness_do_not_publish() {
    use spiling_contracts::rpc::{DiagnosticState, RunDiagnosticRequest};
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    set_intent(&mut client, intent()).await;
    let rpc = client.rpc();
    let blocker = rpc
        .run_diagnostic(RunDiagnosticRequest {
            parent: "diagnostics/preflight-boundary".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 1000,
            chunk_bytes: 64,
            input_revision: "hold-native-permit".into(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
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
    let before = status(&mut client).await;
    let command = ManufacturingCommand::Preflight {
        layout_id: current_layout(&client).await,
        session_id: client.hello().session_id.clone(),
        base_revision: before.0.revision,
    };
    let ManufacturingResponse::OperationAccepted { operation } =
        client.manufacturing(command.clone()).await.unwrap()
    else {
        panic!("queued preflight")
    };
    client.cancel_operation(&operation.name).await.unwrap();
    let cancelled = wait(&mut client, operation.name).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert!(cancelled.result.is_none() && cancelled.outputs.is_empty());
    assert_eq!(status(&mut client).await, before);
    let ManufacturingResponse::OperationAccepted { operation } =
        client.manufacturing(command).await.unwrap()
    else {
        panic!("queued preflight")
    };
    let mut changed = intent();
    changed.recipe.revision = "2".into();
    set_intent(&mut client, changed).await;
    let changed_state = status(&mut client).await;
    rpc.cancel_operation(&blocker.name).await.unwrap();
    let stale = wait(&mut client, operation.name).await;
    assert_eq!(stale.status, JobStatus::Failed);
    assert!(
        matches!(stale.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::StaleRevision)
    );
    assert!(stale.result.is_none() && stale.outputs.is_empty());
    assert_eq!(status(&mut client).await, changed_state);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn intent_commit_releases_redo_native_pins_without_advancing_scene_epoch() {
    const IMPORTS: u32 = 4;
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let original = std::fs::read_to_string(&source).unwrap();
    let mut client = spawn().await;
    for index in 0..IMPORTS {
        let name = format!("box-{index}.step");
        let path = work.0.join(&name);
        let bytes = original.replacen("FILE_NAME('box-mm.step'", &format!("FILE_NAME('{name}'"), 1);
        std::fs::write(&path, bytes).unwrap();
        import(&mut client, &path).await;
    }
    let full = scene(&mut client).await;
    assert_eq!(full.definition_count, IMPORTS);
    assert_eq!(full.occurrence_count, IMPORTS);
    for remaining in (0..IMPORTS).rev() {
        let current = scene(&mut client).await;
        let ProjectResponse::SceneChanged { summary, .. } = client
            .project(ProjectCommand::Undo {
                session_id: current.session_id,
                base_revision: current.revision,
            })
            .await
            .unwrap()
        else {
            panic!("undo import must change the scene")
        };
        assert_eq!(summary.definition_count, remaining);
        assert_eq!(summary.occurrence_count, remaining);
    }
    let empty = scene(&mut client).await;
    assert_eq!(empty.definition_count, 0);
    assert_eq!(empty.occurrence_count, 0);
    let (before, _) = status(&mut client).await;
    assert!(before.can_redo);
    set_intent(&mut client, intent()).await;
    let (after, _) = status(&mut client).await;
    assert_eq!(after.project_id, before.project_id);
    assert!(after.revision > before.revision);
    assert!(!after.can_redo);
    assert_eq!(scene(&mut client).await, empty);

    // A new native definition is admitted after the intent edit drops all import redo.
    let name = format!("box-{IMPORTS}.step");
    let path = work.0.join(&name);
    let bytes = original.replacen("FILE_NAME('box-mm.step'", &format!("FILE_NAME('{name}'"), 1);
    let expected_hash = SourceHash::from_bytes(bytes.as_bytes());
    std::fs::write(&path, bytes).unwrap();
    import(&mut client, &path).await;
    let current = scene(&mut client).await;
    assert_eq!(current.definition_count, 1);
    assert_eq!(current.occurrence_count, 1);
    assert!(current.revision > empty.revision);
    let GeometryResponse::ScenePage {
        definitions,
        next_offset,
        ..
    } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: current.session_id.clone(),
            revision: current.revision,
            kind: ScenePageKind::Definitions,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("definitions")
    };
    assert!(next_offset.is_none());
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].provenance.source_hash, expected_hash);
    assert_eq!(definitions[0].provenance.source_name, name);
    let GeometryResponse::ScenePage {
        occurrences,
        next_offset,
        ..
    } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: current.session_id,
            revision: current.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("occurrences")
    };
    assert!(next_offset.is_none());
    assert_eq!(occurrences.len(), 1);
    assert_eq!(
        occurrences[0].occurrence_id,
        OccurrenceId::new(IMPORTS + 1).unwrap()
    );
    assert_eq!(occurrences[0].definition_id, definitions[0].definition_id);
    assert_eq!(occurrences[0].pose, RigidPoseMm::IDENTITY);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn compiled_bundle_survives_source_deletion_and_fresh_read_only_replay() {
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let checkpoint = work.0.join("project");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    let original_scene = scene(&mut client).await;
    set_intent(&mut client, intent()).await;
    assert_eq!(scene(&mut client).await, original_scene);
    let record = compile(&mut client).await;
    assert_eq!(scene(&mut client).await, original_scene);
    let bundle = fetch_bundle(&mut client, &record).await.unwrap();
    let before_invalid = status(&mut client).await;
    let mut invalid_inputs = Vec::new();
    // Zero infill is supported; negative/nonfinite/above-one values are invalid.
    for fraction in [-0.01, f64::NAN, 1.01] {
        let mut invalid = intent();
        invalid.recipe.infill_fraction = fraction;
        invalid_inputs.push(invalid);
    }
    for xy in [
        [0.0, 0.0],
        [2.0, 0.0],
        [f64::NAN, 1.0],
        [1.0, f64::INFINITY],
    ] {
        let mut invalid = intent();
        invalid.recipe.seam_policy = SeamPolicy::PreferredBuildDirection { xy };
        invalid_inputs.push(invalid);
    }
    let mut invalid = intent();
    invalid.recipe.top_skin_thickness_mm = 0.0;
    invalid_inputs.push(invalid);
    let mut invalid = intent();
    invalid.recipe.bottom_skin_thickness_mm = f64::INFINITY;
    invalid_inputs.push(invalid);
    let mut invalid = intent();
    invalid.printer.capabilities.output_dialect = OutputDialect::Marlin2SingleExtruderGcodeV1;
    invalid_inputs.push(invalid);
    for invalid in invalid_inputs {
        typed(
            client
                .manufacturing(ManufacturingCommand::SetIntent {
                    layout_id: current_layout(&client).await,
                    session_id: client.hello().session_id.clone(),
                    base_revision: before_invalid.0.revision,
                    intent: invalid.into(),
                })
                .await,
            ManufacturingErrorCode::InvalidSpecification,
        );
        assert_eq!(status(&mut client).await, before_invalid);
        assert_eq!(scene(&mut client).await, original_scene);
        client.ping().await.unwrap();
    }
    let mut missing = record.clone();
    missing.hash = SourceHash::from_bytes(b"not retained");
    typed(
        fetch_bundle(&mut client, &missing).await,
        ManufacturingErrorCode::CorruptArtifact,
    );
    let mut oversized = record.clone();
    oversized.byte_count = MAX_MANUFACTURING_BUNDLE_BYTES + 1;
    typed(
        fetch_bundle(&mut client, &oversized).await,
        ManufacturingErrorCode::ResourceLimit,
    );
    typed(
        client
            .manufacturing(ManufacturingCommand::Get {
                layout_id: current_layout(&client).await,
                session_id: SessionId::new(),
            })
            .await,
        ManufacturingErrorCode::StaleRevision,
    );
    assert!(bundle.verification.verified && record.summary.software_only);
    assert_eq!(inspect(&mut client).await.0, record);
    save(&mut client, &checkpoint).await;
    let mut changed = intent();
    changed.recipe.revision = "2".into();
    set_intent(&mut client, changed).await;
    assert!(status(&mut client).await.1.is_none());
    assert_eq!(scene(&mut client).await, original_scene);
    history(&mut client, true).await;
    assert_eq!(status(&mut client).await.1, Some(record.clone()));
    history(&mut client, false).await;
    assert!(status(&mut client).await.1.is_none());
    history(&mut client, true).await;
    assert_eq!(scene(&mut client).await, original_scene);
    let s = scene(&mut client).await;
    let GeometryResponse::ScenePage { occurrences, .. } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: s.session_id.clone(),
            revision: s.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("occurrences")
    };
    let project_revision = status(&mut client).await.0.revision;
    client
        .geometry(GeometryCommand::SetInstancePose {
            session_id: s.session_id,
            base_revision: s.revision,
            project_revision,
            occurrence_id: occurrences[0].occurrence_id,
            pose: RigidPoseMm {
                translation_mm: [1.0, 0.0, 0.0],
                ..RigidPoseMm::IDENTITY
            },
        })
        .await
        .unwrap();
    assert!(status(&mut client).await.1.is_none());
    let s = scene(&mut client).await;
    assert!(matches!(
        client
            .project(ProjectCommand::Undo {
                session_id: s.session_id,
                base_revision: s.revision,
            })
            .await
            .unwrap(),
        ProjectResponse::SceneChanged { .. }
    ));
    assert_eq!(status(&mut client).await.1, Some(record.clone()));
    client.shutdown().await.unwrap();
    std::fs::remove_file(source).unwrap();
    let mut reopened = spawn().await;
    let job = open(&mut reopened, &checkpoint, true).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    assert_eq!(inspect(&mut reopened).await.0, record);
    assert_eq!(fetch_bundle(&mut reopened, &record).await.unwrap(), bundle);
    let (info, _) = status(&mut reopened).await;
    let session_id = reopened.hello().session_id.clone();
    let ManufacturingResponse::OperationAccepted { operation } = reopened
        .manufacturing(ManufacturingCommand::Compile {
            layout_id: current_layout(&reopened).await,
            session_id: session_id.clone(),
            base_revision: info.revision,
        })
        .await
        .unwrap()
    else {
        panic!("read-only compile admission")
    };
    let rejected = wait(&mut reopened, operation.name).await;
    assert_eq!(rejected.status, JobStatus::Failed, "{rejected:?}");
    assert!(
        matches!(&rejected.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::ReadOnly)
    );
    assert!(rejected.outputs.is_empty());
    assert_eq!(status(&mut reopened).await, (info.clone(), Some(record)));
    typed(
        reopened
            .manufacturing(ManufacturingCommand::SetIntent {
                layout_id: current_layout(&reopened).await,
                session_id,
                base_revision: info.revision,
                intent: intent().into(),
            })
            .await,
        ManufacturingErrorCode::ReadOnly,
    );
    reopened.ping().await.unwrap();
    reopened.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_holes_cylinders_and_repeated_occurrences_compile_without_display_rebuild() {
    for name in ["cylinder.step", "through-hole.step", "box-mm.step"] {
        let work = Workspace::new();
        let mut client = spawn().await;
        import(&mut client, &work.source(name)).await;
        let s = scene(&mut client).await;
        let GeometryResponse::ScenePage { occurrences, .. } = client
            .geometry(GeometryCommand::GetScenePage {
                session_id: s.session_id.clone(),
                revision: s.revision,
                kind: ScenePageKind::Occurrences,
                offset: 0,
            })
            .await
            .unwrap()
        else {
            panic!("occurrences")
        };
        let result = client
            .geometry(GeometryCommand::AddInstance {
                session_id: s.session_id,
                base_revision: s.revision,
                definition_id: occurrences[0].definition_id.clone(),
                pose: RigidPoseMm {
                    translation_mm: [40.0, 0.0, 0.0],
                    ..RigidPoseMm::IDENTITY
                },
            })
            .await
            .unwrap();
        assert!(matches!(result, GeometryResponse::SceneChanged { .. }));
        let before = scene(&mut client).await;
        set_intent(&mut client, intent()).await;
        let record = compile(&mut client).await;
        let bundle = fetch_bundle(&mut client, &record).await.unwrap();
        assert_eq!(bundle.provenance.occurrences.len(), 2);
        assert_eq!(bundle.provenance.definitions.len(), 1);
        assert_eq!(scene(&mut client).await, before);
        inspect(&mut client).await;
        client.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn stale_cancelled_and_resource_limited_compilation_never_publish() {
    let work = Workspace::new();
    let mut client = spawn().await;
    import(&mut client, &work.source("box-mm.step")).await;
    set_intent(&mut client, intent()).await;
    let diagnostic = client
        .rpc()
        .run_diagnostic(spiling_contracts::rpc::RunDiagnosticRequest {
            parent: "diagnostics/queued-manufacturing-regression".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 1000,
            chunk_bytes: 64,
            input_revision: "occupying-shared-permit".into(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let current = client.rpc().get_operation(&diagnostic.name).await.unwrap();
            if spiling_contracts::metadata(&current).unwrap().state
                == spiling_contracts::rpc::DiagnosticState::Running as i32
            {
                break;
            }
            assert!(!current.done);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let stale = start_compile(&mut client).await;
    let mut changed = intent();
    changed.recipe.revision = "changed-before-native-dispatch".into();
    set_intent(&mut client, changed).await;
    let cancelled = start_compile(&mut client).await;
    client.rpc().cancel_operation(&cancelled).await.unwrap();
    let job = wait(&mut client, cancelled).await;
    assert_eq!(job.status, JobStatus::Cancelled, "{job:?}");
    assert!(
        matches!(&job.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::Cancelled)
    );
    assert!(job.outputs.is_empty());
    let job = wait(&mut client, stale).await;
    assert_eq!(job.status, JobStatus::Failed, "{job:?}");
    assert!(
        matches!(&job.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::StaleRevision),
        "{job:?}"
    );
    assert!(job.outputs.is_empty());
    assert!(status(&mut client).await.1.is_none());
    client.ping().await.unwrap();
    client.shutdown().await.unwrap();

    // Thousands of micrometre layers have no layer cap; an engine whose selected
    // manufacturing allowance cannot hold them refuses, typed, and publishes
    // nothing.
    let store = tempfile::tempdir().unwrap();
    let mut command = tokio::process::Command::new(ENGINE);
    command.env(
        "SPILING_MANUFACTURING_MEMORY_BYTES",
        (1u64 << 20).to_string(),
    );
    let mut client = EngineClient::spawn_command(command, store.path())
        .await
        .unwrap();
    import(&mut client, &work.source("box-mm.step")).await;
    let mut many_layers = intent();
    many_layers.printer.motion_resolution.z_mm = 0.001;
    many_layers.printer.deposition_limits.min_bead_height_mm = 0.001;
    many_layers.recipe.layer_height_mm = 0.002;
    set_intent(&mut client, many_layers).await;
    let id = start_compile(&mut client).await;
    let job = wait(&mut client, id).await;
    assert!(
        matches!(&job.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::ResourceLimit),
        "{job:?}"
    );
    assert!(job.outputs.is_empty());
    assert!(status(&mut client).await.1.is_none());
    client.ping().await.unwrap();
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn reopen_rejects_hash_corruption_and_hashed_program_tampering_without_replacing_session() {
    let work = Workspace::new();
    let checkpoint = work.0.join("project");
    let mut client = spawn().await;
    import(&mut client, &work.source("box-mm.step")).await;
    set_intent(&mut client, intent()).await;
    let record = compile(&mut client).await;
    let mut bundle = fetch_bundle(&mut client, &record).await.unwrap();
    let program_text = fetch_program_text(&client, &record).await;
    save(&mut client, &checkpoint).await;
    client.shutdown().await.unwrap();
    let intact = work.0.join("intact.spil");
    support::copy_project(&checkpoint, &intact);
    let mut reader = spawn().await;
    let before = scene(&mut reader).await;
    // Both the bundle object and the separate program object are hash-checked.
    for corrupted in [&record.hash, &record.program.hash] {
        std::fs::remove_file(&checkpoint).unwrap();
        support::copy_project(&intact, &checkpoint);
        support::corrupt_object(&checkpoint, corrupted);
        let corrupt = open(&mut reader, &checkpoint, true).await;
        assert_eq!(corrupt.status, JobStatus::Failed, "{corrupt:?}");
        assert!(
            matches!(&corrupt.error, Some(JobError::Project { error })
            if error.code == ProjectErrorCode::InvalidProject),
            "{corrupt:?}"
        );
        assert_eq!(scene(&mut reader).await, before);
        reader.ping().await.unwrap();
    }
    std::fs::remove_file(&checkpoint).unwrap();
    support::copy_project(&intact, &checkpoint);
    // Consistently re-hashed tampering passes storage checks; fresh replay refuses it.
    let program = program_text.replacen("G1 ", "G0 ", 1).into_bytes();
    bundle.program = ProgramDescriptor {
        hash: SourceHash::from_bytes(&program),
        byte_count: program.len() as u64,
    };
    let mut bytes = Vec::new();
    spiling_contracts::manufacturing::encode_bundle(&bundle, &mut bytes).unwrap();
    let hash = SourceHash::from_bytes(&bytes);
    let mut manifest = support::manifest(&checkpoint);
    let artifact = manifest.layouts[0].manufacturing_artifact.as_mut().unwrap();
    artifact.hash = hash;
    artifact.byte_count = bytes.len() as u32;
    artifact.program = bundle.program.clone();
    support::write_root(
        &checkpoint,
        &serde_json::to_vec(&manifest).unwrap(),
        &[
            (record.hash.clone(), bytes),
            (record.program.hash.clone(), program),
        ],
    );
    let tampered = open(&mut reader, &checkpoint, true).await;
    assert_eq!(tampered.status, JobStatus::Failed, "{tampered:?}");
    assert!(
        matches!(&tampered.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::VerificationFailed),
        "{tampered:?}"
    );
    assert_eq!(scene(&mut reader).await, before);
    reader.ping().await.unwrap();
    reader.shutdown().await.unwrap();
}

#[tokio::test]
async fn queued_save_rejects_intent_only_revision_change_before_snapshot_or_commit() {
    use spiling_contracts::{
        metadata,
        rpc::{DiagnosticState, RunDiagnosticRequest},
    };
    let work = Workspace::new();
    let mut client = spawn().await;
    import(&mut client, &work.source("box-mm.step")).await;
    set_intent(&mut client, intent()).await;
    let checkpoint = work.0.join("queued-save");
    save(&mut client, &checkpoint).await;
    let heads_before = support::heads(&checkpoint);
    let captured = status(&mut client).await.0;
    let captured_scene = scene(&mut client).await;
    let diagnostic = client
        .rpc()
        .run_diagnostic(RunDiagnosticRequest {
            parent: "diagnostics/queued-save-regression".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 1000,
            chunk_bytes: 64,
            input_revision: "occupying-shared-permit".into(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let current = client.rpc().get_operation(&diagnostic.name).await.unwrap();
            if metadata(&current).unwrap().state == DiagnosticState::Running as i32 {
                break;
            }
            assert!(!current.done);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::Save {
            session_id: captured_scene.session_id.clone(),
            base_revision: captured_scene.revision,
            target: None,
            copy_only: false,
        })
        .await
        .unwrap()
    else {
        panic!("queued save admission")
    };
    assert_eq!(operation.status, JobStatus::Queued);
    assert_eq!(operation.captured_project_revision, captured.revision);
    let mut changed = intent();
    changed.recipe.revision = "intent-only-change-after-save-admission".into();
    set_intent(&mut client, changed.clone()).await;
    let current = status(&mut client).await.0;
    assert!(current.revision > captured.revision);
    assert_eq!(
        scene(&mut client).await,
        captured_scene,
        "intent changes must not advance the scene epoch"
    );
    let result = wait(&mut client, operation.name).await;
    assert_eq!(result.status, JobStatus::Failed, "{result:?}");
    assert_eq!(result.captured_project_revision, captured.revision);
    assert!(result.result.is_none());
    assert!(
        matches!(result.error,Some(JobError::Project {error}) if error.code==ProjectErrorCode::StaleRevision)
    );
    assert_eq!(
        support::heads(&checkpoint),
        heads_before,
        "stale queued save must not commit new roots"
    );
    assert_eq!(
        status(&mut client).await.0,
        current,
        "rejection must not mark the new revision saved"
    );
    let ManufacturingResponse::Status { intent: stored, .. } = client
        .manufacturing(ManufacturingCommand::Get {
            layout_id: current_layout(&client).await,
            session_id: captured_scene.session_id,
        })
        .await
        .unwrap()
    else {
        panic!("intent status")
    };
    assert_eq!(stored.as_deref(), Some(&changed));
    save(&mut client, &checkpoint).await;
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn actual_motion_read_only_publication_cancel_and_corrupt_transfer_boundaries() {
    use spiling_contracts::rpc::{DiagnosticState, RunDiagnosticRequest};
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let checkpoint = work.0.join("motion-project");
    let store = work.0.join("reader-operations");
    let mut writer = spawn().await;
    import(&mut writer, &source).await;
    let mut requested = intent();
    requested.printer.capabilities.output_dialect = OutputDialect::Marlin2SingleExtruderGcodeV1;
    requested.printer.workflow = JobWorkflow::CompleteMarlin {
        job: SingleExtruderJob {
            machine_id: "software-declaration-not-qualified".into(),
            firmware_version: "2.1.2.5".into(),
            homing_contract: HomingCoordinateContract::MarlinNativeCartesian,
            home_position_mm: [0.0, 0.0, 0.0],
            nozzle_temperature_c: 200.0,
            bed_temperature_c: 60.0,
            minimum_extrusion_temperature_c: 170.0,
            maximum_nozzle_temperature_c: 250.0,
            maximum_bed_temperature_c: 100.0,
            prime_start_mm: [-10.0, -10.0, 0.2],
            prime_end_mm: [-5.0, -10.0, 0.2],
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
    requested.recipe.infill_fraction = 0.35;
    requested.recipe.top_skin_thickness_mm = 0.4;
    requested.recipe.bottom_skin_thickness_mm = 0.6;
    set_intent(&mut writer, requested.clone()).await;
    let record = compile(&mut writer).await;
    let bundle = fetch_bundle(&mut writer, &record).await.unwrap();
    assert_eq!(bundle.provenance.intent, requested);
    assert_eq!(bundle.verification.lifecycle_motion_count, 4);
    assert_eq!(bundle.verification.priming_filament_length_mm, 1.0);
    assert!(bundle.plan.layers.iter().any(|layer| {
        layer.region_coverage.intentional_void_area_mm2 > 0.0
            && layer
                .paths
                .iter()
                .any(|path| path.kind == DepositionKind::SparseFill)
    }));
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| { layer.region_coverage.bottom_skin_area_mm2 > 0.0 })
    );
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .any(|layer| { layer.region_coverage.top_skin_area_mm2 > 0.0 })
    );
    let nominal_volume: f64 = bundle
        .plan
        .layers
        .iter()
        .map(|layer| {
            let first_layer_factor = if layer.index == 0 {
                requested.recipe.process.first_layer_flow_factor
            } else {
                1.0
            };
            let volume: f64 = layer
                .paths
                .iter()
                .map(|path| {
                    let height = path.height_mm();
                    let mut factor = requested.recipe.flow_multiplier;
                    factor *= first_layer_factor;
                    if path.kind == DepositionKind::Bridge {
                        factor *= requested.recipe.process.bridge_flow_factor;
                    }
                    path.checked_edges()
                        .unwrap()
                        .map(|edge| {
                            let length = (edge.points_mm[1][0] - edge.points_mm[0][0])
                                .hypot(edge.points_mm[1][1] - edge.points_mm[0][1]);
                            let area = (edge.width_mm - height) * height
                                + std::f64::consts::PI * (height * 0.5).powi(2);
                            length * area * factor
                        })
                        .sum::<f64>()
                })
                .sum();
            assert!((layer.region_coverage.nominal_deposition_volume_mm3 - volume).abs() < 1e-8);
            volume
        })
        .sum();
    assert!(
        (bundle.verification.deposited_volume_mm3 - nominal_volume).abs() < 1e-4 * nominal_volume,
        "emitted volume follows nominal within E lattice rounding"
    );
    assert!(record.summary.software_only);
    save(&mut writer, &checkpoint).await;
    writer.shutdown().await.unwrap();
    std::fs::remove_file(source).unwrap();

    let mut reader = EngineClient::spawn_in(ENGINE, &store).await.unwrap();
    assert_eq!(
        open(&mut reader, &checkpoint, true).await.status,
        JobStatus::Completed
    );
    let before = status(&mut reader).await;
    let original_scene = scene(&mut reader).await;
    let session = reader.hello().session_id.clone();
    let command = ManufacturingCommand::Inspect {
        layout_id: current_layout(&reader).await,
        session_id: session.clone(),
        base_revision: before.0.revision,
        output: VerificationOutput::ReportAndMotion,
    };
    let request_id = uuid::Uuid::new_v4().to_string();
    let rpc = reader.rpc();
    let ManufacturingResponse::OperationAccepted { operation } = rpc
        .manufacturing_with_request_id(command.clone(), &request_id)
        .await
        .unwrap()
    else {
        panic!("motion admission")
    };
    let completed = wait(&mut reader, operation.name.clone()).await;
    assert_eq!(completed.status, JobStatus::Completed, "{completed:?}");
    let Some(JobResult::ManufacturingVerified {
        record: inspected,
        report,
        provenance,
        replay_display: Some(display),
        resource,
        ..
    }) = &completed.result
    else {
        panic!("complete actual-program display")
    };
    assert_eq!(inspected, &record);
    assert!(report.verified);
    assert_eq!(report.lifecycle_motion_count, 4);
    assert_eq!(report.priming_filament_length_mm, 1.0);
    assert_eq!(display.info.lifecycle_count, 4);
    assert_eq!(
        display.info.event_count,
        report.deposition_segments + report.travel_segments + report.lifecycle_motion_count
    );
    assert_eq!(provenance.input_hash, record.input_hash);
    assert_eq!(provenance.input_revision, bundle.provenance.input_revision);
    let program_text = fetch_program_text(&reader, &record).await;
    assert!(completed.outputs.iter().any(|out| out == &display.resource));
    assert!(completed.outputs.iter().any(|out| out == resource));
    let bytes = reader.fetch_replay_display(&record, display).await.unwrap();
    assert_eq!(&bytes[..4], b"SPLR");
    assert_eq!(
        bytes.len(),
        REPLAY_HEADER_BYTES + REPLAY_RECORD_BYTES * display.info.event_count as usize
    );
    assert_eq!(
        bytes[REPLAY_HEADER_BYTES + REPLAY_KIND_OFFSET],
        6,
        "first event is endpoint-only lifecycle travel"
    );
    assert_eq!(
        bytes[REPLAY_HEADER_BYTES + REPLAY_FLAGS_OFFSET],
        0,
        "no invented origin"
    );
    let lifecycle: Vec<_> = bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
        .iter()
        // Bridge/support/process tags also exceed 6; only these two are lifecycle.
        .map(ReplayRecord::decode)
        .filter(|event| matches!(event.kind, 6 | 7))
        .collect();
    assert_eq!(lifecycle.len(), 4);
    assert!(
        lifecycle
            .iter()
            .all(|event| event.layer == REPLAY_LIFECYCLE_LAYER)
    );
    assert_eq!(
        lifecycle[1].kind, 7,
        "priming is separate from object deposition"
    );
    let absolute_e = absolute_e_by_line(&program_text);
    for event in bytes[REPLAY_HEADER_BYTES..]
        .as_chunks::<REPLAY_RECORD_BYTES>()
        .0
    {
        let rec = ReplayRecord::decode(event);
        let pos = rec.position_mm();
        let source_line = rec.line;
        let actual_line = program_text.lines().nth(source_line as usize - 1).unwrap();
        assert!(actual_line.starts_with("G0 ") || actual_line.starts_with("G1 "));
        for (axis, actual_val) in [
            ('X', pos[0]),
            ('Y', pos[1]),
            ('Z', pos[2]),
            ('E', rec.e_mm()),
            ('F', rec.feed_mm_per_min()),
        ] {
            let word = actual_line
                .split_ascii_whitespace()
                .find_map(|word| word.strip_prefix(axis).and_then(|v| v.parse::<f64>().ok()));
            let word = if axis == 'E' {
                word.and(absolute_e[source_line as usize - 1])
            } else {
                word
            };
            if let Some(value) = word {
                assert_eq!(
                    actual_val, value,
                    "display must reflect the emitted bytes at line {source_line}, not plan coordinates"
                );
            }
        }
    }
    assert_eq!(
        status(&mut reader).await,
        before,
        "inspection never mutates Core"
    );
    assert_eq!(scene(&mut reader).await, original_scene);
    let duplicate = rpc
        .manufacturing_with_request_id(command.clone(), &request_id)
        .await
        .unwrap();
    assert!(
        matches!(duplicate, ManufacturingResponse::OperationAccepted { operation } if operation == completed)
    );
    let mut report_only = command.clone();
    let ManufacturingCommand::Inspect { output, .. } = &mut report_only else {
        unreachable!()
    };
    *output = VerificationOutput::ReportOnly;
    assert!(
        matches!(rpc.manufacturing_with_request_id(report_only, &request_id).await,
        Err(ClientError::Rpc(error)) if error.code() == tonic::Code::AlreadyExists)
    );
    reader.cancel_operation(&completed.name).await.unwrap();
    assert_eq!(
        reader.native_operation(&completed.name).await.unwrap(),
        completed,
        "late cancellation cannot turn an ACK-winning result into fake cancellation"
    );

    let blocking = rpc
        .run_diagnostic(RunDiagnosticRequest {
            parent: "diagnostics/motion-cancel-boundary".into(),
            request_id: String::new(),
            chunk_count: 4,
            delay_ms: 1000,
            chunk_bytes: 64,
            input_revision: "hold-native-permit".into(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let op = rpc.get_operation(&blocking.name).await.unwrap();
            if spiling_contracts::metadata(&op).unwrap().state == DiagnosticState::Running as i32 {
                break;
            }
            assert!(!op.done);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let ManufacturingResponse::OperationAccepted { operation: queued } =
        reader.manufacturing(command).await.unwrap()
    else {
        panic!("queued motion")
    };
    reader.cancel_operation(&queued.name).await.unwrap();
    let cancelled = wait(&mut reader, queued.name).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled);
    assert!(cancelled.result.is_none() && cancelled.outputs.is_empty());
    rpc.cancel_operation(&blocking.name).await.unwrap();
    assert_eq!(status(&mut reader).await, before);

    let mut mismatch = display.clone();
    mismatch.info.bundle_hash = SourceHash::from_bytes(b"another bundle");
    typed(
        reader.fetch_replay_display(&record, &mismatch).await,
        ManufacturingErrorCode::CorruptArtifact,
    );
    let mut corrupt = bytes.clone();
    corrupt[REPLAY_HEADER_BYTES + REPLAY_FLAGS_OFFSET] = 0x80;
    let database = rusqlite::Connection::open(store.join("operations.sqlite")).unwrap();
    database
        .execute(
            "UPDATE artifacts SET bytes=? WHERE name=?",
            rusqlite::params![corrupt, display.resource.name],
        )
        .unwrap();
    let error = reader
        .fetch_replay_display(&record, display)
        .await
        .unwrap_err();
    assert!(matches!(&error, ClientError::Manufacturing(error)
        if error.code == ManufacturingErrorCode::CorruptArtifact));
    assert!(
        !error.is_fatal(),
        "fully received corrupt bytes leave the child usable"
    );
    database
        .execute(
            "UPDATE artifacts SET bytes=? WHERE name=?",
            rusqlite::params![bytes, display.resource.name],
        )
        .unwrap();
    reader.ping().await.unwrap();
    reader.shutdown().await.unwrap();
}

#[tokio::test]
async fn surface_metadata_invalidates_active_bundle_without_scene_transfer_and_history_restores_it()
{
    use spiling_contracts::surface::{SurfaceFinish, SurfaceScopeKind};
    let workspace = Workspace::new();
    let mut client = spawn().await;
    import(&mut client, &workspace.source("box-mm.step")).await;
    set_intent(&mut client, intent()).await;
    let original = compile(&mut client).await;
    let before = scene(&mut client).await;
    let GeometryResponse::ScenePage { occurrences, .. } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: before.session_id.clone(),
            revision: before.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("occurrences");
    };
    let occurrence = &occurrences[0];
    let GeometryResponse::FaceIndexPage { faces, .. } = client
        .geometry(GeometryCommand::GetFaceIndexPage {
            session_id: before.session_id.clone(),
            definition_id: occurrence.definition_id.clone(),
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("source faces");
    };
    let (input, _) = status(&mut client).await;
    let ProjectResponse::Status { info: authored } = client
        .project(ProjectCommand::AddSurfaceFinish {
            session_id: before.session_id.clone(),
            base_revision: input.revision,
            face_ref: FaceRef {
                session_id: before.session_id.clone(),
                scene_revision: before.revision,
                occurrence_id: occurrence.occurrence_id,
                definition_id: occurrence.definition_id.clone(),
                face_id: faces[0].face_id.clone(),
            },
            scope: SurfaceScopeKind::Definition,
            finish: SurfaceFinish::Smooth,
        })
        .await
        .unwrap()
    else {
        panic!("metadata status");
    };
    assert!(status(&mut client).await.1.is_none());
    assert_eq!(scene(&mut client).await, before);
    history(&mut client, true).await;
    assert_eq!(status(&mut client).await.1, Some(original.clone()));
    assert_eq!(scene(&mut client).await, before);
    history(&mut client, false).await;
    assert!(status(&mut client).await.1.is_none());
    let recaptured = compile(&mut client).await;
    assert_ne!(recaptured.input_hash, original.input_hash);
    let bundle = fetch_bundle(&mut client, &recaptured).await.unwrap();
    assert_eq!(
        bundle.provenance.surface_overlays,
        authored.surface_overlays
    );
    assert_eq!(scene(&mut client).await, before);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn spatial_image_compilation_captures_self_contained_content_and_fresh_replay() {
    use spiling_contracts::surface::{ImageReliefParameters, SurfaceScopeKind};
    let workspace = Workspace::new();
    let source = workspace.source("box-mm.step");
    let image_path = workspace.0.join("field.pgm");
    let canonical = b"P5\n3 2\n255\n\x00\x40\xff\x80\x20\x00";
    std::fs::write(&image_path, canonical).unwrap();
    let checkpoint = workspace.0.join("image-bundle-project");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    set_intent(&mut client, intent()).await;
    let original = compile(&mut client).await;
    let before_scene = scene(&mut client).await;
    let GeometryResponse::ScenePage { occurrences, .. } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: before_scene.session_id.clone(),
            revision: before_scene.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("occurrences");
    };
    let occurrence = &occurrences[0];
    let GeometryResponse::FaceIndexPage { faces, .. } = client
        .geometry(GeometryCommand::GetFaceIndexPage {
            session_id: before_scene.session_id.clone(),
            definition_id: occurrence.definition_id.clone(),
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("faces");
    };
    let mut target = None;
    for face in faces {
        let reference = FaceRef {
            session_id: before_scene.session_id.clone(),
            scene_revision: before_scene.revision,
            occurrence_id: occurrence.occurrence_id,
            definition_id: occurrence.definition_id.clone(),
            face_id: face.face_id,
        };
        let GeometryResponse::FaceInspection { inspection } = client
            .geometry(GeometryCommand::InspectFace {
                reference: reference.clone(),
            })
            .await
            .unwrap()
        else {
            panic!("face inspection");
        };
        if matches!(inspection.face.geometry.analytic, Some(AnalyticSurfaceDescription::Plane { normal, .. }) if normal[2].abs() < 1e-12)
        {
            target = Some(reference);
            break;
        }
    }
    let before = status(&mut client).await.0;
    let ProjectResponse::OperationAccepted { operation } = client
        .project(ProjectCommand::ImportSurfaceImageFinish {
            session_id: before_scene.session_id.clone(),
            base_revision: before.revision,
            reference: target.expect("native vertical wall"),
            scope: SurfaceScopeKind::Definition,
            source: native(&image_path),
            parameters: ImageReliefParameters {
                depth_mm: 0.04,
                u_repeats: 1,
                u_phase_fraction: 0.125,
                z_period_mm: 2.0,
                z_phase_mm: 0.25,
                edge_margin_mm: 1.0,
                vertical_error_mm: 0.02,
            },
        })
        .await
        .unwrap()
    else {
        panic!("image import");
    };
    let imported = wait(&mut client, operation.name).await;
    assert_eq!(imported.status, JobStatus::Completed, "{imported:?}");
    let Some(JobResult::SurfaceImageImported { image, .. }) = imported.result else {
        panic!("image receipt");
    };
    assert!(
        status(&mut client).await.1.is_none(),
        "atomic image authoring invalidates the old bundle"
    );
    assert_eq!(scene(&mut client).await, before_scene);
    history(&mut client, true).await;
    assert_eq!(status(&mut client).await.1, Some(original.clone()));
    history(&mut client, false).await;
    assert!(status(&mut client).await.1.is_none());
    let compiled = compile(&mut client).await;
    assert_ne!(compiled.input_hash, original.input_hash);
    let bundle = fetch_bundle(&mut client, &compiled).await.unwrap();
    assert_eq!(bundle.provenance.surface_images.len(), 1);
    assert_eq!(
        bundle.provenance.surface_images[0].image_hash,
        image.image_hash
    );
    assert_eq!(
        bundle.provenance.surface_images[0].bytes.as_slice(),
        canonical
    );
    assert_eq!(bundle.provenance.surface_overlays.images, vec![image]);
    assert_eq!(
        bundle.provenance.surface_overlays,
        status(&mut client).await.0.surface_overlays
    );
    assert!(bundle.verification.verified);
    assert_eq!(scene(&mut client).await, before_scene);
    save(&mut client, &checkpoint).await;
    client.shutdown().await.unwrap();
    std::fs::remove_file(source).unwrap();
    std::fs::remove_file(image_path).unwrap();
    let mut reader = spawn().await;
    let opened = open(&mut reader, &checkpoint, true).await;
    assert_eq!(opened.status, JobStatus::Completed, "{opened:?}");
    assert_eq!(inspect(&mut reader).await.0, compiled);
    assert_eq!(fetch_bundle(&mut reader, &compiled).await.unwrap(), bundle);
    reader.shutdown().await.unwrap();
}

async fn edit_process(
    client: &mut EngineClient,
    edit: spiling_contracts::process::ProcessEdit,
) -> ProjectInfo {
    let input = status(client).await.0;
    let ProjectResponse::Status { info } = client
        .project(ProjectCommand::EditProcess {
            session_id: client.hello().session_id.clone(),
            base_revision: input.revision,
            edit,
        })
        .await
        .unwrap()
    else {
        panic!("process edit must return authoritative project status")
    };
    info
}

fn sparse_layer(
    scope: spiling_contracts::surface::SurfaceScope,
    fraction: f64,
) -> spiling_contracts::process::ProcessEdit {
    use spiling_contracts::process::{ProcessAction, ProcessEdit, ProcessSelector, ProcessValue};
    ProcessEdit::AddLayer {
        scope,
        selector: ProcessSelector::WholeOwnedVolume,
        interface: None,
        action: ProcessAction::Replace {
            value: ProcessValue::SparseFraction { fraction },
        },
    }
}

fn effective_process(
    info: &ProjectInfo,
    occurrence_id: OccurrenceId,
) -> &spiling_contracts::process::ResolvedProcessValue {
    &info
        .resolved_process
        .iter()
        .find(|resolved| resolved.occurrence_id == occurrence_id)
        .expect("current occurrence has an authoritative effective process")
        .value
}

#[tokio::test]
async fn rounded_housing_two_zone_separator_survives_native_bed_placement_and_fresh_export() {
    use spiling_contracts::{
        process::{ProcessEdit, ProcessInterfacePermission, ProcessProvenance, ProcessSelector},
        surface::SurfaceScope,
    };
    use spiling_engine_client::export::OutputDirectory;

    let work = Workspace::new();
    std::fs::create_dir(work.0.join("independent-exporters")).unwrap();
    let source = work.source("independent-exporters/occt-rounded-housing-mm.step");
    let checkpoint = work.0.join("housing-project");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    let mut requested = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    requested.recipe.rectilinear_axis = RectilinearAxisPolicy::X;
    set_intent(&mut client, requested.clone()).await;

    let captured = scene(&mut client).await;
    let GeometryResponse::ScenePage { occurrences, .. } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: captured.session_id.clone(),
            revision: captured.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("housing occurrence")
    };
    assert_eq!(occurrences.len(), 1);
    let occurrence = &occurrences[0];
    let revision = status(&mut client).await.0.revision;
    // Operator placement must use native support/contact, not a guessed Z offset.
    let (_, placement) = client
        .place_on_bed(&captured, revision, Some(occurrence.occurrence_id), true)
        .await
        .unwrap();
    assert_eq!(placement.outcome, BedGroupOutcome::Centred);
    let placed_scene = scene(&mut client).await;
    let GeometryResponse::ScenePage {
        occurrences: placed,
        ..
    } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: placed_scene.session_id.clone(),
            revision: placed_scene.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("placed housing occurrence")
    };
    let placed_pose = placed[0].pose;
    let scope = SurfaceScope::Definition {
        definition_id: occurrence.definition_id.clone(),
    };
    let whole = edit_process(
        &mut client,
        ProcessEdit::SetSparseFraction {
            scope: scope.clone(),
            fraction: 0.20,
        },
    )
    .await;
    let whole_provenance = effective_process(&whole, occurrence.occurrence_id)
        .provenance
        .unwrap();
    let bounds = ProcessSelector::SourceBoxMm {
        min: [-1.0, -1.0, -1.0],
        max: [8.0, 19.0, 11.0],
    };
    let authored = edit_process(
        &mut client,
        ProcessEdit::SetBoxSparseFraction {
            scope: scope.clone(),
            min: [-1.0, -1.0, -1.0],
            max: [8.0, 19.0, 11.0],
            fraction: 0.60,
            interface: Some(ProcessInterfacePermission::SeparatorWall),
        },
    )
    .await;
    let (box_layer, box_operation) = authored
        .process_document
        .layers
        .iter()
        .find_map(|layer| {
            layer
                .operations
                .iter()
                .find(|operation| operation.selector == bounds)
                .map(|operation| (layer.layer_id, operation.operation_id))
        })
        .expect("authored source box");
    let box_provenance = ProcessProvenance {
        layer_id: box_layer,
        operation_id: box_operation,
    };
    let eligibility = preflight(&mut client).await;
    assert_eq!(eligibility.status, JobStatus::Completed, "{eligibility:?}");
    let Some(JobResult::ManufacturingPreflight { report }) = eligibility.result else {
        panic!("housing preflight report")
    };
    assert_eq!(report.disposition, PreflightDisposition::Admitted);
    assert!(report.software_only);
    let record = compile(&mut client).await;
    let bundle = fetch_bundle(&mut client, &record).await.unwrap();
    assert!(record.summary.software_only && bundle.verification.verified);
    assert_eq!(bundle.provenance.intent, requested);
    assert_eq!(
        bundle.provenance.process_document,
        authored.process_document
    );
    assert_eq!(bundle.provenance.definitions.len(), 1);
    assert_eq!(bundle.provenance.occurrences.len(), 1);
    assert_eq!(bundle.provenance.occurrences[0].pose, placed_pose);
    assert_eq!(scene(&mut client).await, placed_scene);
    // Finite-selection outcomes describe boxes. The whole-owned base remains
    // independently attributed on the actual light region, not another box.
    assert!(record.summary.process_resolution.iter().any(|resolution| {
        resolution.occurrence_id == occurrence.occurrence_id
            && resolution.definition_id == occurrence.definition_id
            && resolution.provenance == box_provenance
            && resolution.status == ProcessRegionStatus::Applied
    }));
    for (fraction, provenance) in [(0.20, whole_provenance), (0.60, box_provenance)] {
        assert!(bundle.plan.layers.iter().any(|layer| {
            layer.paths.iter().any(|path| {
                let Some(DepositionOwner::Regional { region_index }) = path.owner else {
                    return false;
                };
                let region = &layer.region_coverage.process_regions[usize::from(region_index)];
                region.fraction == fraction
                    && region.area_mm2 > 0.0
                    && region.contributions.iter().any(|contribution| {
                        contribution.occurrence_id == occurrence.occurrence_id
                            && contribution.definition_id == occurrence.definition_id
                            && contribution.provenance == Some(provenance)
                    })
            })
        }));
    }
    let separator_segments: usize = bundle
        .plan
        .layers
        .iter()
        .flat_map(|layer| &layer.paths)
        .filter(|path| path.kind == DepositionKind::SeparatorWall)
        .map(|path| path.points_mm.len() - 1)
        .sum();
    assert!(separator_segments > 0);
    let mut interfaces = 0;
    for layer in &bundle.plan.layers {
        for interface in &layer.region_coverage.process_interfaces {
            interfaces += 1;
            assert_eq!(interface.occurrence_id, occurrence.occurrence_id);
            assert_eq!(interface.definition_id, occurrence.definition_id);
            assert_eq!(interface.provenance, box_provenance);
            assert_eq!(interface.axis, 0);
            assert_eq!(interface.thickness_mm, requested.recipe.bead_width_mm);
            assert!(interface.area_mm2 > 0.0 && !interface.centerlines_mm.is_empty());
            let fractions = interface
                .region_indices
                .map(|index| layer.region_coverage.process_regions[usize::from(index)].fraction);
            assert!(fractions == [0.20, 0.60] || fractions == [0.60, 0.20]);
        }
    }
    assert!(interfaces > 0);

    // A bounds adjustment keeps authoring identity and invalidates the old result;
    // undo restores exactly the successful source-owned authority.
    let adjusted = edit_process(
        &mut client,
        ProcessEdit::SetBoxSparseFraction {
            scope,
            min: [-1.0, -1.0, -1.0],
            max: [7.0, 19.0, 11.0],
            fraction: 0.60,
            interface: Some(ProcessInterfacePermission::SeparatorWall),
        },
    )
    .await;
    let adjusted_layer = adjusted
        .process_document
        .layers
        .iter()
        .find(|layer| layer.layer_id == box_layer)
        .unwrap();
    let adjusted_operation = adjusted_layer
        .operations
        .iter()
        .find(|operation| operation.operation_id == box_operation)
        .unwrap();
    assert_eq!(
        adjusted_operation.selector,
        ProcessSelector::SourceBoxMm {
            min: [-1.0, -1.0, -1.0],
            max: [7.0, 19.0, 11.0],
        }
    );
    assert!(status(&mut client).await.1.is_none());
    assert_eq!(scene(&mut client).await, placed_scene);
    history(&mut client, true).await;
    let restored = status(&mut client).await;
    assert_eq!(restored.0.process_document, authored.process_document);
    assert_eq!(restored.1, Some(record.clone()));

    let mut original_motion = None;
    for phase in ["live", "fresh-read-only"] {
        let before = status(&mut client).await;
        assert_eq!(before.0.read_only, phase == "fresh-read-only");
        assert_eq!(before.0.process_document, authored.process_document);
        assert_eq!(before.1, Some(record.clone()));
        let ManufacturingResponse::OperationAccepted { operation } = client
            .manufacturing(ManufacturingCommand::Inspect {
                layout_id: current_layout(&client).await,
                session_id: client.hello().session_id.clone(),
                base_revision: before.0.revision,
                output: VerificationOutput::ReportAndMotion,
            })
            .await
            .unwrap()
        else {
            panic!("housing actual-program inspection")
        };
        let inspected = wait(&mut client, operation.name).await;
        assert_eq!(inspected.status, JobStatus::Completed, "{inspected:?}");
        let Some(JobResult::ManufacturingVerified {
            record: verified_record,
            report,
            provenance,
            replay_display: Some(display),
            ..
        }) = inspected.result
        else {
            panic!("housing actual-program report and motion")
        };
        assert_eq!(verified_record, record);
        assert!(report.verified);
        assert_eq!(provenance.input_hash, record.input_hash);
        assert_eq!(provenance.process_document, authored.process_document);
        let motion = client
            .fetch_replay_display(&record, &display)
            .await
            .unwrap();
        let program = fetch_program(&client, &record).await;
        let program_text = String::from_utf8(program.to_vec().unwrap()).unwrap();
        let mut program_lines = program_text.lines();
        let absolute_e = absolute_e_by_line(&program_text);
        let mut previous_line = 0;
        let mut actual_separators = 0;
        let events: Vec<&[u8; REPLAY_RECORD_BYTES]> = motion[REPLAY_HEADER_BYTES..]
            .as_chunks::<REPLAY_RECORD_BYTES>()
            .0
            .iter()
            .collect();
        let mut line = "";
        for (index, event) in events.iter().enumerate() {
            let rec = ReplayRecord::decode(event);
            let pos = rec.position_mm();
            let source_line = rec.line;
            // Records sharing a line are one arc command's planned edges.
            if source_line != previous_line {
                line = program_lines
                    .nth((source_line - previous_line - 1) as usize)
                    .unwrap();
                previous_line = source_line;
            }
            let arc = line.starts_with("G2 ") || line.starts_with("G3 ");
            assert!(line.starts_with("G0 ") || line.starts_with("G1 ") || arc);
            let last_of_line = events
                .get(index + 1)
                .is_none_or(|next| ReplayRecord::decode(next).line != source_line);
            assert!(arc || last_of_line, "only an arc spans several records");
            for (axis, actual_val) in [
                ('X', pos[0]),
                ('Y', pos[1]),
                ('Z', pos[2]),
                ('E', rec.e_mm()),
                ('F', rec.feed_mm_per_min()),
            ] {
                if !last_of_line && !matches!(axis, 'Z' | 'F') {
                    continue;
                }
                let word = line
                    .split_ascii_whitespace()
                    .find_map(|word| word.strip_prefix(axis).and_then(|v| v.parse::<f64>().ok()));
                let word = if axis == 'E' {
                    word.and(absolute_e[source_line as usize - 1])
                } else {
                    word
                };
                if let Some(value) = word {
                    assert_eq!(actual_val, value);
                }
            }
            // SPLR's documented separator-wall role, not a perimeter/bridge alias.
            if rec.kind == 13 {
                actual_separators += 1;
                assert!(line.starts_with("G1 ") || arc);
            }
        }
        assert_eq!(actual_separators, separator_segments);
        if let Some(original) = &original_motion {
            assert_eq!(&motion, original);
        }
        let fetched = fetch_bundle(&mut client, &record).await.unwrap();
        assert_eq!(fetched, bundle);
        let destination = work.0.join(phase);
        let mut output = OutputDirectory::create(&destination).unwrap();
        output
            .write_manufacturing_bundle(&fetched, &program, &report, &provenance)
            .unwrap();
        output.write("motion.splr", &motion).unwrap();
        assert_eq!(status(&mut client).await, before);
        output.commit();
        drop(output);
        assert_eq!(
            std::fs::read(destination.join("program.gcode")).unwrap(),
            program_text.as_bytes()
        );
        assert_eq!(
            serde_json::from_slice::<VerificationReport>(
                &std::fs::read(destination.join("verification.json")).unwrap()
            )
            .unwrap(),
            report
        );
        if phase == "live" {
            original_motion = Some(motion);
            save(&mut client, &checkpoint).await;
            client.shutdown().await.unwrap();
            std::fs::remove_file(&source).unwrap();
            client = spawn().await;
            let opened = open(&mut client, &checkpoint, true).await;
            assert_eq!(opened.status, JobStatus::Completed, "{opened:?}");
        }
    }
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn process_overrides_resolve_inherit_reset_and_survive_history_and_read_only_reopen() {
    use spiling_contracts::{
        process::{ProcessAction, ProcessEdit, ProcessSelector},
        surface::SurfaceScope,
    };
    let workspace = Workspace::new();
    let source = workspace.source("box-mm.step");
    let checkpoint = workspace.0.join("process-project");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    set_intent(&mut client, intent()).await;
    let original_scene = scene(&mut client).await;
    let GeometryResponse::ScenePage { occurrences, .. } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: original_scene.session_id.clone(),
            revision: original_scene.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("source occurrences")
    };
    let first = occurrences[0].clone();
    let GeometryResponse::SceneChanged { .. } = client
        .geometry(GeometryCommand::AddInstance {
            session_id: original_scene.session_id,
            base_revision: original_scene.revision,
            definition_id: first.definition_id.clone(),
            pose: RigidPoseMm {
                translation_mm: [40.0, 0.0, 0.0],
                ..RigidPoseMm::IDENTITY
            },
        })
        .await
        .unwrap()
    else {
        panic!("repeated source occurrence")
    };
    let before_scene = scene(&mut client).await;
    let original = compile(&mut client).await;
    let original_bundle = fetch_bundle(&mut client, &original).await.unwrap();
    let definition_scope = SurfaceScope::Definition {
        definition_id: first.definition_id.clone(),
    };
    let occurrence_scope = SurfaceScope::Occurrence {
        occurrence_id: first.occurrence_id,
        expected_definition_id: first.definition_id.clone(),
    };
    let before = status(&mut client).await.0;
    let inherited = edit_process(&mut client, sparse_layer(definition_scope.clone(), 0.35)).await;
    let definition_layer = &inherited.process_document.layers[0];
    let definition_operation = &definition_layer.operations[0];
    for resolved in &inherited.resolved_process {
        assert_eq!(resolved.value.fraction, 0.35);
        let provenance = resolved.value.provenance.as_ref().unwrap();
        assert_eq!(provenance.layer_id, definition_layer.layer_id);
        assert_eq!(provenance.operation_id, definition_operation.operation_id);
    }
    assert!(status(&mut client).await.1.is_none());
    assert_eq!(scene(&mut client).await, before_scene);
    history(&mut client, true).await;
    assert_eq!(status(&mut client).await.1, Some(original));
    assert_eq!(
        effective_process(&status(&mut client).await.0, first.occurrence_id).fraction,
        1.0
    );
    history(&mut client, false).await;
    assert_eq!(
        status(&mut client).await.0.resolved_process,
        inherited.resolved_process
    );
    assert!(status(&mut client).await.1.is_none());

    // Every mutation binds the persistent input revision and exact source identity.
    let result = client
        .project(ProjectCommand::EditProcess {
            session_id: before_scene.session_id.clone(),
            base_revision: before.revision,
            edit: sparse_layer(occurrence_scope.clone(), 0.6),
        })
        .await;
    assert!(
        matches!(result, Err(ClientError::Project(error)) if error.code == ProjectErrorCode::StaleRevision)
    );
    let current = status(&mut client).await.0;
    let result = client
        .project(ProjectCommand::EditProcess {
            session_id: before_scene.session_id.clone(),
            base_revision: current.revision,
            edit: sparse_layer(
                SurfaceScope::Occurrence {
                    occurrence_id: first.occurrence_id,
                    expected_definition_id: DefinitionId::parse("0".repeat(64)).unwrap(),
                },
                0.6,
            ),
        })
        .await;
    assert!(
        matches!(result, Err(ClientError::Project(error)) if error.code == ProjectErrorCode::InvalidProject)
    );
    assert_eq!(status(&mut client).await.0, current);

    let local = edit_process(&mut client, sparse_layer(occurrence_scope.clone(), 0.6)).await;
    let local_value = effective_process(&local, first.occurrence_id);
    assert_eq!(local_value.fraction, 0.6);
    assert_ne!(
        local_value.provenance,
        effective_process(&inherited, first.occurrence_id).provenance
    );
    for sibling in &local.resolved_process {
        assert_eq!(sibling.global_fraction, 1.0);
        assert_eq!(
            sibling.inherited,
            *effective_process(&inherited, sibling.occurrence_id)
        );
        if sibling.occurrence_id != first.occurrence_id {
            assert_eq!(sibling.value.fraction, 0.35);
            assert_eq!(
                sibling.value.provenance,
                effective_process(&inherited, sibling.occurrence_id).provenance
            );
        }
    }
    let local_layer = local_value.provenance.as_ref().unwrap().layer_id;
    let erased = edit_process(
        &mut client,
        ProcessEdit::AddOperation {
            layer_id: local_layer,
            selector: ProcessSelector::WholeOwnedVolume,
            interface: None,
            action: ProcessAction::Erase,
        },
    )
    .await;
    assert_eq!(erased.resolved_process, inherited.resolved_process);
    history(&mut client, true).await;
    assert_eq!(
        status(&mut client).await.0.resolved_process,
        local.resolved_process
    );
    let latest = edit_process(&mut client, sparse_layer(occurrence_scope.clone(), 0.7)).await;
    let latest_layer = effective_process(&latest, first.occurrence_id)
        .provenance
        .as_ref()
        .unwrap()
        .layer_id;
    let disabled = edit_process(
        &mut client,
        ProcessEdit::SetLayerEnabled {
            layer_id: latest_layer,
            enabled: false,
        },
    )
    .await;
    assert_eq!(disabled.resolved_process, local.resolved_process);
    let reset = edit_process(
        &mut client,
        ProcessEdit::Reset {
            scope: occurrence_scope.clone(),
        },
    )
    .await;
    assert_eq!(reset.resolved_process, inherited.resolved_process);
    history(&mut client, true).await;
    assert_eq!(
        status(&mut client).await.0.resolved_process,
        disabled.resolved_process
    );
    history(&mut client, false).await;
    assert_eq!(
        status(&mut client).await.0.resolved_process,
        reset.resolved_process
    );
    assert_eq!(scene(&mut client).await, before_scene);
    let preflight_input = status(&mut client).await;
    let eligibility = preflight(&mut client).await;
    assert_eq!(eligibility.status, JobStatus::Completed, "{eligibility:?}");
    assert_eq!(status(&mut client).await, preflight_input);
    let compiled = compile(&mut client).await;
    assert_ne!(compiled.input_hash, original_bundle.provenance.input_hash);
    let bundle = fetch_bundle(&mut client, &compiled).await.unwrap();
    assert_eq!(bundle.provenance.process_document, reset.process_document);
    assert!(bundle.verification.verified);
    assert!(
        bundle.verification.deposited_volume_mm3
            < original_bundle.verification.deposited_volume_mm3,
        "effective local density must change actual deposited output"
    );
    assert_ne!(bundle.program, original_bundle.program);
    save(&mut client, &checkpoint).await;
    let saved = status(&mut client).await.0;
    client.shutdown().await.unwrap();
    std::fs::remove_file(source).unwrap();

    let mut reader = spawn().await;
    let opened = open(&mut reader, &checkpoint, true).await;
    assert_eq!(opened.status, JobStatus::Completed, "{opened:?}");
    let reopened = status(&mut reader).await.0;
    assert!(reopened.read_only);
    assert_eq!(reopened.process_document, saved.process_document);
    assert_eq!(reopened.resolved_process, saved.resolved_process);
    assert_eq!(inspect(&mut reader).await.0, compiled);
    assert_eq!(fetch_bundle(&mut reader, &compiled).await.unwrap(), bundle);
    for edit in [
        sparse_layer(definition_scope, 0.5),
        ProcessEdit::Reset {
            scope: occurrence_scope,
        },
        ProcessEdit::SetLayerEnabled {
            layer_id: definition_layer.layer_id,
            enabled: false,
        },
    ] {
        let result = reader
            .project(ProjectCommand::EditProcess {
                session_id: reader.hello().session_id.clone(),
                base_revision: reopened.revision,
                edit,
            })
            .await;
        assert!(
            matches!(result, Err(ClientError::Project(error)) if error.code == ProjectErrorCode::ReadOnly)
        );
        assert_eq!(status(&mut reader).await.0, reopened);
    }
    reader.shutdown().await.unwrap();
}

#[tokio::test]
async fn queued_process_pose_and_source_changes_reject_stale_compile_and_preflight() {
    use spiling_contracts::{
        metadata,
        rpc::{DiagnosticState, RunDiagnosticRequest},
        surface::SurfaceScope,
    };
    let workspace = Workspace::new();
    let mut client = spawn().await;
    import(&mut client, &workspace.source("box-mm.step")).await;
    set_intent(&mut client, intent()).await;
    let initial_scene = scene(&mut client).await;
    let GeometryResponse::ScenePage { occurrences, .. } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: initial_scene.session_id,
            revision: initial_scene.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("source occurrence")
    };
    let occurrence = occurrences[0].clone();
    for preflight_only in [false, true] {
        for mutation in ["process", "pose", "source"] {
            let diagnostic = client
                .rpc()
                .run_diagnostic(RunDiagnosticRequest {
                    parent: "diagnostics/queued-process-input".into(),
                    request_id: String::new(),
                    chunk_count: 4,
                    delay_ms: 1000,
                    chunk_bytes: 64,
                    input_revision: "occupying-shared-permit".into(),
                })
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let current = client.rpc().get_operation(&diagnostic.name).await.unwrap();
                    if metadata(&current).unwrap().state == DiagnosticState::Running as i32 {
                        break;
                    }
                    assert!(!current.done);
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap();
            let input = status(&mut client).await.0;
            let session_id = client.hello().session_id.clone();
            let command = if preflight_only {
                ManufacturingCommand::Preflight {
                    layout_id: current_layout(&client).await,
                    session_id,
                    base_revision: input.revision,
                }
            } else {
                ManufacturingCommand::Compile {
                    layout_id: current_layout(&client).await,
                    session_id,
                    base_revision: input.revision,
                }
            };
            let ManufacturingResponse::OperationAccepted { operation } =
                client.manufacturing(command).await.unwrap()
            else {
                panic!("queued manufacturing operation")
            };
            match mutation {
                "process" => {
                    edit_process(
                        &mut client,
                        sparse_layer(
                            SurfaceScope::Definition {
                                definition_id: occurrence.definition_id.clone(),
                            },
                            0.35,
                        ),
                    )
                    .await;
                }
                "pose" => {
                    let scene = scene(&mut client).await;
                    client
                        .geometry(GeometryCommand::SetInstancePose {
                            session_id: scene.session_id,
                            base_revision: scene.revision,
                            project_revision: input.revision,
                            occurrence_id: occurrence.occurrence_id,
                            pose: RigidPoseMm {
                                translation_mm: [if preflight_only { 2.0 } else { 1.0 }, 0.0, 0.0],
                                ..RigidPoseMm::IDENTITY
                            },
                        })
                        .await
                        .unwrap();
                }
                "source" => {
                    let scene = scene(&mut client).await;
                    client
                        .geometry(GeometryCommand::RemoveInstance {
                            session_id: scene.session_id,
                            base_revision: scene.revision,
                            occurrence_id: occurrence.occurrence_id,
                        })
                        .await
                        .unwrap();
                }
                _ => unreachable!(),
            }
            client
                .rpc()
                .cancel_operation(&diagnostic.name)
                .await
                .unwrap();
            let stale = wait(&mut client, operation.name).await;
            assert_eq!(stale.status, JobStatus::Failed, "{stale:?}");
            assert!(
                matches!(&stale.error, Some(JobError::Manufacturing { error }) if error.code == ManufacturingErrorCode::StaleRevision),
                "{stale:?}"
            );
            assert!(stale.outputs.is_empty());
            assert!(status(&mut client).await.1.is_none());
            if mutation == "source" {
                let scene = scene(&mut client).await;
                assert!(matches!(
                    client
                        .project(ProjectCommand::Undo {
                            session_id: scene.session_id,
                            base_revision: scene.revision,
                        })
                        .await
                        .unwrap(),
                    ProjectResponse::SceneChanged { .. }
                ));
            }
        }
    }
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn material_review_is_nonmutating_and_stale_selection_cannot_commit() {
    let mut client = spawn().await;
    let base = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/complete-sparse.intent.json"
    ))
    .unwrap();
    set_intent(&mut client, base.clone()).await;
    let selected: MaterialProfileSelection = serde_json::from_slice(include_bytes!(
        "../../../fixtures/manufacturing/material-profile-a.json"
    ))
    .unwrap();
    let before = status(&mut client).await;
    let session_id = client.hello().session_id.clone();
    let ManufacturingResponse::MaterialReview { report } = client
        .manufacturing(ManufacturingCommand::ReviewMaterials {
            layout_id: current_layout(&client).await,
            session_id: session_id.clone(),
            base_revision: before.0.revision,
            request: MaterialReviewRequest {
                catalog: Some(MaterialCatalog {
                    setup: selected.setup,
                    profiles: vec![selected.profile],
                }),
                query: String::new(),
                offset: 0,
            },
        })
        .await
        .unwrap()
    else {
        panic!("material review")
    };
    assert_eq!(status(&mut client).await, before);
    assert_eq!(report.candidates.len(), 1);
    assert!(report.candidates[0].issues.is_empty());
    let mut edited = base;
    edited.recipe.infill_fraction = 0.5;
    set_intent(&mut client, edited).await;
    let edited_state = status(&mut client).await;
    assert_ne!(edited_state.0.revision, report.input_revision);
    let error = client
        .manufacturing(ManufacturingCommand::ApplyMaterialProfile {
            tool_id: None,
            layout_id: current_layout(&client).await,
            session_id,
            base_revision: report.input_revision,
            selection: report.candidates[0].selection.clone(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, ClientError::Manufacturing(e) if e.code == ManufacturingErrorCode::StaleRevision)
    );
    assert_eq!(status(&mut client).await, edited_state);
    client.shutdown().await.unwrap();
}

#[path = "manufacturing/capacity.rs"]
mod capacity;
#[path = "manufacturing/layout.rs"]
mod layout;
#[path = "manufacturing/plates.rs"]
mod plates;

#[tokio::test]
async fn setup_and_first_material_create_automatic_supports_and_survive_saved_return() {
    use spiling_contracts::hardware::*;
    use std::sync::Arc;
    let work = Workspace::new();
    let source = work.source("through-hole.step");
    let checkpoint = work.0.join("automatic-supports.spil");
    let mut client = spawn().await;
    let initial = scene(&mut client).await;
    let GeometryResponse::OperationAccepted { operation } = client
        .geometry(GeometryCommand::ImportPart {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: initial.session_id,
            base_revision: initial.revision,
            source: native(&source),
            options: spiling_contracts::geometry::ModelImportOptions::default(),
            initial_pose: RigidPoseMm {
                translation_mm: [50.0, 50.0, 2.0],
                rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
            },
        })
        .await
        .unwrap()
    else {
        panic!("import")
    };
    assert_eq!(
        wait(&mut client, operation.name).await.status,
        JobStatus::Completed
    );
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
    let before = status(&mut client).await.0;
    client
        .project(ProjectCommand::SetHardware {
            layout_id: before.layout_id,
            session_id: client.hello().session_id.clone(),
            base_revision: before.revision,
            capture: Some(hardware.clone()),
        })
        .await
        .unwrap();
    let mut selection: MaterialProfileSelection = serde_json::from_slice(include_bytes!(
        "../../../fixtures/manufacturing/material-profile-a.json"
    ))
    .unwrap();
    selection.overrides.nozzle_temperature_c = Some(215.0);
    let before = status(&mut client).await.0;
    let fixed_scene = scene(&mut client).await;
    let ManufacturingResponse::Status {
        intent: Some(created),
        ..
    } = client
        .manufacturing(ManufacturingCommand::ApplyMaterialProfile {
            tool_id: None,
            layout_id: before.layout_id,
            session_id: client.hello().session_id.clone(),
            base_revision: before.revision,
            selection: selection.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("first material did not create settings")
    };
    assert!(matches!(
        created.recipe.supports,
        SupportPolicy::Breakaway { .. }
    ));
    assert_eq!(
        created.material_profile.as_ref().unwrap().selection,
        selection
    );
    assert_eq!(
        scene(&mut client).await,
        fixed_scene,
        "material creation must not remesh"
    );
    // Selecting the same physical setup/plate retains profile-owned temperatures.
    let before = status(&mut client).await.0;
    client
        .project(ProjectCommand::SetHardware {
            layout_id: before.layout_id,
            session_id: client.hello().session_id.clone(),
            base_revision: before.revision,
            capture: Some(hardware),
        })
        .await
        .unwrap();
    let record = compile(&mut client).await;
    let bundle = fetch_bundle(&mut client, &record).await.unwrap();
    assert!(bundle.verification.support_deposition_segments > 0);
    assert!(
        bundle
            .plan
            .layers
            .iter()
            .flat_map(|l| &l.paths)
            .any(|p| p.kind == DepositionKind::SupportInterface)
    );
    save(&mut client, &checkpoint).await;
    client.shutdown().await.unwrap();
    std::fs::remove_file(source).unwrap();
    let mut returned = spawn().await;
    assert_eq!(
        open(&mut returned, &checkpoint, true).await.status,
        JobStatus::Completed
    );
    let (restored, report) = inspect(&mut returned).await;
    assert_eq!(restored, record);
    assert!(report.verified && report.support_deposition_segments > 0);
    let restored_bundle = fetch_bundle(&mut returned, &record).await.unwrap();
    assert_eq!(restored_bundle.provenance.intent, *created);
    returned.shutdown().await.unwrap();
}

#[tokio::test]
async fn one_step_defaults_need_a_printer_then_create_record_and_compile() {
    let mut client = spawn().await;
    let work = Workspace::new();
    let source = work.source("through-hole.step");
    let initial = scene(&mut client).await;
    let GeometryResponse::OperationAccepted { operation } = client
        .geometry(GeometryCommand::ImportPart {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: initial.session_id,
            base_revision: initial.revision,
            source: native(&source),
            options: spiling_contracts::geometry::ModelImportOptions::default(),
            initial_pose: RigidPoseMm {
                translation_mm: [50.0, 50.0, 2.0],
                rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
            },
        })
        .await
        .unwrap()
    else {
        panic!("import")
    };
    assert_eq!(
        wait(&mut client, operation.name).await.status,
        JobStatus::Completed
    );
    let request = |supports| DefaultIntentRequest {
        material: DefaultMaterialChoice::Generic {
            polymer_family: "PETG".into(),
        },
        quality: QualityPreset::Draft,
        priority: PrintPriority::Balanced,
        supports,
        support_interface_material: None,
    };
    let before = status(&mut client).await.0;
    let error = client
        .manufacturing(ManufacturingCommand::CreateDefaultIntent {
            layout_id: before.layout_id.clone(),
            session_id: client.hello().session_id.clone(),
            base_revision: before.revision,
            request: request(SupportChoice::Off),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ClientError::Manufacturing(e) if e.code == ManufacturingErrorCode::NoIntent && e.message.contains("printer")),
        "{error:?}"
    );
    assert_eq!(
        status(&mut client).await.0,
        before,
        "a refusal changes nothing"
    );
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let capture = catalog
        .stock_capture(catalog.find_setup("generic klipper").unwrap())
        .unwrap();
    client
        .project(ProjectCommand::SetHardware {
            layout_id: before.layout_id.clone(),
            session_id: client.hello().session_id.clone(),
            base_revision: before.revision,
            capture: Some(std::sync::Arc::new(capture.clone())),
        })
        .await
        .unwrap();
    let mut created = None;
    for supports in [SupportChoice::Automatic, SupportChoice::Off] {
        let current = status(&mut client).await.0;
        let ManufacturingResponse::Status {
            intent: Some(intent),
            ..
        } = client
            .manufacturing(ManufacturingCommand::CreateDefaultIntent {
                layout_id: current.layout_id,
                session_id: client.hello().session_id.clone(),
                base_revision: current.revision,
                request: request(supports),
            })
            .await
            .unwrap()
        else {
            panic!("defaults did not create an intent")
        };
        assert_eq!(intent.hardware.as_deref(), Some(&capture));
        assert_eq!(intent.recipe.id, "spiling.default.draft");
        assert_eq!(intent.recipe.layer_height_mm, 0.28);
        assert_eq!(
            intent
                .material_profile
                .as_ref()
                .unwrap()
                .selection
                .profile
                .material
                .polymer_family,
            "PETG"
        );
        assert_eq!(
            matches!(intent.recipe.supports, SupportPolicy::Disabled),
            supports == SupportChoice::Off
        );
        created = Some(intent);
    }
    // The created intent is an ordinary intent: undo returns the previous one.
    let current = status(&mut client).await.0;
    let undo_scene = scene(&mut client).await;
    client
        .project(ProjectCommand::Undo {
            session_id: undo_scene.session_id,
            base_revision: undo_scene.revision,
        })
        .await
        .unwrap();
    let ManufacturingResponse::Status {
        intent: Some(previous),
        ..
    } = client
        .manufacturing(ManufacturingCommand::Get {
            layout_id: current.layout_id.clone(),
            session_id: client.hello().session_id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("status")
    };
    assert!(matches!(
        previous.recipe.supports,
        SupportPolicy::Breakaway { .. }
    ));
    assert!(created.is_some_and(|c| c.recipe.supports == SupportPolicy::Disabled));
    // The part floats 2 mm above the bed: the automatic-support intent prints it.
    let record = compile(&mut client).await;
    let bundle = fetch_bundle(&mut client, &record).await.unwrap();
    assert!(bundle.verification.verified);
    assert!(
        bundle
            .verification
            .estimated_seconds
            .is_some_and(|s| s > 0.0)
    );
    client.shutdown().await.unwrap();
}

async fn scene_occurrences(client: &mut EngineClient) -> Vec<OccurrenceRecord> {
    let captured = scene(client).await;
    let GeometryResponse::ScenePage { occurrences, .. } = client
        .geometry(GeometryCommand::GetScenePage {
            session_id: captured.session_id.clone(),
            revision: captured.revision,
            kind: ScenePageKind::Occurrences,
            offset: 0,
        })
        .await
        .unwrap()
    else {
        panic!("scene occurrences")
    };
    occurrences
}

#[tokio::test]
async fn place_on_bed_moves_the_whole_scene_as_one_undo_step() {
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let mut client = spawn().await;
    import(&mut client, &source).await;
    let first = scene_occurrences(&mut client).await.remove(0);
    let added = scene(&mut client).await;
    assert!(matches!(
        client
            .geometry(GeometryCommand::AddInstance {
                session_id: added.session_id.clone(),
                base_revision: added.revision,
                definition_id: first.definition_id.clone(),
                pose: RigidPoseMm::IDENTITY,
            })
            .await
            .unwrap(),
        GeometryResponse::SceneChanged { .. }
    ));
    set_intent(&mut client, intent()).await;
    // Both parts off the bed and floating, at different heights.
    for (index, occurrence) in scene_occurrences(&mut client).await.iter().enumerate() {
        let captured = scene(&mut client).await;
        let revision = status(&mut client).await.0.revision;
        let mut pose = occurrence.pose;
        pose.translation_mm = [
            -400.0 + 30.0 * index as f64,
            700.0,
            25.0 + 5.0 * index as f64,
        ];
        assert!(matches!(
            client
                .geometry(GeometryCommand::SetInstancePose {
                    session_id: captured.session_id,
                    base_revision: captured.revision,
                    project_revision: revision,
                    occurrence_id: occurrence.occurrence_id,
                    pose,
                })
                .await
                .unwrap(),
            GeometryResponse::SceneChanged { .. }
        ));
    }
    let before = scene_occurrences(&mut client).await;
    let captured = scene(&mut client).await;
    let revision = status(&mut client).await.0.revision;
    let (summary, placement) = client
        .place_on_bed(&captured, revision, None, false)
        .await
        .unwrap();
    assert_eq!(placement.outcome, BedGroupOutcome::Centred);
    assert!(summary.revision > captured.revision);
    assert!(
        intent()
            .printer
            .envelope_admits(&placement.placed_bounds_mm)
    );
    let after = scene_occurrences(&mut client).await;
    assert_eq!(after.len(), 2);
    for (moved, original) in after.iter().zip(&before) {
        assert_ne!(moved.pose, original.pose);
        assert_eq!(moved.pose.rotation_xyzw, original.pose.rotation_xyzw);
    }
    // A rigid group: relative offsets are kept.
    for axis in 0..3 {
        assert!(
            ((after[1].pose.translation_mm[axis] - after[0].pose.translation_mm[axis])
                - (before[1].pose.translation_mm[axis] - before[0].pose.translation_mm[axis]))
                .abs()
                < 1e-9
        );
    }
    // Placing again changes nothing.
    let captured = scene(&mut client).await;
    let revision = status(&mut client).await.0.revision;
    let (again, placement) = client
        .place_on_bed(&captured, revision, None, false)
        .await
        .unwrap();
    assert_eq!(placement.outcome, BedGroupOutcome::Unchanged);
    assert_eq!(again.revision, captured.revision);
    // One undo restores every pose.
    let s = scene(&mut client).await;
    let undone = client
        .project(ProjectCommand::Undo {
            session_id: s.session_id,
            base_revision: s.revision,
        })
        .await
        .unwrap();
    assert!(
        matches!(undone, ProjectResponse::SceneChanged { .. }),
        "{undone:?}"
    );
    assert_eq!(scene_occurrences(&mut client).await, before);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn create_default_intent_wires_bambu_ams_support_interface_and_respects_plate_parts() {
    let mut client = spawn().await;
    let work = Workspace::new();
    let source = work.source("box-mm.step");
    let initial = scene(&mut client).await;
    // Place the part in the rear-left corner so the engine must route the prime tower elsewhere.
    let GeometryResponse::OperationAccepted { operation } = client
        .geometry(GeometryCommand::ImportPart {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: initial.session_id,
            base_revision: initial.revision,
            source: native(&source),
            options: spiling_contracts::geometry::ModelImportOptions::default(),
            initial_pose: RigidPoseMm {
                translation_mm: [10.0, 220.0, 0.0],
                rotation_xyzw: [0.0, 0.0, 0.0, 1.0],
            },
        })
        .await
        .unwrap()
    else {
        panic!("import")
    };
    assert_eq!(
        wait(&mut client, operation.name).await.status,
        JobStatus::Completed
    );

    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let before = status(&mut client).await.0;
    let req = DefaultIntentRequest {
        material: DefaultMaterialChoice::Generic {
            polymer_family: "PLA".into(),
        },
        quality: QualityPreset::Draft,
        priority: PrintPriority::Balanced,
        supports: SupportChoice::Automatic,
        support_interface_material: Some(DefaultMaterialChoice::Generic {
            polymer_family: "PETG".into(),
        }),
    };

    // Non-Bambu hardware refuses AMS support-interface material cleanly.
    let mk4s = catalog
        .stock_capture(catalog.find_setup("prusa.mk4s.04").unwrap())
        .unwrap();
    client
        .project(ProjectCommand::SetHardware {
            layout_id: before.layout_id.clone(),
            session_id: client.hello().session_id.clone(),
            base_revision: before.revision,
            capture: Some(std::sync::Arc::new(mk4s)),
        })
        .await
        .unwrap();
    let rev = status(&mut client).await.0.revision;
    let err = client
        .manufacturing(ManufacturingCommand::CreateDefaultIntent {
            layout_id: before.layout_id.clone(),
            session_id: client.hello().session_id.clone(),
            base_revision: rev,
            request: req.clone(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ClientError::Manufacturing(e) if e.code == ManufacturingErrorCode::UnsupportedCapability),
        "{err:?}"
    );

    // Bambu A1 attaches 2-slot AMS and places the prime tower clear of the rear-left part.
    let a1 = catalog
        .stock_capture(catalog.find_setup("bambulab.a1.04").unwrap())
        .unwrap();
    let rev = status(&mut client).await.0.revision;
    client
        .project(ProjectCommand::SetHardware {
            layout_id: before.layout_id.clone(),
            session_id: client.hello().session_id.clone(),
            base_revision: rev,
            capture: Some(std::sync::Arc::new(a1)),
        })
        .await
        .unwrap();
    let rev = status(&mut client).await.0.revision;
    let ManufacturingResponse::Status {
        intent: Some(intent),
        ..
    } = client
        .manufacturing(ManufacturingCommand::CreateDefaultIntent {
            layout_id: before.layout_id.clone(),
            session_id: client.hello().session_id.clone(),
            base_revision: rev,
            request: req,
        })
        .await
        .unwrap()
    else {
        panic!("expected default intent status");
    };
    let JobWorkflow::CompleteMarlin { job } = &intent.printer.workflow else {
        panic!("expected complete Bambu job");
    };
    let ams = job.bambu_ams().expect("AMS attached by engine");
    assert_eq!(ams.slots.len(), 2);
    assert_eq!(ams.support_interface_slot, Some(1));
    assert_eq!(ams.flush_volume_mm3(0, 1), 500.0);
    let tower = ams.prime_tower.expect("prime tower placed by engine");
    assert!(
        tower.min_xy_mm()[0] > 20.0,
        "engine must place prime tower clear of rear-left part: {tower:?}"
    );
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn direct_lan_moonraker_delivery_verifies_uploads_and_never_replays_on_restart() {
    use spiling_contracts::manufacturing::{MoonrakerTarget, SubmissionOutcome};
    use spiling_contracts::native::{PrinterDeliveryTarget, SendToPrinterCommand};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let store = tempfile::tempdir().unwrap();
    let ws = Workspace::new();
    let part = ws.source("box-mm.step");
    let mut client = EngineClient::spawn_in(ENGINE, store.path()).await.unwrap();
    import(&mut client, &part).await;
    let mut spec = intent();
    spec.recipe.infill_fraction = 0.25;
    set_intent(&mut client, spec).await;
    let _compiled = compile(&mut client).await;
    let (info, _) = status(&mut client).await;
    let session_id = client.hello().session_id.clone();
    let layout_id = info.layout_id.clone();
    let rev = info.revision;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests_received = Arc::new(AtomicUsize::new(0));
    let counter = requests_received.clone();
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(false).unwrap();
        if let Ok((mut sock, _)) = listener.accept() {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let _ = sock.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            loop {
                match sock.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if buf.windows(4).any(|w| w == b"--\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = sock.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\n{}");
            let _ = sock.flush();
            return String::from_utf8_lossy(&buf).into_owned();
        }
        String::new()
    });

    let receipt = client
        .send_to_printer(SendToPrinterCommand {
            session_id,
            layout_id,
            base_revision: rev,
            filename: "box-verified.gcode".into(),
            timeout_seconds: 10,
            target: PrinterDeliveryTarget::Moonraker {
                target: MoonrakerTarget {
                    host: "127.0.0.1".into(),
                    port,
                    start_print: true,
                    use_tls: false,
                },
                api_key: None,
            },
        })
        .await
        .unwrap();
    let body = server.join().unwrap();
    assert_eq!(receipt.outcome, SubmissionOutcome::Confirmed);
    assert!(receipt.print_started);
    assert!(!receipt.replay_on_restart);
    assert!(receipt.payload_bytes > 100);
    assert_eq!(requests_received.load(Ordering::SeqCst), 1);
    assert!(body.contains("filename=\"box-verified.gcode\""));
    assert!(body.contains("G1 "));

    // Restart engine in the exact same store: printer operations MUST NEVER replay.
    client.shutdown().await.unwrap();
    let mut restarted = EngineClient::spawn_in(ENGINE, store.path()).await.unwrap();
    restarted.ping().await.unwrap();
    assert_eq!(requests_received.load(Ordering::SeqCst), 1);
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn direct_lan_bambu_refuses_non_bambu_workflow_and_gates_bambu_package_with_tls_pin() {
    use spiling_contracts::manufacturing::{BambuLanTarget, SubmissionOutcome};
    use spiling_contracts::native::{PrinterDeliveryTarget, SendToPrinterCommand};
    use std::net::TcpListener;

    let store = tempfile::tempdir().unwrap();
    let ws = Workspace::new();
    let part = ws.source("box-mm.step");
    let mut cmd = tokio::process::Command::new(ENGINE);
    cmd.env("TOKIO_WORKER_THREADS", "2");
    let mut client = EngineClient::spawn_command_with_compute(
        cmd,
        store.path(),
        spiling_contracts::compute::ComputeSettings {
            default_backend: spiling_contracts::compute::ComputeBackend::Cpu,
            fea_backend: None,
        },
    )
    .await
    .unwrap();
    import(&mut client, &part).await;

    // 1. Before compile, SendToPrinter must refuse cleanly.
    let (before_info, _) = status(&mut client).await;
    let uncompiled_err = client
        .send_to_printer(SendToPrinterCommand {
            session_id: client.hello().session_id.clone(),
            layout_id: before_info.layout_id.clone(),
            base_revision: before_info.revision,
            filename: "uncompiled.gcode.3mf".into(),
            timeout_seconds: 5,
            target: PrinterDeliveryTarget::BambuLan {
                target: BambuLanTarget {
                    host: "127.0.0.1".into(),
                    serial: "01P00A000000001".into(),
                    ftps_port: 1990,
                    mqtt_port: 18883,
                    start_print: false,
                    bed_leveling: true,
                    flow_cali: false,
                    vibration_cali: false,
                    timelapse: false,
                    tls_cert_sha256: None,
                },
                access_code: "12345678".into(),
            },
        })
        .await
        .unwrap_err();
    assert!(
        matches!(uncompiled_err, ClientError::Manufacturing(_)),
        "expected manufacturing refusal before compile, got {uncompiled_err:?}"
    );

    // 2. Non-Bambu workflow compiles, then Bambu LAN delivery refuses clearly before touching network.
    set_intent(&mut client, intent()).await;
    let _ = compile(&mut client).await;
    let (info_marlin, _) = status(&mut client).await;
    let wrong_workflow = client
        .send_to_printer(SendToPrinterCommand {
            session_id: client.hello().session_id.clone(),
            layout_id: info_marlin.layout_id.clone(),
            base_revision: info_marlin.revision,
            filename: "wrong-workflow.gcode.3mf".into(),
            timeout_seconds: 5,
            target: PrinterDeliveryTarget::BambuLan {
                target: BambuLanTarget {
                    host: "127.0.0.1".into(),
                    serial: "01P00A000000001".into(),
                    ftps_port: 1990,
                    mqtt_port: 18883,
                    start_print: false,
                    bed_leveling: true,
                    flow_cali: false,
                    vibration_cali: false,
                    timelapse: false,
                    tls_cert_sha256: None,
                },
                access_code: "12345678".into(),
            },
        })
        .await
        .unwrap_err();
    assert!(
        matches!(
            &wrong_workflow,
            ClientError::Manufacturing(e) if e.code == ManufacturingErrorCode::InvalidSpecification
        ),
        "expected InvalidSpecification for non-Bambu workflow, got {wrong_workflow:?}"
    );

    // 3. Switch to real Bambu A1 workflow, compile, and verify .gcode.3mf packaging runs
    // and produces a typed Refused receipt when the loopback FTPS port rejects/closes.
    let catalog = spiling_contracts::hardware::builtin_catalog().unwrap();
    let a1 = catalog
        .stock_capture(catalog.find_setup("bambulab.a1.04").unwrap())
        .unwrap();
    let rev = status(&mut client).await.0.revision;
    client
        .project(ProjectCommand::SetHardware {
            layout_id: info_marlin.layout_id.clone(),
            session_id: client.hello().session_id.clone(),
            base_revision: rev,
            capture: Some(std::sync::Arc::new(a1)),
        })
        .await
        .unwrap();
    let rev = status(&mut client).await.0.revision;
    let _ = client
        .manufacturing(ManufacturingCommand::CreateDefaultIntent {
            layout_id: info_marlin.layout_id.clone(),
            session_id: client.hello().session_id.clone(),
            base_revision: rev,
            request: DefaultIntentRequest {
                material: DefaultMaterialChoice::Generic {
                    polymer_family: "PLA".into(),
                },
                quality: QualityPreset::Draft,
                priority: PrintPriority::Balanced,
                supports: SupportChoice::Off,
                support_interface_material: None,
            },
        })
        .await
        .unwrap();
    let _ = compile(&mut client).await;
    let (info_bambu, _) = status(&mut client).await;

    // Bind an ephemeral port and immediately drop it so FTPS connect fails deterministically -> Refused.
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let receipt = client
        .send_to_printer(SendToPrinterCommand {
            session_id: client.hello().session_id.clone(),
            layout_id: info_bambu.layout_id.clone(),
            base_revision: info_bambu.revision,
            filename: "a1-box.gcode.3mf".into(),
            timeout_seconds: 5,
            target: PrinterDeliveryTarget::BambuLan {
                target: BambuLanTarget {
                    host: "127.0.0.1".into(),
                    serial: "01P00A000000001".into(),
                    ftps_port: closed_port,
                    mqtt_port: closed_port,
                    start_print: false,
                    bed_leveling: true,
                    flow_cali: false,
                    vibration_cali: false,
                    timelapse: false,
                    tls_cert_sha256: Some("0".repeat(64)),
                },
                access_code: "12345678".into(),
            },
        })
        .await
        .unwrap();
    assert_eq!(receipt.outcome, SubmissionOutcome::Refused);
    assert!(!receipt.print_started);
    assert!(!receipt.replay_on_restart);
    assert!(
        receipt.payload_bytes > 500,
        "engine must have packaged a real Bambu .gcode.3mf before FTPS dial: {receipt:?}"
    );
    assert_eq!(receipt.artifact_sha256.as_str().len(), 64);
    client.shutdown().await.unwrap();
}
