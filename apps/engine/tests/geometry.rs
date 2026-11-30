// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use spiling_contracts::{
    NativeOperationView,
    display::{validate_mesh_chunk, validate_section_chunk},
    geometry::*,
    project::{ProjectCommand, ProjectResponse, ProjectRevision},
};
use spiling_engine_client::EngineClient;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

const ENGINE: &str = env!("CARGO_BIN_EXE_spiling-engine");
fn fixture(name: &str) -> NativePath {
    NativePath::from_os_str(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/geometry")
            .join(name)
            .as_os_str(),
    )
    .unwrap()
}
async fn command(client: &mut EngineClient, command: GeometryCommand) -> GeometryResponse {
    match client.geometry(command).await {
        Ok(response) => response,
        Err(spiling_engine_client::ClientError::Geometry(error)) => {
            GeometryResponse::Error { error }
        }
        Err(error) => panic!("unexpected client error: {error}"),
    }
}
async fn scene(client: &mut EngineClient) -> SceneSummary {
    let session_id = client.hello().session_id.clone();
    let GeometryResponse::Scene { summary } =
        command(client, GeometryCommand::GetScene { session_id }).await
    else {
        panic!("expected scene");
    };
    summary.validate().unwrap();
    summary
}
async fn project_revision(client: &EngineClient) -> ProjectRevision {
    let ProjectResponse::Status { info } = client
        .project(ProjectCommand::Get {
            session_id: client.hello().session_id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("project status");
    };
    info.revision
}
async fn wait_job(client: &mut EngineClient, job_id: String) -> NativeOperationView {
    wait_job_with_timeout(client, job_id, Duration::from_secs(70)).await
}
async fn wait_job_with_timeout(
    client: &mut EngineClient,
    job_id: String,
    timeout: Duration,
) -> NativeOperationView {
    let start = Instant::now();
    loop {
        assert!(
            start.elapsed() < timeout,
            "native job did not reach terminal status"
        );
        let job = client.native_operation(&job_id).await.unwrap();
        if job.status.is_terminal() {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
async fn start_import(client: &mut EngineClient, source: NativePath, pose: RigidPoseMm) -> String {
    let summary = scene(client).await;
    let GeometryResponse::OperationAccepted { operation } = command(
        client,
        GeometryCommand::ImportPart {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: summary.session_id,
            base_revision: summary.revision,
            source,
            options: spiling_contracts::geometry::ModelImportOptions::default(),
            initial_pose: pose,
        },
    )
    .await
    else {
        panic!("expected accepted import");
    };
    operation.name
}
async fn import(client: &mut EngineClient, name: &str, pose: RigidPoseMm) -> SceneSummary {
    let id = start_import(client, fixture(name), pose).await;
    let job = wait_job(client, id).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let Some(JobResult::Scene { summary }) = job.result else {
        panic!("expected import scene result");
    };
    summary
}
async fn definitions(client: &mut EngineClient, summary: &SceneSummary) -> Vec<DefinitionRecord> {
    let mut offset = 0;
    let mut records = vec![];
    loop {
        let GeometryResponse::ScenePage {
            definitions,
            occurrences,
            next_offset,
        } = command(
            client,
            GeometryCommand::GetScenePage {
                session_id: summary.session_id.clone(),
                revision: summary.revision,
                kind: ScenePageKind::Definitions,
                offset,
            },
        )
        .await
        else {
            panic!("expected definitions page");
        };
        assert!(occurrences.is_empty());
        assert!(definitions.len() <= SCENE_PAGE_SIZE as usize);
        records.extend(definitions);
        if let Some(next) = next_offset {
            assert!(next > offset);
            offset = next;
        } else {
            break;
        }
    }
    records
}
async fn occurrences(client: &mut EngineClient, summary: &SceneSummary) -> Vec<OccurrenceRecord> {
    let mut offset = 0;
    let mut records = vec![];
    loop {
        let GeometryResponse::ScenePage {
            definitions,
            occurrences,
            next_offset,
        } = command(
            client,
            GeometryCommand::GetScenePage {
                session_id: summary.session_id.clone(),
                revision: summary.revision,
                kind: ScenePageKind::Occurrences,
                offset,
            },
        )
        .await
        else {
            panic!("expected occurrence page");
        };
        assert!(definitions.is_empty());
        assert!(occurrences.len() <= SCENE_PAGE_SIZE as usize);
        records.extend(occurrences);
        if let Some(next) = next_offset {
            assert!(next > offset);
            offset = next;
        } else {
            break;
        }
    }
    records
}
async fn faces(client: &mut EngineClient, definition: &DefinitionRecord) -> Vec<FaceIndexRow> {
    let session_id = client.hello().session_id.clone();
    let GeometryResponse::FaceIndexPage { faces, next_offset } = command(
        client,
        GeometryCommand::GetFaceIndexPage {
            session_id,
            definition_id: definition.definition_id.clone(),
            offset: 0,
        },
    )
    .await
    else {
        panic!("expected face page");
    };
    assert!(next_offset.is_none());
    faces
}
fn mesh_artifact(definition: &DefinitionRecord) -> ArtifactId {
    match &definition.display {
        DefinitionDisplay::Mesh { artifact_id } => *artifact_id,
        DefinitionDisplay::Unavailable { error } => {
            panic!("expected source-mapped native display: {error:?}")
        }
        DefinitionDisplay::NotRequested => panic!("test did not request its required preview"),
    }
}
async fn mesh(client: &mut EngineClient, definition: &DefinitionRecord) -> Vec<SourceHash> {
    let session_id = client.hello().session_id.clone();
    let artifact_id = mesh_artifact(definition);
    let mut offset = 0;
    let mut hashes = vec![];
    let mut total = 0;
    let mut source_faces = std::collections::BTreeSet::new();
    loop {
        let GeometryResponse::ArtifactPage {
            summary,
            chunks,
            loops,
            resources,
            next_offset,
        } = command(
            client,
            GeometryCommand::GetArtifactPage {
                session_id: session_id.clone(),
                artifact_id,
                kind: ArtifactPageKind::Chunks,
                offset,
            },
        )
        .await
        else {
            panic!("expected mesh page");
        };
        assert!(loops.is_empty());
        assert!(chunks.len() <= ARTIFACT_PAGE_SIZE as usize);
        assert_eq!(resources.len(), chunks.len());
        for (chunk, resource) in chunks.into_iter().zip(resources) {
            let bytes = client
                .read_geometry_chunk(&resource, &chunk, &summary)
                .await
                .unwrap();
            let ArtifactChunkMetadata::Mesh { metadata } = chunk else {
                panic!("expected mesh metadata");
            };
            assert_eq!(metadata.chunk_index, hashes.len() as u32);
            assert!(bytes.len() <= MAX_GEOMETRY_CHUNK_BYTES as usize);
            let decoded = validate_mesh_chunk(
                &bytes,
                &metadata,
                &session_id,
                artifact_id,
                &definition.definition_id,
                metadata.chunk_index,
            )
            .unwrap();
            source_faces.extend(decoded.face_ordinals.iter());
            total += bytes.len() as u32;
            hashes.push(metadata.sha256);
        }
        if let Some(next) = next_offset {
            offset = next;
        } else {
            let ArtifactSummary::Mesh {
                chunk_count,
                total_bytes,
                ..
            } = summary
            else {
                panic!("expected mesh summary");
            };
            assert_eq!(chunk_count, hashes.len() as u32);
            assert_eq!(total_bytes, total);
            break;
        }
    }
    assert_eq!(source_faces, (0..definition.face_count).collect());
    hashes
}

fn assert_box_enclosure(bounds: AabbMm) {
    bounds.validate().unwrap();
    for (axis, maximum) in [20.0, 10.0, 8.0].into_iter().enumerate() {
        assert!(bounds.min[axis] <= 0.0 && bounds.max[axis] >= maximum);
    }
}
fn expect_error(response: GeometryResponse, code: GeometryErrorCode) {
    let GeometryResponse::Error { error } = response else {
        panic!("expected {code:?}, got {response:?}");
    };
    assert_eq!(error.code, code);
    assert!(error.message.len() <= MAX_ERROR_MESSAGE_BYTES as usize);
}
fn geometry_job_error(job: NativeOperationView) -> GeometryErrorCode {
    let Some(JobError::Geometry { error }) = job.error.as_ref() else {
        panic!("expected tagged geometry job error: {job:?}");
    };
    error.code
}
async fn discard_project_history(client: &mut EngineClient) -> SceneSummary {
    let summary = scene(client).await;
    let spiling_contracts::project::ProjectResponse::SceneChanged { summary, .. } = client
        .project(spiling_contracts::project::ProjectCommand::New {
            session_id: summary.session_id,
            base_revision: summary.revision,
            discard_changes: true,
        })
        .await
        .unwrap()
    else {
        panic!("expected fresh project");
    };
    summary
}
async fn remove(client: &mut EngineClient, occurrence_id: OccurrenceId) -> SceneSummary {
    let summary = scene(client).await;
    let GeometryResponse::SceneChanged { summary } = command(
        client,
        GeometryCommand::RemoveInstance {
            session_id: summary.session_id,
            base_revision: summary.revision,
            occurrence_id,
        },
    )
    .await
    else {
        panic!("expected removal");
    };
    summary
}
async fn section(client: &mut EngineClient, plane: PlaneMm) -> NativeOperationView {
    let summary = scene(client).await;
    let GeometryResponse::OperationAccepted { operation } = command(
        client,
        GeometryCommand::StartSection {
            session_id: summary.session_id,
            base_revision: summary.revision,
            plane,
        },
    )
    .await
    else {
        panic!("expected section job");
    };
    let job_id = operation.name;
    wait_job(client, job_id).await
}
async fn section_loops(
    client: &mut EngineClient,
    artifact_id: ArtifactId,
) -> (SectionSummary, Vec<(SectionLoopMetadata, Vec<[f64; 3]>)>) {
    let session_id = client.hello().session_id.clone();
    let mut offset = 0;
    let mut descriptors = vec![];
    let summary;
    loop {
        let GeometryResponse::ArtifactPage {
            summary: artifact,
            chunks,
            loops,
            resources,
            next_offset,
        } = command(
            client,
            GeometryCommand::GetArtifactPage {
                session_id: session_id.clone(),
                artifact_id,
                kind: ArtifactPageKind::Chunks,
                offset,
            },
        )
        .await
        else {
            panic!("expected section chunks");
        };
        assert!(loops.is_empty());
        assert_eq!(resources.len(), chunks.len());
        descriptors.extend(chunks.into_iter().zip(resources));
        if let Some(next) = next_offset {
            offset = next;
        } else {
            let ArtifactSummary::Section { summary: value } = artifact else {
                panic!("expected section summary");
            };
            summary = value;
            break;
        }
    }
    let mut metadata = vec![];
    offset = 0;
    loop {
        let GeometryResponse::ArtifactPage {
            loops, next_offset, ..
        } = command(
            client,
            GeometryCommand::GetArtifactPage {
                session_id: session_id.clone(),
                artifact_id,
                kind: ArtifactPageKind::Loops,
                offset,
            },
        )
        .await
        else {
            panic!("expected loop page");
        };
        metadata.extend(loops);
        if let Some(next) = next_offset {
            offset = next;
        } else {
            break;
        }
    }
    let mut loops = vec![];
    let mut byte_count = 0;
    let artifact_summary = ArtifactSummary::Section {
        summary: summary.clone(),
    };
    for (descriptor, resource) in descriptors {
        let bytes = client
            .read_geometry_chunk(&resource, &descriptor, &artifact_summary)
            .await
            .unwrap();
        let ArtifactChunkMetadata::Section {
            metadata: descriptor,
        } = descriptor
        else {
            panic!("expected section chunk");
        };
        assert_eq!(descriptor.first_loop_ordinal, loops.len() as u32);
        let decoded = validate_section_chunk(
            &bytes,
            &descriptor,
            &summary,
            &session_id,
            artifact_id,
            descriptor.chunk_index,
        )
        .unwrap();
        for index in 0..descriptor.loop_count as usize {
            let start = decoded.loop_offsets.get(index).unwrap() as usize;
            let end = decoded.loop_offsets.get(index + 1).unwrap() as usize;
            let points = (start..end)
                .map(|i| decoded.points_relative_mm.get(i).unwrap())
                .collect();
            let row = metadata[loops.len()].clone();
            assert_eq!(row.ordinal, loops.len() as u32);
            loops.push((row, points));
        }
        byte_count += bytes.len() as u32;
    }
    assert_eq!(loops.len() as u32, summary.total_loop_count);
    assert_eq!(byte_count, summary.total_bytes);
    (summary, loops)
}
fn area(points: &[[f64; 3]], frame: PlaneFrameMm) -> f64 {
    let dot = |a: [f64; 3], b: [f64; 3]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
    points
        .windows(2)
        .map(|p| {
            dot(p[0], frame.x_axis) * dot(p[1], frame.y_axis)
                - dot(p[1], frame.x_axis) * dot(p[0], frame.y_axis)
        })
        .sum::<f64>()
        / 2.0
}

#[tokio::test]
async fn real_scene_reuse_pages_faces_and_final_removal() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let pid = client.pid();
    let initial = scene(&mut client).await;
    assert_eq!(initial.revision, SceneRevision::ZERO);
    assert_eq!(initial.occurrence_count, 0);
    let first = import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
    let definition = definitions(&mut client, &first).await.remove(0);
    assert_eq!(definition.face_count, 6);
    assert_box_enclosure(definition.bounds_mm);
    let face_table = faces(&mut client, &definition).await;
    assert_eq!(face_table.len(), 6);
    let hashes = mesh(&mut client, &definition).await;
    let GeometryResponse::ArtifactPage {
        summary: retained_summary,
        chunks: retained_chunks,
        resources: retained_resources,
        ..
    } = command(
        &mut client,
        GeometryCommand::GetArtifactPage {
            session_id: first.session_id.clone(),
            artifact_id: mesh_artifact(&definition),
            kind: ArtifactPageKind::Chunks,
            offset: 0,
        },
    )
    .await
    else {
        panic!("expected immutable mesh descriptors");
    };
    assert_eq!(retained_resources.len(), retained_chunks.len());
    let retained_bytes = client
        .read_geometry_chunk(
            &retained_resources[0],
            &retained_chunks[0],
            &retained_summary,
        )
        .await
        .unwrap();
    let pose = RigidPoseMm {
        translation_mm: [80.0, 0.0, 0.0],
        rotation_xyzw: [
            0.0,
            0.0,
            std::f64::consts::FRAC_1_SQRT_2,
            std::f64::consts::FRAC_1_SQRT_2,
        ],
    };
    let mut summary = import(&mut client, "box-mm.step", pose).await;
    assert_eq!(summary.definition_count, 1);
    assert_eq!(summary.occurrence_count, 2);
    assert_eq!(summary.unique_mesh_bytes, first.unique_mesh_bytes);
    assert_eq!(
        mesh_artifact(&definitions(&mut client, &summary).await[0]),
        mesh_artifact(&definition)
    );
    for index in 2..128 {
        let pose = RigidPoseMm {
            translation_mm: [index as f64 * 40.0, 0.0, 0.0],
            ..RigidPoseMm::IDENTITY
        };
        let GeometryResponse::SceneChanged { summary: changed } = command(
            &mut client,
            GeometryCommand::AddInstance {
                session_id: summary.session_id.clone(),
                base_revision: summary.revision,
                definition_id: definition.definition_id.clone(),
                pose,
            },
        )
        .await
        else {
            panic!("expected repeated instance");
        };
        summary = changed;
    }
    assert_eq!(summary.occurrence_count, 128);
    assert_eq!(summary.unique_mesh_bytes, first.unique_mesh_bytes);
    assert_eq!(mesh(&mut client, &definition).await, hashes);
    expect_error(
        command(
            &mut client,
            GeometryCommand::GetScenePage {
                session_id: summary.session_id.clone(),
                revision: first.revision,
                kind: ScenePageKind::Occurrences,
                offset: 0,
            },
        )
        .await,
        GeometryErrorCode::StaleRevision,
    );
    let records = occurrences(&mut client, &summary).await;
    assert_eq!(records.len(), 128);
    let reference = FaceRef {
        session_id: summary.session_id.clone(),
        scene_revision: summary.revision,
        occurrence_id: records[0].occurrence_id,
        definition_id: definition.definition_id.clone(),
        face_id: face_table[0].face_id.clone(),
    };
    let GeometryResponse::FaceInspection { inspection } = command(
        &mut client,
        GeometryCommand::InspectFace {
            reference: reference.clone(),
        },
    )
    .await
    else {
        panic!("expected native face");
    };
    assert_eq!(inspection.face.face_id, reference.face_id);
    assert_eq!(inspection.provenance, definition.provenance);
    let other_ref = FaceRef {
        occurrence_id: records[1].occurrence_id,
        ..reference.clone()
    };
    let GeometryResponse::FaceInspection { inspection: other } = command(
        &mut client,
        GeometryCommand::InspectFace {
            reference: other_ref,
        },
    )
    .await
    else {
        panic!("expected repeated face");
    };
    assert_eq!(inspection.face, other.face);
    assert_ne!(
        inspection.reference.occurrence_id,
        other.reference.occurrence_id
    );
    assert_ne!(inspection.pose, other.pose);
    let session = summary.session_id.clone();
    assert!(matches!(
        command(
            &mut client,
            GeometryCommand::ReleaseArtifact {
                session_id: session.clone(),
                artifact_id: mesh_artifact(&definition)
            }
        )
        .await,
        GeometryResponse::Released {}
    ));
    // Releasing the consumer lease cannot free the still-live definition's mesh.
    assert_eq!(mesh(&mut client, &definition).await, hashes);
    for occurrence in records {
        summary = remove(&mut client, occurrence.occurrence_id).await;
    }
    assert_eq!(summary.definition_count, 0);
    assert_eq!(summary.occurrence_count, 0);
    assert_eq!(summary.unique_mesh_bytes, 0);
    assert_eq!(summary.bounds_mm, None);
    // The final removal is still undoable; replacement explicitly releases history pins.
    summary = discard_project_history(&mut client).await;
    expect_error(
        command(
            &mut client,
            GeometryCommand::GetArtifactPage {
                session_id: session.clone(),
                artifact_id: mesh_artifact(&definition),
                kind: ArtifactPageKind::Chunks,
                offset: 0,
            },
        )
        .await,
        GeometryErrorCode::UnknownHandle,
    );
    // Session-local pages expire, but an accepted operation's immutable output survives.
    assert_eq!(
        client
            .read_geometry_chunk(
                &retained_resources[0],
                &retained_chunks[0],
                &retained_summary,
            )
            .await
            .unwrap(),
        retained_bytes
    );
    client.ping().await.unwrap();
    assert!(matches!(
        command(
            &mut client,
            GeometryCommand::ReleaseArtifact {
                session_id: session.clone(),
                artifact_id: mesh_artifact(&definition)
            }
        )
        .await,
        GeometryResponse::Released {}
    ));
    expect_error(
        command(&mut client, GeometryCommand::InspectFace { reference }).await,
        GeometryErrorCode::StaleRevision,
    );
    expect_error(
        command(
            &mut client,
            GeometryCommand::AddInstance {
                session_id: session.clone(),
                base_revision: summary.revision,
                definition_id: definition.definition_id.clone(),
                pose: RigidPoseMm::IDENTITY,
            },
        )
        .await,
        GeometryErrorCode::UnknownHandle,
    );
    let reimported = import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
    let current = definitions(&mut client, &reimported).await.remove(0);
    assert_eq!(current.definition_id, definition.definition_id);
    assert_ne!(mesh_artifact(&current), mesh_artifact(&definition));
    assert_eq!(faces(&mut client, &current).await, face_table);
    assert_eq!(mesh(&mut client, &current).await, hashes);
    assert_eq!(client.pid(), pid);
    client.shutdown().await.unwrap();
    let mut restarted = EngineClient::spawn(ENGINE).await.unwrap();
    assert_ne!(restarted.hello().session_id, session);
    let fresh = import(&mut restarted, "box-mm.step", RigidPoseMm::IDENTITY).await;
    let fresh_def = definitions(&mut restarted, &fresh).await.remove(0);
    assert_eq!(fresh_def.definition_id, definition.definition_id);
    assert_eq!(faces(&mut restarted, &fresh_def).await, face_table);
    expect_error(
        command(
            &mut restarted,
            GeometryCommand::GetScene {
                session_id: session,
            },
        )
        .await,
        GeometryErrorCode::StaleRevision,
    );
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_source_keeps_scene_pid_and_revision_and_units_are_native() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let before = import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
    let pid = client.pid();
    let id = start_import(
        &mut client,
        fixture("missing-units.step"),
        RigidPoseMm::IDENTITY,
    )
    .await;
    let failed = wait_job(&mut client, id).await;
    assert_eq!(failed.status, JobStatus::Failed);
    assert_eq!(
        geometry_job_error(failed),
        GeometryErrorCode::UnsupportedUnits
    );
    assert_eq!(scene(&mut client).await, before);
    let source = fixture("does-not-exist.step");
    let id = start_import(&mut client, source, RigidPoseMm::IDENTITY).await;
    assert_eq!(
        geometry_job_error(wait_job(&mut client, id).await),
        GeometryErrorCode::SourceIo
    );
    assert_eq!(scene(&mut client).await, before);
    let after = import(&mut client, "box-inch.step", RigidPoseMm::IDENTITY).await;
    assert_eq!(after.definition_count, 2);
    let defs = definitions(&mut client, &after).await;
    for definition in &defs {
        assert_box_enclosure(definition.bounds_mm);
    }
    // Import boxes enclose the source; actual native cuts check physical mm.
    // Both original unit declarations describe the same 20x10x8 mm box.
    for axis in 0..3 {
        let mut normal = [0.0; 3];
        normal[axis] = 1.0;
        let plane = PlaneMm {
            origin_mm: [10.0, 5.0, 4.0],
            normal,
        };
        let job = section(&mut client, plane).await;
        assert_eq!(job.status, JobStatus::Completed, "{job:?}");
        let Some(JobResult::Section { artifact_id }) = job.result else {
            panic!("native box cut")
        };
        let (_, loops) = section_loops(&mut client, artifact_id).await;
        assert_eq!(loops.len(), 2);
        for (_, points) in loops {
            for (coordinate, &half_size) in plane.origin_mm.iter().enumerate() {
                let minimum = points
                    .iter()
                    .map(|point| point[coordinate])
                    .fold(f64::INFINITY, f64::min);
                let maximum = points
                    .iter()
                    .map(|point| point[coordinate])
                    .fold(f64::NEG_INFINITY, f64::max);
                let half_extent = if coordinate == axis { 0.0 } else { half_size };
                assert!((minimum + half_extent).abs() < 1e-6);
                assert!((maximum - half_extent).abs() < 1e-6);
            }
        }
    }
    assert!(
        defs.iter()
            .any(|d| d.provenance.source_unit == SourceUnit::Inch)
    );
    assert_eq!(client.pid(), pid);
    client.ping().await.unwrap();
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_sections_preserve_hole_winding_and_domain_survival() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let before = import(&mut client, "through-hole.step", RigidPoseMm::IDENTITY).await;
    let job = section(
        &mut client,
        PlaneMm {
            origin_mm: [0.0, 0.0, 4.0],
            normal: [0.0, 0.0, 2.0],
        },
    )
    .await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let Some(JobResult::Section { artifact_id }) = job.result else {
        panic!("expected section artifact");
    };
    let (metadata, loops) = section_loops(&mut client, artifact_id).await;
    assert_eq!(metadata.revision, before.revision);
    assert_eq!(metadata.plane.normal, [0.0, 0.0, 1.0]);
    assert_eq!(loops.len(), 2);
    assert!(!loops[0].0.is_hole);
    assert!(loops[1].0.is_hole);
    assert_eq!(loops[0].0.occurrence_id, loops[1].0.occurrence_id);
    let areas: Vec<_> = loops.iter().map(|(_, p)| area(p, metadata.frame)).collect();
    assert!(areas[0] > 0.0);
    assert!(areas[1] < 0.0);
    let expected = 400.0 - 9.0 * std::f64::consts::PI;
    let tolerance = (80.0 + 6.0 * std::f64::consts::PI) * SECTION_SAMPLING_TOLERANCE_MM
        + std::f64::consts::PI * SECTION_SAMPLING_TOLERANCE_MM.powi(2);
    assert!((areas.iter().sum::<f64>() - expected).abs() <= tolerance);
    for (_, points) in &loops {
        for point in points {
            assert!(point[2].abs() <= SECTION_PLANE_TOLERANCE_MM);
        }
    }
    let empty = section(
        &mut client,
        PlaneMm {
            origin_mm: [0.0, 0.0, 40.0],
            normal: [0.0, 0.0, 1.0],
        },
    )
    .await;
    let Some(JobResult::Section { artifact_id }) = empty.result else {
        panic!("expected empty section artifact");
    };
    let (empty, loops) = section_loops(&mut client, artifact_id).await;
    assert!(loops.is_empty());
    assert_eq!(empty.chunk_count, 0);
    assert_eq!(empty.total_bytes, 0);
    let tangent = section(
        &mut client,
        PlaneMm {
            origin_mm: [0.0; 3],
            normal: [0.0, 0.0, 1.0],
        },
    )
    .await;
    assert_eq!(tangent.status, JobStatus::Failed);
    // The native graph has no certified critical/coplanar incidence here.
    // Preserve that unresolved category through the job failure boundary.
    assert_eq!(
        geometry_job_error(tangent),
        GeometryErrorCode::AnalysisIndeterminate
    );
    client.ping().await.unwrap();
    assert_eq!(scene(&mut client).await, before);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn multi_part_world_sections_and_large_origin_preserve_unique_meshes() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
    let second = import(
        &mut client,
        "cylinder.step",
        RigidPoseMm {
            translation_mm: [40.0, 0.0, 0.0],
            ..RigidPoseMm::IDENTITY
        },
    )
    .await;
    let defs = definitions(&mut client, &second).await;
    let box_def = defs.iter().find(|d| d.face_count == 6).unwrap();
    let GeometryResponse::SceneChanged { summary } = command(
        &mut client,
        GeometryCommand::AddInstance {
            session_id: second.session_id.clone(),
            base_revision: second.revision,
            definition_id: box_def.definition_id.clone(),
            pose: RigidPoseMm {
                translation_mm: [80.0, 0.0, 0.0],
                rotation_xyzw: [
                    0.0,
                    0.0,
                    std::f64::consts::FRAC_1_SQRT_2,
                    std::f64::consts::FRAC_1_SQRT_2,
                ],
            },
        },
    )
    .await
    else {
        panic!("expected third occurrence");
    };
    assert_eq!(summary.definition_count, 2);
    assert_eq!(summary.occurrence_count, 3);
    let records = occurrences(&mut client, &summary).await;
    let mut original_hashes = vec![];
    for d in &defs {
        original_hashes.push(mesh(&mut client, d).await);
    }
    let job = section(
        &mut client,
        PlaneMm {
            origin_mm: [0.0, 0.0, 4.0],
            normal: [0.0, 0.0, 1.0],
        },
    )
    .await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let Some(JobResult::Section { artifact_id }) = job.result else {
        panic!("expected combined section");
    };
    let (metadata, loops) = section_loops(&mut client, artifact_id).await;
    assert_eq!(loops.len(), 3);
    for ((row, points), record) in loops.iter().zip(&records) {
        assert_eq!(row.occurrence_id, record.occurrence_id);
        assert_eq!(row.definition_id, record.definition_id);
        let measured = area(points, metadata.frame);
        let expected = if row.definition_id == box_def.definition_id {
            200.0
        } else {
            25.0 * std::f64::consts::PI
        };
        let perimeter = if row.definition_id == box_def.definition_id {
            60.0
        } else {
            10.0 * std::f64::consts::PI
        };
        assert!(
            (measured - expected).abs()
                <= perimeter * 0.005 + std::f64::consts::PI * 0.005f64.powi(2)
        );
    }
    for record in &records {
        let current = scene(&mut client).await;
        let mut pose = record.pose;
        pose.translation_mm = pose.translation_mm.map(|v| v + 1e9);
        let project_revision = project_revision(&client).await;
        assert!(matches!(
            command(
                &mut client,
                GeometryCommand::SetInstancePose {
                    session_id: current.session_id,
                    base_revision: current.revision,
                    project_revision,
                    occurrence_id: record.occurrence_id,
                    pose
                }
            )
            .await,
            GeometryResponse::SceneChanged { .. }
        ));
    }
    for (d, hashes) in defs.iter().zip(original_hashes) {
        assert_eq!(mesh(&mut client, d).await, hashes);
    }
    let job = section(
        &mut client,
        PlaneMm {
            origin_mm: [1e9, 1e9, 1e9 + 4.0],
            normal: [0.0, 0.0, 1.0],
        },
    )
    .await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let Some(JobResult::Section { artifact_id }) = job.result else {
        panic!("expected large-origin section");
    };
    let (large_metadata, large_loops) = section_loops(&mut client, artifact_id).await;
    assert_eq!(large_loops.len(), 3);
    assert_eq!(large_metadata.frame.origin_mm, [1e9, 1e9, 1e9 + 4.0]);
    // Sampling may choose a different seam or subdivision after translation.
    // Preserve the original 1e-4 mm position target against analytic source
    // boundaries, not corresponding vector indices from another sampled cut.
    for (row, points) in &large_loops {
        let original = loops
            .iter()
            .find(|(small, _)| small.occurrence_id == row.occurrence_id)
            .unwrap();
        assert_eq!(original.0.definition_id, row.definition_id);
        let record = records
            .iter()
            .find(|record| record.occurrence_id == row.occurrence_id)
            .unwrap();
        let is_box = row.definition_id == box_def.definition_id;
        for point in points {
            assert!(point[2].abs() < 1e-4, "translated section plane");
            if is_box {
                let (min, max) = if record.pose.translation_mm[0] == 0.0 {
                    ([0.0, 0.0], [20.0, 10.0])
                } else {
                    // The declared third occurrence is a 90-degree Z rotation.
                    assert_eq!(record.pose.translation_mm[0], 80.0);
                    ([70.0, 0.0], [80.0, 20.0])
                };
                let mut boundary_distance = f64::INFINITY;
                for (axis, &coordinate) in point[..2].iter().enumerate() {
                    assert!(coordinate >= min[axis] - 1e-4 && coordinate <= max[axis] + 1e-4);
                    boundary_distance = boundary_distance
                        .min((coordinate - min[axis]).abs())
                        .min((coordinate - max[axis]).abs());
                }
                assert!(boundary_distance < 1e-4, "translated box boundary");
            } else {
                assert!(
                    ((point[0] - 40.0).hypot(point[1]) - 5.0).abs() < 1e-4,
                    "translated cylinder radius"
                );
            }
        }
        let (expected, perimeter) = if is_box {
            (200.0, 60.0)
        } else {
            (25.0 * std::f64::consts::PI, 10.0 * std::f64::consts::PI)
        };
        assert!(
            (area(points, large_metadata.frame) - expected).abs()
                <= perimeter * 0.005 + std::f64::consts::PI * 0.005f64.powi(2)
        );
    }
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_queue_and_stale_publication_leave_committed_scene() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let before = import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
    let pid = client.pid();
    let job_id = start_import(
        &mut client,
        fixture("perforated-plate.step"),
        RigidPoseMm::IDENTITY,
    )
    .await;
    let started = Instant::now();
    client.rpc().cancel_operation(&job_id).await.unwrap();
    assert!(
        started.elapsed() <= Duration::from_millis(500),
        "cancel exchange was blocked by native work"
    );
    let cancelled = wait_job(&mut client, job_id).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled, "{cancelled:?}");
    assert_eq!(scene(&mut client).await, before);
    assert_eq!(client.pid(), pid);
    let job_id = start_import(
        &mut client,
        fixture("perforated-plate.step"),
        RigidPoseMm::IDENTITY,
    )
    .await;
    let GeometryResponse::OperationAccepted {
        operation: queued_section,
    } = command(
        &mut client,
        GeometryCommand::StartSection {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            plane: PlaneMm {
                origin_mm: [0.0, 0.0, 4.0],
                normal: [0.0, 0.0, 1.0],
            },
        },
    )
    .await
    else {
        panic!("section must be durably queued behind native import");
    };
    assert_eq!(queued_section.status, JobStatus::Queued);
    assert_ne!(queued_section.name, job_id);
    let occurrence = occurrences(&mut client, &before).await.remove(0);
    let started = Instant::now();
    let project_revision = project_revision(&client).await;
    let GeometryResponse::SceneChanged { summary: moved } = command(
        &mut client,
        GeometryCommand::SetInstancePose {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            project_revision,
            occurrence_id: occurrence.occurrence_id,
            pose: RigidPoseMm {
                translation_mm: [10.0, 0.0, 0.0],
                ..RigidPoseMm::IDENTITY
            },
        },
    )
    .await
    else {
        panic!("pose command must remain responsive");
    };
    assert!(
        started.elapsed() <= Duration::from_millis(500),
        "pose exchange was blocked by native work"
    );
    let stale_job = wait_job(&mut client, job_id).await;
    assert_eq!(stale_job.status, JobStatus::Failed, "{stale_job:?}");
    assert_eq!(
        geometry_job_error(stale_job),
        GeometryErrorCode::StaleRevision
    );
    let stale_section = wait_job(&mut client, queued_section.name).await;
    assert_eq!(stale_section.status, JobStatus::Failed, "{stale_section:?}");
    assert!(stale_section.outputs.is_empty());
    assert_eq!(
        geometry_job_error(stale_section),
        GeometryErrorCode::StaleRevision
    );
    assert_eq!(scene(&mut client).await, moved);
    assert_eq!(client.pid(), pid);
    client.ping().await.unwrap();
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn twenty_remove_reimport_cycles_keep_live_scene_and_artifact_pins_bounded() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let mut stable = None;
    for _ in 0..20 {
        let summary = import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
        assert_eq!(summary.definition_count, 1);
        let definition = definitions(&mut client, &summary).await.remove(0);
        if let Some(id) = &stable {
            assert_eq!(&definition.definition_id, id);
        } else {
            stable = Some(definition.definition_id.clone());
        }
        let occurrence = occurrences(&mut client, &summary).await.remove(0);
        assert!(matches!(
            command(
                &mut client,
                GeometryCommand::ReleaseArtifact {
                    session_id: summary.session_id,
                    artifact_id: mesh_artifact(&definition)
                }
            )
            .await,
            GeometryResponse::Released {}
        ));
        let empty = remove(&mut client, occurrence.occurrence_id).await;
        assert_eq!(empty.unique_mesh_bytes, 0);
        assert_eq!(empty.definition_count, 0);
        let empty = discard_project_history(&mut client).await;
        expect_error(
            command(
                &mut client,
                GeometryCommand::GetArtifactPage {
                    session_id: empty.session_id,
                    artifact_id: mesh_artifact(&definition),
                    kind: ArtifactPageKind::Chunks,
                    offset: 0,
                },
            )
            .await,
            GeometryErrorCode::UnknownHandle,
        );
    }
    client.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn native_source_paths_preserve_non_utf8_bytes_and_reject_nonregular_handles() {
    use std::os::unix::ffi::OsStringExt;
    let directory =
        std::env::temp_dir().join(format!("spiling-engine-{}", SessionId::new().as_str()));
    std::fs::create_dir(&directory).unwrap();
    let filename = std::ffi::OsString::from_vec(b"part-\xff.step".to_vec());
    let source = directory.join(filename);
    let original =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/geometry/box-mm.step");
    std::fs::copy(&original, &source).unwrap();
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let job = start_import(
        &mut client,
        NativePath::from_os_str(source.as_os_str()).unwrap(),
        RigidPoseMm::IDENTITY,
    )
    .await;
    assert_eq!(
        wait_job(&mut client, job).await.status,
        JobStatus::Completed
    );
    let summary = scene(&mut client).await;
    let definition = definitions(&mut client, &summary).await.remove(0);
    assert!(
        definition
            .provenance
            .source_hash
            .matches_bytes(&std::fs::read(&original).unwrap())
    );
    assert_eq!(definition.provenance.source_name, "part-�.step");
    let job = start_import(
        &mut client,
        NativePath::from_os_str(directory.as_os_str()).unwrap(),
        RigidPoseMm::IDENTITY,
    )
    .await;
    assert_eq!(
        geometry_job_error(wait_job(&mut client, job).await),
        GeometryErrorCode::SourceIo
    );
    assert_eq!(scene(&mut client).await, summary);
    client.shutdown().await.unwrap();
    std::fs::remove_file(source).unwrap();
    std::fs::remove_dir(directory).unwrap();
}

#[tokio::test]
async fn frozen_plate_transfers_real_bounded_chunks_and_releases_the_lease() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let operation = start_import(
        &mut client,
        fixture("perforated-plate.step"),
        RigidPoseMm::IDENTITY,
    )
    .await;
    let job = wait_job(&mut client, operation).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    let Some(JobResult::Scene { summary }) = job.result else {
        panic!("expected plate import scene result");
    };
    let definition = definitions(&mut client, &summary).await.remove(0);
    let hashes = mesh(&mut client, &definition).await;
    assert!(summary.unique_mesh_bytes > 0);
    assert!(summary.unique_mesh_bytes <= MAX_SCENE_MESH_BYTES);
    assert!(!hashes.is_empty());
    let occurrence = occurrences(&mut client, &summary).await.remove(0);
    // Replacement releases native/history pins; the consumer lease still owns packed bytes.
    let empty = remove(&mut client, occurrence.occurrence_id).await;
    assert_eq!(empty.definition_count, 0);
    let empty = discard_project_history(&mut client).await;
    assert_eq!(mesh(&mut client, &definition).await, hashes);
    assert!(matches!(
        command(
            &mut client,
            GeometryCommand::ReleaseArtifact {
                session_id: empty.session_id.clone(),
                artifact_id: mesh_artifact(&definition)
            }
        )
        .await,
        GeometryResponse::Released {}
    ));
    expect_error(
        command(
            &mut client,
            GeometryCommand::GetArtifactPage {
                session_id: empty.session_id,
                artifact_id: mesh_artifact(&definition),
                kind: ArtifactPageKind::Chunks,
                offset: 0,
            },
        )
        .await,
        GeometryErrorCode::UnknownHandle,
    );
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelling_plate_display_work_reports_progress_and_preserves_existing_scene() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let before = import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
    let revision = project_revision(&client).await;
    let operation = start_import(
        &mut client,
        fixture("perforated-plate.step"),
        RigidPoseMm::IDENTITY,
    )
    .await;
    let mut progress = client
        .rpc()
        .watch_native_operation(operation.clone())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(70), async {
        loop {
            let job = progress.next().await.unwrap();
            assert!(
                !job.status.is_terminal(),
                "display work must report progress before publication: {job:?}"
            );
            if job.stage.starts_with("display_preparing_edges_faces_")
                || job.stage.starts_with("display_tessellating_faces_")
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    drop(progress);
    client.rpc().cancel_operation(&operation).await.unwrap();
    let started = Instant::now();
    let cancelled = wait_job_with_timeout(&mut client, operation, Duration::from_secs(5)).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled, "{cancelled:?}");
    assert!(cancelled.outputs.is_empty());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(scene(&mut client).await, before);
    assert_eq!(project_revision(&client).await, revision);
    let definition = definitions(&mut client, &before).await.remove(0);
    assert!(!mesh(&mut client, &definition).await.is_empty());
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_analytic_torus_section_preserves_annulus_after_lifted_chart_import() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let before = import(
        &mut client,
        "../manufacturing/native/source-ring-torus.step",
        RigidPoseMm::IDENTITY,
    )
    .await;
    let revision = project_revision(&client).await;
    let definition = definitions(&mut client, &before).await.remove(0);
    assert_eq!(definition.face_count, 16);
    assert!(
        definition
            .provenance
            .source_hash
            .matches_bytes(include_bytes!(
                "../../../fixtures/manufacturing/native/source-ring-torus.step"
            ))
    );
    let occurrence = occurrences(&mut client, &before).await.remove(0);
    for height in [1.0, 0.0] {
        let completed = section(
            &mut client,
            PlaneMm {
                origin_mm: [0.0, 0.0, height],
                normal: [0.0, 0.0, 1.0],
            },
        )
        .await;
        assert_eq!(completed.status, JobStatus::Completed, "{completed:?}");
        let Some(JobResult::Section { artifact_id }) = completed.result else {
            panic!("expected native section artifact");
        };
        let (metadata, loops) = section_loops(&mut client, artifact_id).await;
        assert_eq!(metadata.revision, before.revision);
        assert_eq!(loops.len(), 2);
        assert_eq!(
            loops
                .iter()
                .filter(|(boundary, _)| boundary.is_hole)
                .count(),
            1
        );
        let radial = (4.0_f64 - height * height).sqrt();
        let error = metadata.sampling_tolerance_mm + metadata.boolean_tolerance_mm;
        let mut measured_area = 0.0;
        for (boundary, points) in &loops {
            assert_eq!(boundary.definition_id, definition.definition_id);
            assert_eq!(boundary.occurrence_id, occurrence.occurrence_id);
            assert_eq!(points.first(), points.last());
            let signed = area(points, metadata.frame);
            assert_eq!(signed < 0.0, boundary.is_hole);
            measured_area += signed;
            let expected_radius = if boundary.is_hole {
                5.0 - radial
            } else {
                5.0 + radial
            };
            for point in points {
                let world: [f64; 3] =
                    std::array::from_fn(|axis| point[axis] + metadata.plane.origin_mm[axis]);
                assert!((world[0].hypot(world[1]) - expected_radius).abs() <= error);
                assert!((world[2] - height).abs() <= error);
            }
        }
        assert!(
            (measured_area - 20.0 * std::f64::consts::PI * radial).abs()
                <= 20.0 * std::f64::consts::PI * error + 2.0 * std::f64::consts::PI * error.powi(2)
        );
        assert_eq!(scene(&mut client).await, before);
        assert_eq!(project_revision(&client).await, revision);
    }
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_rational_torus_near_terminal_section_retains_hole_and_refuses_critical_cut() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let before = import(
        &mut client,
        "../manufacturing/native/source-nurbs-torus.step",
        RigidPoseMm::IDENTITY,
    )
    .await;
    let revision = project_revision(&client).await;
    let height = 1.99901_f64;
    let completed = section(
        &mut client,
        PlaneMm {
            origin_mm: [0.0, 0.0, height],
            normal: [0.0, 0.0, 1.0],
        },
    )
    .await;
    assert_eq!(completed.status, JobStatus::Completed, "{completed:?}");
    let Some(JobResult::Section { artifact_id }) = completed.result else {
        panic!("expected native section artifact");
    };
    let (metadata, loops) = section_loops(&mut client, artifact_id).await;
    assert_eq!(metadata.revision, before.revision);
    assert_eq!(loops.len(), 2);
    assert_eq!(
        loops
            .iter()
            .filter(|(boundary, _)| boundary.is_hole)
            .count(),
        1
    );
    let expected_area = 24.0 * std::f64::consts::PI * (4.0 - height.powi(2)).sqrt();
    let mut measured_area = 0.0;
    for (boundary, points) in &loops {
        assert_eq!(points.first(), points.last());
        let signed = area(points, metadata.frame);
        assert_eq!(signed < 0.0, boundary.is_hole);
        measured_area += signed;
    }
    let error = metadata.sampling_tolerance_mm + metadata.boolean_tolerance_mm;
    assert!(
        (measured_area - expected_area).abs()
            <= 24.0 * std::f64::consts::PI * error + 2.0 * std::f64::consts::PI * error.powi(2)
    );
    let critical = section(
        &mut client,
        PlaneMm {
            origin_mm: [0.0, 0.0, 2.0],
            normal: [0.0, 0.0, 1.0],
        },
    )
    .await;
    assert_eq!(critical.status, JobStatus::Failed, "{critical:?}");
    assert!(critical.outputs.is_empty());
    assert_eq!(
        geometry_job_error(critical),
        GeometryErrorCode::AnalysisIndeterminate
    );
    assert_eq!(scene(&mut client).await, before);
    assert_eq!(project_revision(&client).await, revision);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_hole_section_preserves_winding_and_cancellation_keeps_scene() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    // 1. Live cancellation of a running section on the heavy perforated plate keeps scene & PID intact.
    let heavy = import(&mut client, "perforated-plate.step", RigidPoseMm::IDENTITY).await;
    let heavy_rev = project_revision(&client).await;
    let pid = client.pid();
    let GeometryResponse::OperationAccepted { operation } = command(
        &mut client,
        GeometryCommand::StartSection {
            session_id: heavy.session_id.clone(),
            base_revision: heavy.revision,
            plane: PlaneMm {
                origin_mm: [0.0, 0.0, 10.0],
                normal: [0.0, 0.0, 1.0],
            },
        },
    )
    .await
    else {
        panic!("expected plate section job");
    };
    let started = Instant::now();
    loop {
        let current = client.native_operation(&operation.name).await.unwrap();
        if current.status == JobStatus::Running {
            break;
        }
        assert!(!current.status.is_terminal(), "{current:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let started = Instant::now();
    client
        .rpc()
        .cancel_operation(&operation.name)
        .await
        .unwrap();
    let cancelled =
        wait_job_with_timeout(&mut client, operation.name, Duration::from_secs(5)).await;
    assert_eq!(cancelled.status, JobStatus::Cancelled, "{cancelled:?}");
    assert!(cancelled.outputs.is_empty());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(scene(&mut client).await, heavy);
    assert_eq!(project_revision(&client).await, heavy_rev);
    assert_eq!(client.pid(), pid);
    client.ping().await.unwrap();
    client.shutdown().await.unwrap();

    // 2. Complete hole section preserves signed outer/hole loop winding, closure, and revision.
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let before = import(&mut client, "through-hole.step", RigidPoseMm::IDENTITY).await;
    let revision = project_revision(&client).await;
    let GeometryResponse::OperationAccepted { operation } = command(
        &mut client,
        GeometryCommand::StartSection {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            plane: PlaneMm {
                origin_mm: [0.0, 0.0, 4.0],
                normal: [0.0, 0.0, 1.0],
            },
        },
    )
    .await
    else {
        panic!("expected hole section job");
    };
    let completed =
        wait_job_with_timeout(&mut client, operation.name, Duration::from_secs(30)).await;
    assert_eq!(completed.status, JobStatus::Completed, "{completed:?}");
    let Some(JobResult::Section { artifact_id }) = completed.result else {
        panic!("expected hole section artifact");
    };
    let (metadata, loops) = section_loops(&mut client, artifact_id).await;
    assert_eq!(metadata.revision, before.revision);
    assert_eq!(loops.len(), 2);
    assert_eq!(
        loops
            .iter()
            .filter(|(boundary, _)| boundary.is_hole)
            .count(),
        1
    );
    for (boundary, points) in &loops {
        assert_eq!(points.first(), points.last());
        let signed = area(points, metadata.frame);
        assert!(if boundary.is_hole {
            signed < 0.0
        } else {
            signed > 0.0
        });
    }
    assert_eq!(scene(&mut client).await, before);
    assert_eq!(project_revision(&client).await, revision);
    client.shutdown().await.unwrap();
}

#[tokio::test]
#[ignore = "oversized geometry stress; run node tools/run.mjs test:geometry-stress"]
async fn native_perforated_plate_stress_section_preserves_all_512_holes() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let before = import(&mut client, "perforated-plate.step", RigidPoseMm::IDENTITY).await;
    let revision = project_revision(&client).await;
    let GeometryResponse::OperationAccepted { operation } = command(
        &mut client,
        GeometryCommand::StartSection {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            plane: PlaneMm {
                origin_mm: [0.0, 0.0, 10.0],
                normal: [0.0, 0.0, 1.0],
            },
        },
    )
    .await
    else {
        panic!("expected plate section job");
    };
    let completed =
        wait_job_with_timeout(&mut client, operation.name, Duration::from_secs(300)).await;
    assert_eq!(completed.status, JobStatus::Completed, "{completed:?}");
    let Some(JobResult::Section { artifact_id }) = completed.result else {
        panic!("expected plate section artifact");
    };
    let (metadata, loops) = section_loops(&mut client, artifact_id).await;
    assert_eq!(metadata.revision, before.revision);
    assert_eq!(loops.len(), 513);
    assert_eq!(
        loops
            .iter()
            .filter(|(boundary, _)| boundary.is_hole)
            .count(),
        512
    );
    for (boundary, points) in &loops {
        assert_eq!(points.first(), points.last());
        let signed = area(points, metadata.frame);
        assert!(if boundary.is_hole {
            signed < 0.0
        } else {
            signed > 0.0
        });
    }
    assert_eq!(scene(&mut client).await, before);
    assert_eq!(project_revision(&client).await, revision);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn terminal_execution_eviction_preserves_operations_without_retaining_session_artifact_leases()
 {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let session_id = client.hello().session_id.clone();
    let mut first = None;
    for _ in 0..MAX_TERMINAL_JOBS + 1 {
        let job = section(
            &mut client,
            PlaneMm {
                origin_mm: [0.0; 3],
                normal: [0.0, 0.0, 1.0],
            },
        )
        .await;
        assert_eq!(job.status, JobStatus::Completed);
        if first.is_none() {
            first = Some(job.name.clone());
        }
        let Some(JobResult::Section { artifact_id }) = job.result else {
            panic!("expected empty scene section");
        };
        assert!(matches!(
            command(
                &mut client,
                GeometryCommand::ReleaseArtifact {
                    session_id: session_id.clone(),
                    artifact_id
                }
            )
            .await,
            GeometryResponse::Released {}
        ));
        expect_error(
            command(
                &mut client,
                GeometryCommand::GetArtifactPage {
                    session_id: session_id.clone(),
                    artifact_id,
                    kind: ArtifactPageKind::Chunks,
                    offset: 0,
                },
            )
            .await,
            GeometryErrorCode::UnknownHandle,
        );
    }
    // Native execution correlation eviction must not erase durable Operations.
    let oldest = client.native_operation(&first.unwrap()).await.unwrap();
    assert_eq!(oldest.status, JobStatus::Completed);
    assert!(oldest.error.is_none());
    assert!(matches!(oldest.result, Some(JobResult::Section { .. })));
    client.ping().await.unwrap();
    client.shutdown().await.unwrap();
}

async fn set_bed_intent(
    client: &mut EngineClient,
    captured: &SceneSummary,
) -> spiling_contracts::manufacturing::ManufacturingIntent {
    use spiling_contracts::manufacturing::{
        ManufacturingCommand, ManufacturingResponse, decode_intent,
    };
    let intent = decode_intent(include_bytes!(
        "../../../fixtures/manufacturing/solid-fill.intent.json"
    ))
    .unwrap();
    assert!(intent.hardware.is_none(), "centre on the envelope");
    assert!(matches!(
        client
            .manufacturing(ManufacturingCommand::SetIntent {
                layout_id: captured.layout_id.clone(),
                session_id: captured.session_id.clone(),
                base_revision: project_revision(client).await,
                intent: intent.clone().into(),
            })
            .await
            .unwrap(),
        ManufacturingResponse::Status { .. }
    ));
    intent
}

#[tokio::test]
async fn native_bed_contact_is_nonpenetrating_and_revision_bound() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let angle = std::f64::consts::PI / 6.0;
    let pose = RigidPoseMm {
        translation_mm: [30.0, 40.0, 50.0],
        rotation_xyzw: [0.0, (angle * 0.5).sin(), 0.0, (angle * 0.5).cos()],
    };
    let captured = import(&mut client, "cylinder.step", pose).await;
    let occurrence = occurrences(&mut client, &captured).await.remove(0);
    let intent = set_bed_intent(&mut client, &captured).await;
    let step = intent.printer.motion_resolution.z_mm;
    let envelope = intent.printer.build_envelope;

    // A stale project revision cannot place.
    let stale = client
        .place_on_bed(
            &captured,
            ProjectRevision(project_revision(&client).await.0 - 1),
            Some(occurrence.occurrence_id),
            true,
        )
        .await;
    assert!(matches!(
        stale,
        Err(spiling_engine_client::ClientError::Geometry(
            GeometryError {
                code: GeometryErrorCode::StaleRevision,
                ..
            }
        ))
    ));
    assert_eq!(scene(&mut client).await, captured, "stale placement moved");

    let revision = project_revision(&client).await;
    let (moved, placement) = client
        .place_on_bed(&captured, revision, Some(occurrence.occurrence_id), true)
        .await
        .unwrap();
    assert_eq!(placement.outcome, BedGroupOutcome::Centred);
    let placed = occurrences(&mut client, &moved).await.remove(0);
    assert_eq!(placed.pose.rotation_xyzw, pose.rotation_xyzw);
    // Independent analytic support: radius 5, source axial height [0,8].
    let true_minimum_z = placed.pose.translation_mm[2] - 5.0 * angle.sin();
    assert!(
        true_minimum_z >= 0.0,
        "native contact penetrates by {}",
        -true_minimum_z
    );
    assert!(
        true_minimum_z <= step,
        "gap {true_minimum_z} above one step"
    );
    let centre = |axis: usize| (envelope.min[axis] + envelope.max[axis]) * 0.5;
    assert!(
        (placed.pose.translation_mm[0] + 4.0 * angle.sin() - centre(0)).abs()
            <= SECTION_PLANE_TOLERANCE_MM
    );
    assert!((placed.pose.translation_mm[1] - centre(1)).abs() <= SECTION_PLANE_TOLERANCE_MM);

    // Already resting and admitted: nothing moves.
    let (unchanged, again) = client
        .place_on_bed(
            &moved,
            project_revision(&client).await,
            Some(occurrence.occurrence_id),
            false,
        )
        .await
        .unwrap();
    assert_eq!(again.outcome, BedGroupOutcome::Unchanged);
    assert_eq!(unchanged.revision, moved.revision);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn native_bed_contact_resolves_support_before_large_world_translation() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let pose = RigidPoseMm {
        translation_mm: [0.0, 0.0, 2.0_f64.powi(33)],
        rotation_xyzw: [0.6, 0.0, 0.0, 0.8],
    };
    let captured = import(&mut client, "box-mm.step", pose).await;
    let occurrence = occurrences(&mut client, &captured).await.remove(0);
    let intent = set_bed_intent(&mut client, &captured).await;
    let (moved, _) = client
        .place_on_bed(
            &captured,
            project_revision(&client).await,
            Some(occurrence.occurrence_id),
            true,
        )
        .await
        .unwrap();
    // This rotation gives Z = 0.96*Y + 0.28*Z for the [0,20]x[0,10]x[0,8]
    // source box, so the minimum is its origin, independently of the old pose.
    let placed = occurrences(&mut client, &moved).await.remove(0);
    assert_eq!(placed.pose.rotation_xyzw, pose.rotation_xyzw);
    assert!(placed.pose.translation_mm[2] >= 0.0);
    assert!(placed.pose.translation_mm[2] <= intent.printer.motion_resolution.z_mm);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn equivalent_world_planes_preserve_sections_for_accepted_near_unit_poses() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let pose = RigidPoseMm {
        translation_mm: [0.0; 3],
        rotation_xyzw: [0.3, 0.4, 0.5, 0.5_f64.sqrt()].map(|value| value * (1.0 + 5e-11)),
    };
    pose.validate().unwrap();
    let captured = import(&mut client, "box-mm.step", pose).await;
    let mut reference: Option<Vec<[f64; 3]>> = None;
    for origin_mm in [[0.0, 0.0, 4.0], [1e9, -1e9, 4.0]] {
        let operation = section(
            &mut client,
            PlaneMm {
                origin_mm,
                normal: [0.0, 0.0, 1.0],
            },
        )
        .await;
        assert_eq!(operation.status, JobStatus::Completed, "{operation:?}");
        let Some(JobResult::Section { artifact_id }) = operation.result else {
            panic!("expected a native world section");
        };
        let (summary, loops) = section_loops(&mut client, artifact_id).await;
        assert_eq!(loops.len(), 1);
        assert!(!loops[0].0.is_hole);
        let mut points = loops.into_iter().next().unwrap().1;
        // Packed section points are relative to the captured plane origin.
        // Compare physical cuts, not coordinates in different translated frames.
        for point in &mut points {
            for (coordinate, origin) in point.iter_mut().zip(summary.frame.origin_mm) {
                *coordinate += origin;
            }
        }
        if let Some(expected) = &reference {
            assert_eq!(points.len(), expected.len());
            for (actual, expected) in points.iter().zip(expected) {
                for axis in 0..3 {
                    assert!(
                        (actual[axis] - expected[axis]).abs() <= 2e-5,
                        "an in-plane origin shift changed the cut: {actual:?} != {expected:?}"
                    );
                }
            }
        } else {
            reference = Some(points);
        }
        assert_eq!(scene(&mut client).await, captured);
    }
    client.shutdown().await.unwrap();
}

// Verbose valid STEP tests byte capture/persistence, not complex-BREP scalability.
// Write in blocks so the test itself does not retain a second large source Vec.
fn verbose_step(path: &std::path::Path, tag: u8) {
    use std::io::Write;
    let source = include_bytes!("../../../fixtures/geometry/box-mm.step");
    let split = source.iter().position(|byte| *byte == b'\n').unwrap() + 1;
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(&source[..split]).unwrap();
    file.write_all(b"/* Original exporter metadata: ").unwrap();
    let block = [tag; 64 * 1024];
    for _ in 0..272 {
        file.write_all(&block).unwrap();
    }
    file.write_all(b" */\n").unwrap();
    file.write_all(&source[split..]).unwrap();
}

async fn project_operation(
    client: &mut EngineClient,
    request: ProjectCommand,
) -> NativeOperationView {
    let ProjectResponse::OperationAccepted { operation } = client.project(request).await.unwrap()
    else {
        panic!("expected asynchronous project operation");
    };
    let job = wait_job(client, operation.name).await;
    assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    job
}

#[tokio::test]
async fn source_capture_and_saved_return_exceed_retired_byte_quotas_without_remeshing() {
    let directory = tempfile::tempdir().unwrap();
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let mut paths = Vec::new();
    // Four unique captures also cross the former 64 MiB aggregate source quota.
    for index in 0..4 {
        let path = directory.path().join(format!("verbose-{index}.step"));
        verbose_step(&path, b'A' + index);
        let operation = start_import(
            &mut client,
            NativePath::from_os_str(path.as_os_str()).unwrap(),
            RigidPoseMm {
                translation_mm: [f64::from(index) * 40.0, 0.0, 0.0],
                ..RigidPoseMm::IDENTITY
            },
        )
        .await;
        let job = wait_job(&mut client, operation).await;
        assert_eq!(job.status, JobStatus::Completed, "{job:?}");
        paths.push(path);
    }
    let before = scene(&mut client).await;
    assert_eq!(before.definition_count, 4);
    let original = definitions(&mut client, &before).await;
    for definition in &original {
        assert_eq!(definition.face_count, 6);
        assert_box_enclosure(definition.bounds_mm);
        assert!(!mesh(&mut client, definition).await.is_empty());
    }
    let project = directory.path().join("verbose.spil");
    project_operation(
        &mut client,
        ProjectCommand::Save {
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            target: Some(NativePath::from_os_str(project.as_os_str()).unwrap()),
            copy_only: false,
        },
    )
    .await;
    for path in paths {
        std::fs::remove_file(path).unwrap();
    }
    project_operation(
        &mut client,
        ProjectCommand::Open {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: before.session_id.clone(),
            base_revision: before.revision,
            path: NativePath::from_os_str(project.as_os_str()).unwrap(),
            read_only: false,
            recover_previous: false,
            discard_changes: false,
        },
    )
    .await;
    let warm = scene(&mut client).await;
    assert_eq!(
        definitions(&mut client, &warm).await,
        original,
        "unchanged native definitions and packed display must be reused"
    );
    client.shutdown().await.unwrap();

    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let empty = scene(&mut client).await;
    project_operation(
        &mut client,
        ProjectCommand::Open {
            display: spiling_contracts::geometry::SourceDisplayDemand::Preview,
            session_id: empty.session_id,
            base_revision: empty.revision,
            path: NativePath::from_os_str(project.as_os_str()).unwrap(),
            read_only: false,
            recover_previous: false,
            discard_changes: false,
        },
    )
    .await;
    let cold = scene(&mut client).await;
    let restored = definitions(&mut client, &cold).await;
    assert_eq!(restored.len(), original.len());
    for (actual, expected) in restored.iter().zip(&original) {
        assert_eq!(actual.definition_id, expected.definition_id);
        assert_eq!(actual.provenance, expected.provenance);
        assert_eq!(actual.bounds_mm, expected.bounds_mm);
        assert!(!mesh(&mut client, actual).await.is_empty());
    }
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn source_without_a_solid_is_refused_clearly_and_leaves_the_scene() {
    // Exporters can write a valid STEP that only carries material and density
    // records, with no placed MANIFOLD_SOLID_BREP; there is nothing to print.
    let directory = tempfile::tempdir().unwrap();
    let mut client = EngineClient::spawn_command(
        tokio::process::Command::new(ENGINE),
        directory.path().join("ledger"),
    )
    .await
    .unwrap();
    let before = scene(&mut client).await;
    let template =
        String::from_utf8(include_bytes!("../../../fixtures/geometry/box-mm.step").to_vec())
            .unwrap();
    let header = &template[..template.find("DATA;").unwrap()];
    let path = directory.path().join("no-solid.step");
    std::fs::write(
        &path,
        format!("{header}DATA;\n#1=CARTESIAN_POINT('',(0.,0.,0.));\nENDSEC;\nEND-ISO-10303-21;\n"),
    )
    .unwrap();
    let operation = start_import(
        &mut client,
        NativePath::from_os_str(path.as_os_str()).unwrap(),
        RigidPoseMm::IDENTITY,
    )
    .await;
    let job = wait_job(&mut client, operation).await;
    assert_eq!(job.status, JobStatus::Failed, "{job:?}");
    assert!(job.outputs.is_empty());
    assert_eq!(
        geometry_job_error(job),
        GeometryErrorCode::UnsupportedGeometry
    );
    assert_eq!(scene(&mut client).await, before);
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_source_memory_refusal_preserves_scene_and_allows_following_work() {
    let directory = tempfile::tempdir().unwrap();
    let mut launch = tokio::process::Command::new(ENGINE);
    launch.env("SPILING_SOURCE_MEMORY_BYTES", (8 * 1024 * 1024).to_string());
    let mut client = EngineClient::spawn_command(launch, directory.path().join("ledger"))
        .await
        .unwrap();
    let before = import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
    let revision = project_revision(&client).await;
    let pid = client.pid();
    let path = directory.path().join("verbose.step");
    verbose_step(&path, b'Z');
    let operation = start_import(
        &mut client,
        NativePath::from_os_str(path.as_os_str()).unwrap(),
        RigidPoseMm::IDENTITY,
    )
    .await;
    let job = wait_job(&mut client, operation).await;
    assert_eq!(job.status, JobStatus::Failed, "{job:?}");
    assert!(job.outputs.is_empty());
    assert_eq!(geometry_job_error(job), GeometryErrorCode::ResourceLimit);
    assert_eq!(scene(&mut client).await, before);
    assert_eq!(project_revision(&client).await, revision);
    assert_eq!(client.pid(), pid);
    let after = import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
    assert_eq!(after.definition_count, 1);
    assert_eq!(after.occurrence_count, 2);
    client.ping().await.unwrap();
    client.shutdown().await.unwrap();
}

async fn mesh_profiles(
    client: &mut EngineClient,
    definition: &DefinitionRecord,
) -> std::collections::BTreeSet<String> {
    let session_id = client.hello().session_id.clone();
    let artifact_id = mesh_artifact(definition);
    let mut offset = 0;
    let mut profiles = std::collections::BTreeSet::new();
    loop {
        let GeometryResponse::ArtifactPage {
            chunks,
            next_offset,
            ..
        } = command(
            client,
            GeometryCommand::GetArtifactPage {
                session_id: session_id.clone(),
                artifact_id,
                kind: ArtifactPageKind::Chunks,
                offset,
            },
        )
        .await
        else {
            panic!("expected mesh page");
        };
        for chunk in chunks {
            let ArtifactChunkMetadata::Mesh { metadata } = chunk else {
                panic!("expected mesh metadata");
            };
            profiles.insert(serde_json::to_string(&metadata.mesh_profile).unwrap());
        }
        match next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }
    profiles
}

#[tokio::test]
async fn assembly_beyond_the_fine_scene_display_capacity_displays_every_part_coarser() {
    // Metre-unit copies of the analytic ring torus: each fine preview alone
    // is far larger than the whole unique-scene display capacity.
    let directory = tempfile::tempdir().unwrap();
    let original = include_str!("../../../fixtures/manufacturing/native/source-ring-torus.step");
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    const PARTS: usize = 2;
    for index in 0..PARTS {
        let path = directory.path().join(format!("ring-m-{index}.step"));
        let text = original
            .replace("SI_UNIT(.MILLI.,.METRE.)", "SI_UNIT($,.METRE.)")
            .replace("analysis-source.step", &format!("ring-m-{index}.step"));
        std::fs::write(&path, text).unwrap();
        let operation = start_import(
            &mut client,
            NativePath::from_os_str(path.as_os_str()).unwrap(),
            RigidPoseMm {
                translation_mm: [index as f64 * 20_000.0, 0.0, 0.0],
                ..RigidPoseMm::IDENTITY
            },
        )
        .await;
        let job = wait_job_with_timeout(&mut client, operation, Duration::from_secs(1800)).await;
        assert_eq!(job.status, JobStatus::Completed, "{job:?}");
    }
    let summary = scene(&mut client).await;
    assert!(summary.unique_mesh_bytes <= MAX_SCENE_MESH_BYTES);
    let records = definitions(&mut client, &summary).await;
    assert_eq!(records.len(), PARTS);
    for record in &records {
        // Every source face of every part is displayed.
        mesh(&mut client, record).await;
        let profiles = mesh_profiles(&mut client, record).await;
        assert_eq!(profiles.len(), 1, "{profiles:?}");
        assert!(
            !profiles.contains("\"mesh-tolerant-mm-0.05-v1\""),
            "{profiles:?}"
        );
        eprintln!("display profile {profiles:?}");
    }
    eprintln!("unique mesh bytes {}", summary.unique_mesh_bytes);
}

#[tokio::test]
async fn reload_definition_remaps_face_rules_and_undoes_atomically() {
    use spiling_contracts::manufacturing::{
        FaceRuleKind, ManufacturingCommand, ManufacturingResponse, SemanticFaceRule,
    };
    use spiling_contracts::project::{ProjectCommand, ProjectResponse};
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    let captured = import(&mut client, "box-mm.step", RigidPoseMm::IDENTITY).await;
    let occ = occurrences(&mut client, &captured).await.remove(0);
    let old_def_id = occ.definition_id.clone();

    // Find an upward-facing top planar face on v1 (box-mm.step) and attach IronTop.
    let face_page = match command(
        &mut client,
        GeometryCommand::GetFaceIndexPage {
            session_id: captured.session_id.clone(),
            definition_id: old_def_id.clone(),
            offset: 0,
        },
    )
    .await
    {
        GeometryResponse::FaceIndexPage { faces, .. } => faces,
        other => panic!("unexpected face page: {other:?}"),
    };
    let mut top_face_id = None;
    for row in &face_page {
        let GeometryResponse::FaceInspection { inspection } = command(
            &mut client,
            GeometryCommand::InspectFace {
                reference: FaceRef {
                    session_id: captured.session_id.clone(),
                    scene_revision: captured.revision,
                    occurrence_id: occ.occurrence_id,
                    definition_id: old_def_id.clone(),
                    face_id: row.face_id.clone(),
                },
            },
        )
        .await
        else {
            panic!("expected face inspection");
        };
        if let Some(AnalyticSurfaceDescription::Plane { normal, .. }) =
            inspection.face.geometry.analytic
        {
            let nz = if inspection.face.orientation {
                normal[2]
            } else {
                -normal[2]
            };
            if nz >= 0.995 {
                top_face_id = Some(row.face_id.clone());
                break;
            }
        }
    }
    let top_face_id = top_face_id.expect("box-mm.step must have a top face");

    let mut intent = set_bed_intent(&mut client, &captured).await;
    intent.recipe.face_rules = vec![SemanticFaceRule {
        occurrence_id: occ.occurrence_id,
        face_id: top_face_id.clone(),
        kind: FaceRuleKind::IronTop,
    }];
    assert!(matches!(
        client
            .manufacturing(ManufacturingCommand::SetIntent {
                layout_id: captured.layout_id.clone(),
                session_id: captured.session_id.clone(),
                base_revision: project_revision(&client).await,
                intent: intent.into(),
            })
            .await
            .unwrap(),
        ManufacturingResponse::Status { .. }
    ));

    // Create a distinct v2 STEP file (comment edited so source_hash & definition_id differ)
    // with identical faces so all 6 faces classify as Preserved.
    let dir = tempfile::tempdir().unwrap();
    let v2_path = dir.path().join("box-mm-v2.step");
    let v1_text = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/geometry/box-mm.step"),
    )
    .unwrap();
    std::fs::write(&v2_path, v1_text.replace("box-mm.step", "box-mm-v2.step")).unwrap();
    let v2_native = NativePath::from_os_str(v2_path.as_os_str()).unwrap();

    // 1. Preview-only reload returns correspondence diff without mutating scene/project.
    let pre_rev = project_revision(&client).await;
    let (preview_summary, preview_diff, preview_applied) = client
        .reload_definition(
            &captured,
            pre_rev,
            old_def_id.clone(),
            v2_native.clone(),
            ModelImportOptions::default(),
            SourceDisplayDemand::Preview,
            true,
            false,
        )
        .await
        .unwrap();
    assert!(!preview_applied);
    assert_eq!(preview_summary.revision, captured.revision);
    assert_eq!(project_revision(&client).await, pre_rev);
    assert_eq!(preview_diff.old_definition_id, old_def_id);
    assert_ne!(preview_diff.new_definition_id, old_def_id);
    assert_eq!(preview_diff.preserved_count, 6);
    assert_eq!(preview_diff.needs_confirm_count, 0);
    assert_eq!(preview_diff.removed_count, 0);

    // 2. Commit reload atomically swaps definition and preserves semantic face rule.
    let (reloaded_summary, reloaded_diff, applied) = client
        .reload_definition(
            &captured,
            pre_rev,
            old_def_id.clone(),
            v2_native,
            ModelImportOptions::default(),
            SourceDisplayDemand::Preview,
            false,
            false,
        )
        .await
        .unwrap();
    assert!(applied);
    assert!(reloaded_summary.revision.get() > captured.revision.get());
    assert_eq!(
        reloaded_diff.new_definition_id,
        preview_diff.new_definition_id
    );
    let new_occ = occurrences(&mut client, &reloaded_summary).await.remove(0);
    assert_eq!(new_occ.definition_id, reloaded_diff.new_definition_id);
    let ManufacturingResponse::Status {
        intent: Some(after_intent),
        ..
    } = client
        .manufacturing(ManufacturingCommand::Get {
            layout_id: reloaded_summary.layout_id.clone(),
            session_id: reloaded_summary.session_id.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("expected manufacturing status after reload");
    };
    assert_eq!(after_intent.recipe.face_rules.len(), 1);
    assert_eq!(
        after_intent.recipe.face_rules[0].kind,
        FaceRuleKind::IronTop
    );

    // 3. Single-step Undo restores v1 definition & face rules cleanly.
    assert!(matches!(
        client
            .project(ProjectCommand::Undo {
                session_id: reloaded_summary.session_id.clone(),
                base_revision: reloaded_summary.revision,
            })
            .await
            .unwrap(),
        ProjectResponse::SceneChanged { .. } | ProjectResponse::Status { .. }
    ));
    let undone_summary = scene(&mut client).await;
    let undone_occ = occurrences(&mut client, &undone_summary).await.remove(0);
    assert_eq!(undone_occ.definition_id, old_def_id);

    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn propose_orientations_and_apply_goal_end_to_end() {
    let mut client = EngineClient::spawn(ENGINE).await.unwrap();
    // box-mm.step is 20x12x8 mm; tilt 90 deg so it stands 20 mm tall along Z.
    let half = std::f64::consts::FRAC_PI_4;
    let tilted = RigidPoseMm {
        translation_mm: [40.0, 40.0, 20.0],
        rotation_xyzw: [0.0, half.sin(), 0.0, half.cos()],
    };
    let captured = import(&mut client, "box-mm.step", tilted).await;
    let occ = occurrences(&mut client, &captured).await.remove(0);
    set_bed_intent(&mut client, &captured).await;

    let rev = project_revision(&client).await;
    let (returned_occ, proposals) = client
        .propose_orientations(&captured, rev, occ.occurrence_id, Some([1.0, 0.0, 0.0]))
        .await
        .unwrap();
    assert_eq!(returned_occ, occ.occurrence_id);
    assert_eq!(proposals.len(), 4);
    let fastest = proposals
        .iter()
        .find(|p| p.goal == OrientationGoal::Fastest)
        .expect("Fastest proposal");
    assert!(fastest.fits_bed);
    assert!(
        (fastest.height_mm - 8.0).abs() < 0.25,
        "Fastest proposal must lay 20x12x8 box flat to 8 mm height, got {:.2}",
        fastest.height_mm
    );
    let strongest = proposals
        .iter()
        .find(|p| p.goal == OrientationGoal::StrongestLoadAxis)
        .expect("StrongestLoadAxis proposal");
    assert!(
        strongest.z_load_alignment.unwrap() < 0.05,
        "StrongestLoadAxis must place local +X load axis into XY plane, got {:?}",
        strongest.z_load_alignment
    );

    // Apply Fastest goal in one atomic bed-placement step.
    let (placed_summary, placement) = client
        .place_on_bed_with_goal(
            &captured,
            rev,
            Some(occ.occurrence_id),
            false,
            true,
            Some(OrientationGoal::Fastest),
            Some([1.0, 0.0, 0.0]),
        )
        .await
        .unwrap();
    assert!(placed_summary.revision.get() > captured.revision.get());
    assert_ne!(placement.outcome, BedGroupOutcome::DoesNotFit);
    let height = placement.placed_bounds_mm.max[2] - placement.placed_bounds_mm.min[2];
    assert!(
        (height - 8.0).abs() < 0.25,
        "applied Fastest goal must rest 8 mm tall on bed, got {height:.2} mm"
    );

    client.shutdown().await.unwrap();
}
