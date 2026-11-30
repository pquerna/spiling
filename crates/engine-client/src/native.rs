// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Checked domain adapters over the one authenticated gRPC connection.
use super::{ClientError, EngineClient, EngineRpc};
use prost::Message;
use spiling_contracts::{
    ArtifactView, MAX_CONTROL_BYTES,
    display::{validate_mesh_chunk, validate_section_chunk, validate_section_summary},
    geometry::{
        ArtifactChunkMetadata, ArtifactSummary, BedGroupPlacement, CadRevisionDiff, DefinitionId,
        FaceId, GeometryCommand, GeometryError, GeometryErrorCode, GeometryResponse, JobError,
        JobResult, MAX_GEOMETRY_CHUNK_BYTES, ModelImportOptions, NativePath, OccurrenceId,
        OrientationGoal, OrientationProposal, SceneSummary, SessionId, SourceDisplayDemand,
        SourceHash,
    },
    manufacturing::{
        DeliveryPackageDescriptor, MAX_DELIVERY_PACKAGE_BYTES, MAX_MANUFACTURING_BUNDLE_BYTES,
        MAX_REPLAY_DISPLAY_BYTES, ManufacturingArtifactRecord, ManufacturingBundle,
        ManufacturingCommand, ManufacturingError, ManufacturingErrorCode, ManufacturingResponse,
        ReplayDisplayDescriptor, decode_bundle_from, validate_replay_reader,
    },
    native::{self, GeometryCall, ManufacturingCall, NativeOperationView, ProjectCall},
    project::{ProjectCommand, ProjectResponse, ProjectRevision},
    rpc,
};
use uuid::Uuid;

fn domain_error(error: JobError) -> ClientError {
    match error {
        JobError::Geometry { error } => ClientError::Geometry(error),
        JobError::Library { error } => ClientError::Library(error),
        JobError::Project { error } => ClientError::Project(error),
        JobError::Manufacturing { error } => ClientError::Manufacturing(error),
    }
}
pub(crate) fn rpc_error(status: tonic::Status) -> ClientError {
    if status.details().is_empty() {
        return ClientError::Rpc(status);
    }
    match spiling_contracts::google::rpc::Status::decode(status.details()) {
        Ok(details)
            if details.code == status.code() as i32 && details.message == status.message() =>
        {
            match native::domain_error(&details) {
                Ok(error) => domain_error(error),
                Err(error) => ClientError::Protocol(error),
            }
        }
        Ok(_) => {
            ClientError::Protocol("structured RPC error disagrees with canonical status".into())
        }
        Err(error) => ClientError::Protocol(format!("invalid structured RPC error: {error}")),
    }
}
fn bounded<T: Message>(message: T) -> Result<T, ClientError> {
    if message.encoded_len() > MAX_CONTROL_BYTES as usize {
        return Err(ClientError::InvalidRequest(
            "native control exceeds limit".into(),
        ));
    }
    Ok(message)
}
fn corrupt_manufacturing(message: &str) -> ClientError {
    ManufacturingError::new(ManufacturingErrorCode::CorruptArtifact, message).into()
}
/// One checked, long-lived operation observation. Dropping it does not cancel work.
/// The gRPC stream is flow-controlled; no application progress queue is retained.
pub struct NativeOperationWatch {
    name: String,
    stream: tonic::Streaming<spiling_contracts::google::longrunning::Operation>,
    terminal: bool,
    rpc: EngineRpc,
}
impl NativeOperationWatch {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub async fn next(&mut self) -> Result<NativeOperationView, ClientError> {
        if self.terminal {
            return Err(ClientError::InvalidRequest(
                "native operation watch already completed".into(),
            ));
        }
        let operation = self
            .stream
            .message()
            .await
            .map_err(rpc_error)?
            .ok_or_else(|| {
                ClientError::Protocol(
                    "native operation watch ended before a terminal result".into(),
                )
            })?;
        if operation.name != self.name {
            return Err(ClientError::Protocol(
                "native operation watch name mismatch".into(),
            ));
        }
        let operation = self.rpc.resolve_operation(operation).await?;
        let view = native::native_operation_view(&operation).map_err(ClientError::Protocol)?;
        self.terminal = view.done;
        Ok(view)
    }
}

impl EngineRpc {
    /// Replace a terminal result published as a staged artifact with its
    /// checked complete content before the operation is interpreted.
    async fn resolve_operation(
        &self,
        mut operation: spiling_contracts::google::longrunning::Operation,
    ) -> Result<spiling_contracts::google::longrunning::Operation, ClientError> {
        let Some(artifact) =
            native::transfer::staged_native_result(&operation).map_err(ClientError::Protocol)?
        else {
            return Ok(operation);
        };
        let bytes = self
            .read_sized_artifact(
                &artifact.name,
                artifact.size_bytes,
                native::transfer::MAX_STAGED_BLOB_BYTES,
            )
            .await?;
        native::transfer::install_native_result(&mut operation, &artifact, bytes)
            .map_err(ClientError::Protocol)?;
        Ok(operation)
    }
    /// Stage a complete request through ByteStream when it would not fit one
    /// control frame; small requests travel inline.
    async fn stage_request<M: native::transfer::StagedMessage>(
        &self,
        message: M,
    ) -> Result<M, ClientError> {
        if !native::transfer::exceeds_control_frame(message.encoded_len()) {
            return Ok(message);
        }
        let bytes = message.encode_to_vec();
        drop(message);
        Ok(M::from_staged(self.upload_staged(bytes).await?))
    }
    /// Replace a staged reply with its checked complete downloaded message.
    async fn resolve_reply<M: native::transfer::StagedMessage>(
        &self,
        message: M,
    ) -> Result<M, ClientError> {
        let Some(blob) = message.staged().cloned() else {
            return Ok(message);
        };
        native::transfer::validate_staged_envelope(&message).map_err(ClientError::Protocol)?;
        let bytes = self.fetch_staged(&blob).await?;
        native::transfer::decode_staged(&blob, &bytes).map_err(ClientError::Protocol)
    }
    /// Subscribe immediately to the durable current state and subsequent updates.
    /// Establishment is bounded; observation remains live until terminal/error/drop.
    pub async fn watch_native_operation(
        &self,
        name: impl Into<String>,
    ) -> Result<NativeOperationWatch, ClientError> {
        let name = name.into();
        let stream =
            tokio::time::timeout(super::REQUEST_TIMEOUT, self.watch_operation(name.clone()))
                .await
                .map_err(|_| ClientError::Timeout)??;
        Ok(NativeOperationWatch {
            name,
            stream,
            terminal: false,
            rpc: self.clone(),
        })
    }

    pub async fn fetch_analysis_fields(
        &self,
        input: &SourceHash,
        revision: ProjectRevision,
        descriptor: &ArtifactView,
    ) -> Result<Vec<u8>, ClientError> {
        use spiling_contracts::analysis::{fields::AnalysisFields, mechanics::*};
        let limit = MAX_MECHANICAL_FIELD_BYTES as u64;
        let size =
            native::validate_artifact_view(descriptor, limit).map_err(ClientError::Protocol)?;
        if descriptor.media_type != ANALYSIS_FIELDS_MIME
            || descriptor.name.strip_prefix("artifacts/") != Some(descriptor.sha256.as_str())
        {
            return Err(ClientError::Protocol(
                "analysis descriptor identity/media mismatch".into(),
            ));
        }
        let bytes = self
            .read_bounded_artifact(&descriptor.name, size, &descriptor.sha256, limit)
            .await?;
        let fields = AnalysisFields::decode(&bytes)?;
        if &fields.summary.input_hash != input || fields.summary.captured_revision != revision {
            return Err(ClientError::Protocol(
                "analysis payload capture differs from operation".into(),
            ));
        }
        Ok(bytes)
    }
    /// Retrieve a bounded immutable engine report; never evaluate colors locally.
    pub async fn fetch_appearance_report(
        &self,
        record: &spiling_contracts::appearance::AppearanceReportRecord,
        descriptor: &ArtifactView,
    ) -> Result<spiling_contracts::appearance::AppearanceReport, ClientError> {
        record.validate()?;
        let limit = spiling_contracts::appearance::MAX_APPEARANCE_REPORT_BYTES as u64;
        let size =
            native::validate_artifact_view(descriptor, limit).map_err(ClientError::Protocol)?;
        if size != record.byte_count
            || descriptor.sha256 != record.hash.as_str()
            || descriptor.name.strip_prefix("artifacts/") != Some(record.hash.as_str())
            || descriptor.media_type != "application/x-spiling-appearance-report+json"
        {
            return Err(ClientError::Protocol(
                "appearance descriptor disagrees with record".into(),
            ));
        }
        let bytes = self
            .read_bounded_artifact(&descriptor.name, size, &descriptor.sha256, limit)
            .await?;
        Ok(record.validate_bytes(&bytes)?)
    }
    /// Retrieve the engine's named reference estimate; no optical evaluation in clients.
    pub async fn fetch_optical_report(
        &self,
        record: &spiling_contracts::optical::OpticalReportRecord,
        descriptor: &ArtifactView,
    ) -> Result<spiling_contracts::optical::OpticalReport, ClientError> {
        record.validate()?;
        let limit = spiling_contracts::appearance::MAX_APPEARANCE_REPORT_BYTES as u64;
        let size =
            native::validate_artifact_view(descriptor, limit).map_err(ClientError::Protocol)?;
        if size != record.byte_count
            || descriptor.sha256 != record.hash.as_str()
            || descriptor.name.strip_prefix("artifacts/") != Some(record.hash.as_str())
            || descriptor.media_type != spiling_contracts::optical::OPTICAL_REPORT_MIME
        {
            return Err(ClientError::Protocol(
                "optical descriptor disagrees with record".into(),
            ));
        }
        let bytes = self
            .read_bounded_artifact(&descriptor.name, size, &descriptor.sha256, limit)
            .await?;
        Ok(record.validate_bytes(&bytes)?)
    }
    pub async fn geometry(
        &self,
        command: GeometryCommand,
    ) -> Result<GeometryResponse, ClientError> {
        self.geometry_with_request_id(command, &Uuid::new_v4().to_string())
            .await
    }
    /// Read the paged workspace overview at one scene/project revision.
    ///
    /// The summary fixes the record counts; every page must advance, stay
    /// within them and be read at the same revisions, or the engine refuses it
    /// as stale. The assembled overview is validated whole.
    pub async fn layout_overview(
        &self,
        session_id: &spiling_contracts::geometry::SessionId,
        scene_revision: spiling_contracts::geometry::SceneRevision,
        project_revision: spiling_contracts::project::ProjectRevision,
    ) -> Result<spiling_contracts::geometry::PrintLayoutOverview, ClientError> {
        use spiling_contracts::geometry::{LayoutOverviewPageKind, PrintLayoutOverview};
        let unexpected = |response: GeometryResponse| match response {
            GeometryResponse::Error { error } => ClientError::Geometry(error),
            _ => ClientError::Protocol("unexpected layout overview reply".into()),
        };
        let summary = match self
            .geometry(GeometryCommand::GetLayoutOverview {
                session_id: session_id.clone(),
                scene_revision,
                project_revision,
            })
            .await?
        {
            GeometryResponse::LayoutOverview { summary } => summary,
            other => return Err(unexpected(other)),
        };
        if &summary.session_id != session_id
            || summary.scene_revision != scene_revision
            || summary.project_revision != project_revision
        {
            return Err(ClientError::Protocol(
                "layout overview summary is for another revision".into(),
            ));
        }
        let mut definitions = Vec::new();
        let mut parts = Vec::new();
        for (kind, expected) in [
            (
                LayoutOverviewPageKind::Definitions,
                summary.definition_count as usize,
            ),
            (LayoutOverviewPageKind::Parts, summary.part_count() as usize),
        ] {
            let mut offset = 0;
            let mut read = 0;
            loop {
                let (page_definitions, page_parts, next_offset) = match self
                    .geometry(GeometryCommand::GetLayoutOverviewPage {
                        session_id: session_id.clone(),
                        scene_revision,
                        project_revision,
                        kind,
                        offset,
                    })
                    .await?
                {
                    GeometryResponse::LayoutOverviewPage {
                        definitions,
                        parts,
                        next_offset,
                    } => (definitions, parts, next_offset),
                    other => return Err(unexpected(other)),
                };
                let wrong_kind = match kind {
                    LayoutOverviewPageKind::Definitions => !page_parts.is_empty(),
                    LayoutOverviewPageKind::Parts => !page_definitions.is_empty(),
                };
                read += page_definitions.len() + page_parts.len();
                definitions.extend(page_definitions);
                parts.extend(page_parts);
                if wrong_kind || read > expected {
                    return Err(ClientError::Protocol(
                        "layout overview page exceeds the summary".into(),
                    ));
                }
                match next_offset {
                    Some(next) if next as usize == read => offset = next,
                    Some(_) => {
                        return Err(ClientError::Protocol(
                            "layout overview page did not advance".into(),
                        ));
                    }
                    None => break,
                }
            }
        }
        Ok(PrintLayoutOverview::assemble(summary, definitions, parts)?)
    }
    pub async fn geometry_with_request_id(
        &self,
        command: GeometryCommand,
        request_id: &str,
    ) -> Result<GeometryResponse, ClientError> {
        match self.geometry_exchange(command, request_id).await {
            Err(ClientError::Geometry(error)) => Ok(GeometryResponse::Error { error }),
            result => result,
        }
    }
    async fn geometry_exchange(
        &self,
        command: GeometryCommand,
        request_id: &str,
    ) -> Result<GeometryResponse, ClientError> {
        let validation = match &command {
            GeometryCommand::ImportPart {
                source,
                initial_pose,
                ..
            } => source.validate().and_then(|()| initial_pose.validate()),
            GeometryCommand::AddInstance { pose, .. }
            | GeometryCommand::SetInstancePose { pose, .. } => pose.validate(),
            GeometryCommand::StartSection { plane, .. } => plane.validate(),
            _ => Ok(()),
        };
        if let Err(error) = validation {
            return Ok(GeometryResponse::Error { error });
        }
        let call =
            native::geometry_call(command, request_id).map_err(ClientError::InvalidRequest)?;
        let mut client = rpc::geometry_client::GeometryClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
            .max_encoding_message_size(MAX_CONTROL_BYTES as usize);
        match call {
            GeometryCall::Execute(request) => {
                let reply = client
                    .execute(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                let response = GeometryResponse::try_from(reply).map_err(ClientError::Protocol)?;
                match response {
                    GeometryResponse::ProjectError { error } => Err(ClientError::Project(error)),
                    response => Ok(response),
                }
            }
            GeometryCall::ImportPart(request) => {
                let operation = client
                    .import_part(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(GeometryResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            GeometryCall::StartSection(request) => {
                let operation = client
                    .start_section(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(GeometryResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            GeometryCall::PrepareLayout(request) => {
                let operation = client
                    .prepare_layout(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(GeometryResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            GeometryCall::PlaceOnBed(request) => {
                let operation = client
                    .place_on_bed(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(GeometryResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            GeometryCall::ReloadDefinition(request) => {
                let operation = client
                    .reload_definition(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(GeometryResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            GeometryCall::ProposeOrientations(request) => {
                let operation = client
                    .propose_orientations(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(GeometryResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
        }
    }
    pub async fn project(&self, command: ProjectCommand) -> Result<ProjectResponse, ClientError> {
        Box::pin(self.project_with_request_id(command, &Uuid::new_v4().to_string())).await
    }
    pub async fn project_with_request_id(
        &self,
        command: ProjectCommand,
        request_id: &str,
    ) -> Result<ProjectResponse, ClientError> {
        if let ProjectCommand::AddSurfaceFinish { finish, .. } = &command {
            finish.validate()?;
        }
        if let ProjectCommand::ImportSurfaceImageFinish { parameters, .. } = &command {
            parameters.validate()?;
        }
        if let ProjectCommand::EditProcess { edit, .. } = &command {
            edit.validate()?;
        }
        if let ProjectCommand::EditAnalysis { edit, .. } = &command {
            edit.validate()
                .map_err(|error| ClientError::InvalidRequest(error.to_string()))?;
        }
        if let ProjectCommand::SetAppearanceTarget { target, limits, .. } = &command {
            target.validate()?;
            limits.validate()?;
        }
        if let ProjectCommand::ApplyOpticalConstruction { application, .. } = &command {
            application
                .validate()
                .map_err(|e| ClientError::InvalidRequest(e.to_string()))?;
        }
        if let ProjectCommand::SetOpticalStudy { request, .. } = &command {
            request.validate()?;
        }
        match &command {
            ProjectCommand::RetainManufacturingOption { option, .. } => {
                option.validate().map_err(|error| {
                    GeometryError::new(GeometryErrorCode::InvalidGeometry, error.message)
                })
            }
            ProjectCommand::StorageMaintenance { target, .. } => {
                target.as_ref().map_or(Ok(()), |path| path.validate())
            }
            ProjectCommand::Open { path, .. } => path.validate(),
            ProjectCommand::ImportSurfaceImageFinish { source, .. }
            | ProjectCommand::ImportAppearancePalette { source, .. } => source.validate(),
            ProjectCommand::Save {
                target: Some(path), ..
            } => path.validate(),
            ProjectCommand::SelectPrintLayout { .. }
            | ProjectCommand::EditPrintLayout { .. }
            | ProjectCommand::SetHardware { .. }
            | ProjectCommand::GetManufacturingOption { .. }
            | ProjectCommand::RemoveManufacturingOption { .. }
            | ProjectCommand::ApplyManufacturingOption { .. }
            | ProjectCommand::PutRecipe { .. }
            | ProjectCommand::GetRecipe { .. }
            | ProjectCommand::ListRecipes { .. }
            | ProjectCommand::LoadRecipeStudy { .. }
            | ProjectCommand::CaptureRecipe { .. }
            | ProjectCommand::PutFilament { .. }
            | ProjectCommand::GetFilament { .. }
            | ProjectCommand::ListFilaments { .. }
            | ProjectCommand::Get { .. }
            | ProjectCommand::ApplyOpticalConstruction { .. }
            | ProjectCommand::New { .. }
            | ProjectCommand::Save { target: None, .. }
            | ProjectCommand::Undo { .. }
            | ProjectCommand::Redo { .. }
            | ProjectCommand::EditProcess { .. }
            | ProjectCommand::EditAnalysis { .. }
            | ProjectCommand::AddSurfaceFinish { .. }
            | ProjectCommand::GetSurfaceImage { .. }
            | ProjectCommand::SetAppearanceTarget { .. }
            | ProjectCommand::CompareAppearance { .. }
            | ProjectCommand::RunAnalysis { .. }
            | ProjectCommand::PrepareAnalysisFace { .. }
            | ProjectCommand::PrepareAnalysisFastener { .. }
            | ProjectCommand::GetAnalysisResult { .. }
            | ProjectCommand::AttachAnalysisResult { .. }
            | ProjectCommand::AcceptAppearanceReport { .. }
            | ProjectCommand::GetAppearanceReport { .. }
            | ProjectCommand::SetOpticalStudy { .. }
            | ProjectCommand::CompareOptical { .. }
            | ProjectCommand::MatchStock { .. }
            | ProjectCommand::GetOpticalReport { .. }
            | ProjectCommand::AcceptOpticalReport { .. }
            | ProjectCommand::RemoveSurfaceFinish { .. }
            | ProjectCommand::SetSurfaceFinishEnabled { .. } => Ok(()),
        }
        .map_err(|error| ClientError::InvalidRequest(error.to_string()))?;
        let call =
            native::project_call(command, request_id).map_err(ClientError::InvalidRequest)?;
        let mut client = rpc::projects_client::ProjectsClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
            .max_encoding_message_size(MAX_CONTROL_BYTES as usize);
        match call {
            ProjectCall::StorageMaintenance(request) => {
                let operation = client
                    .storage_maintenance(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::ApplyOpticalConstruction(request) => {
                let operation = client
                    .apply_optical_construction(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::Execute(request) => {
                let request = self.stage_request(*request).await?;
                let reply = client
                    .execute(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                let reply = self.resolve_reply(reply).await?;
                match ProjectResponse::try_from(reply).map_err(ClientError::Protocol)? {
                    ProjectResponse::Error { error } => Err(error.into()),
                    response => Ok(response),
                }
            }
            ProjectCall::Open(request) => {
                let operation = client
                    .open(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::Save(request) => {
                let operation = client
                    .save(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::ImportSurfaceImageFinish(request) => {
                let operation = client
                    .import_surface_image_finish(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::GetSurfaceImage(request) => {
                let operation = client
                    .get_surface_image(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::ImportAppearancePalette(request) => {
                let operation = client
                    .import_appearance_palette(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::PrepareAnalysisFastener(request) => {
                let operation = client
                    .prepare_analysis_fastener(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::PrepareAnalysisFace(request) => {
                let operation = client
                    .prepare_analysis_face(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::GetAnalysisResult(request) => {
                let operation = client
                    .get_analysis_result(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::RunAnalysis(request) => {
                let operation = client
                    .run_analysis(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::CompareAppearance(request) => {
                let operation = client
                    .compare_appearance(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::GetAppearanceReport(request) => {
                let operation = client
                    .get_appearance_report(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::MatchStock(request) => {
                let operation = client
                    .match_stock(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::CompareOptical(request) => {
                let operation = client
                    .compare_optical(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ProjectCall::GetOpticalReport(request) => {
                let operation = client
                    .get_optical_report(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ProjectResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
        }
    }
    pub async fn manufacturing(
        &self,
        command: ManufacturingCommand,
    ) -> Result<ManufacturingResponse, ClientError> {
        Box::pin(self.manufacturing_with_request_id(command, &Uuid::new_v4().to_string())).await
    }
    pub async fn send_to_printer(
        &self,
        command: native::SendToPrinterCommand,
    ) -> Result<spiling_contracts::manufacturing::SubmissionReceipt, ClientError> {
        let rpc_timeout = std::time::Duration::from_secs(
            u64::from(if command.timeout_seconds == 0 {
                30
            } else {
                command.timeout_seconds.clamp(1, 120)
            }) + 60,
        );
        let request: rpc::SendToPrinterRequest =
            command.try_into().map_err(ClientError::InvalidRequest)?;
        let mut client = rpc::manufacturing_client::ManufacturingClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
            .max_encoding_message_size(MAX_CONTROL_BYTES as usize);
        let reply = client
            .send_to_printer(self.request_with_timeout(bounded(request)?, rpc_timeout))
            .await
            .map_err(rpc_error)?
            .into_inner();
        let receipt = reply
            .receipt
            .ok_or_else(|| ClientError::Protocol("missing printer submission receipt".into()))?;
        spiling_contracts::manufacturing::SubmissionReceipt::try_from(receipt)
            .map_err(ClientError::Protocol)
    }
    pub async fn manufacturing_with_request_id(
        &self,
        command: ManufacturingCommand,
        request_id: &str,
    ) -> Result<ManufacturingResponse, ClientError> {
        if let ManufacturingCommand::SetIntent { intent, .. }
        | ManufacturingCommand::EvaluateAlternative { intent, .. } = &command
        {
            intent.validate()?;
        }
        let expected_material_review = match &command {
            ManufacturingCommand::ReviewMaterials {
                base_revision,
                request,
                ..
            } => Some((*base_revision, request.query.clone(), request.offset)),
            _ => None,
        };
        let call =
            native::manufacturing_call(command, request_id).map_err(ClientError::InvalidRequest)?;
        let mut client = rpc::manufacturing_client::ManufacturingClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
            .max_encoding_message_size(MAX_CONTROL_BYTES as usize);
        match call {
            ManufacturingCall::Execute(request) => {
                let request = self.stage_request(request).await?;
                let reply = client
                    .execute(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                let reply = self.resolve_reply(reply).await?;
                let response =
                    ManufacturingResponse::try_from(reply).map_err(ClientError::Protocol)?;
                if let Some((revision, query, offset)) = expected_material_review {
                    if !matches!(&response, ManufacturingResponse::MaterialReview { report } if report.input_revision == revision && report.query == query && report.offset == offset)
                    {
                        return Err(ClientError::Protocol(
                            "material review does not match requested revision/query/page".into(),
                        ));
                    }
                } else if matches!(&response, ManufacturingResponse::MaterialReview { .. }) {
                    return Err(ClientError::Protocol(
                        "unexpected material review reply".into(),
                    ));
                }
                match response {
                    ManufacturingResponse::Error { error } => Err(error.into()),
                    response => Ok(response),
                }
            }
            ManufacturingCall::EvaluateAlternative(mut request) => {
                if native::transfer::exceeds_control_frame(request.encoded_len())
                    && let Some(bytes) = native::transfer::take_alternative_intent(&mut request)
                {
                    let blob = self.upload_staged(bytes).await?;
                    native::transfer::set_alternative_staged(&mut request, blob);
                }
                let op = client
                    .evaluate_alternative(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ManufacturingResponse::OperationAccepted {
                    operation: native::native_operation_view(&op).map_err(ClientError::Protocol)?,
                })
            }
            ManufacturingCall::Compile(request) => {
                let operation = client
                    .compile(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ManufacturingResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ManufacturingCall::Preflight(request) => {
                let operation = client
                    .preflight(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ManufacturingResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
            ManufacturingCall::Verify(request) => {
                let operation = client
                    .verify(self.request(bounded(request)?))
                    .await
                    .map_err(rpc_error)?
                    .into_inner();
                Ok(ManufacturingResponse::OperationAccepted {
                    operation: native::native_operation_view(&operation)
                        .map_err(ClientError::Protocol)?,
                })
            }
        }
    }
    pub async fn native_operation(
        &self,
        name: impl Into<String>,
    ) -> Result<NativeOperationView, ClientError> {
        let name = name.into();
        let operation = self
            .get_operation(name.clone())
            .await
            .map_err(|error| match error {
                ClientError::Rpc(status) => rpc_error(status),
                error => error,
            })?;
        if operation.name != name {
            return Err(ClientError::Protocol(
                "operation response name mismatch".into(),
            ));
        }
        let operation = self.resolve_operation(operation).await?;
        native::native_operation_view(&operation).map_err(ClientError::Protocol)
    }
    /// Rest the scene's parts (or only `occurrence_id`) on the bed as one
    /// group (one undo step), keeping XY when the printer admits it there,
    /// else centring on the usable region. The engine decides; `DoesNotFit`
    /// moves nothing.
    pub async fn place_on_bed(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: Option<OccurrenceId>,
        center_xy: bool,
    ) -> Result<(SceneSummary, BedGroupPlacement), ClientError> {
        self.place_on_bed_oriented(scene, project_revision, occurrence_id, center_xy, false)
            .await
    }
    /// Same bed placement rule with optional engine-owned automatic print orientation.
    pub async fn place_on_bed_oriented(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: Option<OccurrenceId>,
        center_xy: bool,
        auto_orient: bool,
    ) -> Result<(SceneSummary, BedGroupPlacement), ClientError> {
        self.place_on_bed_with_goal(
            scene,
            project_revision,
            occurrence_id,
            center_xy,
            auto_orient,
            None,
            None,
        )
        .await
    }
    /// Same bed placement rule with optional explicit orientation goal and load axis.
    #[allow(clippy::too_many_arguments)]
    pub async fn place_on_bed_with_goal(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: Option<OccurrenceId>,
        center_xy: bool,
        auto_orient: bool,
        orientation_goal: Option<OrientationGoal>,
        load_axis_local: Option<[f64; 3]>,
    ) -> Result<(SceneSummary, BedGroupPlacement), ClientError> {
        self.place_on_bed_with_options(
            scene,
            project_revision,
            occurrence_id,
            center_xy,
            auto_orient,
            orientation_goal,
            load_axis_local,
            None,
        )
        .await
    }

    pub async fn lay_flat_face_on_bed(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: OccurrenceId,
        face_id: FaceId,
        center_xy: bool,
    ) -> Result<(SceneSummary, BedGroupPlacement), ClientError> {
        self.place_on_bed_with_options(
            scene,
            project_revision,
            Some(occurrence_id),
            center_xy,
            false,
            None,
            None,
            Some(face_id),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn place_on_bed_with_options(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: Option<OccurrenceId>,
        center_xy: bool,
        auto_orient: bool,
        orientation_goal: Option<OrientationGoal>,
        load_axis_local: Option<[f64; 3]>,
        lay_flat_face: Option<FaceId>,
    ) -> Result<(SceneSummary, BedGroupPlacement), ClientError> {
        let response = self
            .geometry(GeometryCommand::PlaceOnBed {
                session_id: scene.session_id.clone(),
                base_revision: scene.revision,
                project_revision,
                occurrence_id,
                center_xy,
                auto_orient,
                orientation_goal,
                load_axis_local,
                lay_flat_face,
            })
            .await?;
        let GeometryResponse::OperationAccepted { operation } = response else {
            return Err(ClientError::Protocol(
                "bed placement operation was not admitted".into(),
            ));
        };
        let name = operation.name.clone();
        let mut terminal = operation;
        if !terminal.done {
            let mut watch = self.watch_operation(name.clone()).await?;
            loop {
                let operation = watch.message().await.map_err(rpc_error)?.ok_or_else(|| {
                    ClientError::Protocol(
                        "bed placement observation ended before a terminal result".into(),
                    )
                })?;
                if operation.name != name {
                    return Err(ClientError::Protocol(
                        "bed placement observation name mismatch".into(),
                    ));
                }
                let operation = self.resolve_operation(operation).await?;
                terminal =
                    native::native_operation_view(&operation).map_err(ClientError::Protocol)?;
                if terminal.done {
                    break;
                }
            }
        }
        if let Some(error) = terminal.error {
            return Err(domain_error(error));
        }
        let Some(JobResult::BedPlaced { summary, placement }) = terminal.result else {
            return Err(ClientError::Protocol("bed placement result missing".into()));
        };
        if summary.session_id != scene.session_id {
            return Err(ClientError::Protocol(
                "bed placement session mismatch".into(),
            ));
        }
        Ok((summary, placement))
    }

    /// Preview or atomically commit a `v1 -> v2` CAD source reload for one definition.
    #[allow(clippy::too_many_arguments)]
    pub async fn reload_definition(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        definition_id: DefinitionId,
        source: NativePath,
        options: ModelImportOptions,
        display: SourceDisplayDemand,
        preview_only: bool,
        confirm_ambiguous: bool,
    ) -> Result<(SceneSummary, CadRevisionDiff, bool), ClientError> {
        let response = self
            .geometry(GeometryCommand::ReloadDefinition {
                session_id: scene.session_id.clone(),
                base_revision: scene.revision,
                project_revision,
                definition_id,
                source,
                options,
                display,
                preview_only,
                confirm_ambiguous,
            })
            .await?;
        let GeometryResponse::OperationAccepted { operation } = response else {
            return Err(ClientError::Protocol(
                "definition reload operation was not admitted".into(),
            ));
        };
        let name = operation.name.clone();
        let mut terminal = operation;
        if !terminal.done {
            let mut watch = self.watch_operation(name.clone()).await?;
            loop {
                let operation = watch.message().await.map_err(rpc_error)?.ok_or_else(|| {
                    ClientError::Protocol(
                        "definition reload observation ended before a terminal result".into(),
                    )
                })?;
                if operation.name != name {
                    return Err(ClientError::Protocol(
                        "definition reload observation name mismatch".into(),
                    ));
                }
                let operation = self.resolve_operation(operation).await?;
                terminal =
                    native::native_operation_view(&operation).map_err(ClientError::Protocol)?;
                if terminal.done {
                    break;
                }
            }
        }
        if let Some(error) = terminal.error {
            return Err(domain_error(error));
        }
        let Some(JobResult::DefinitionReloaded {
            summary,
            diff,
            applied,
        }) = terminal.result
        else {
            return Err(ClientError::Protocol(
                "definition reload result missing".into(),
            ));
        };
        if summary.session_id != scene.session_id {
            return Err(ClientError::Protocol(
                "definition reload session mismatch".into(),
            ));
        }
        Ok((summary, diff, applied))
    }

    /// Evaluate ranked multi-option orientation proposals for one occurrence.
    pub async fn propose_orientations(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: OccurrenceId,
        load_axis_local: Option<[f64; 3]>,
    ) -> Result<(OccurrenceId, Vec<OrientationProposal>), ClientError> {
        let response = self
            .geometry(GeometryCommand::ProposeOrientations {
                session_id: scene.session_id.clone(),
                base_revision: scene.revision,
                project_revision,
                occurrence_id,
                load_axis_local,
            })
            .await?;
        let GeometryResponse::OperationAccepted { operation } = response else {
            return Err(ClientError::Protocol(
                "propose orientations operation was not admitted".into(),
            ));
        };
        let name = operation.name.clone();
        let mut terminal = operation;
        if !terminal.done {
            let mut watch = self.watch_operation(name.clone()).await?;
            loop {
                let operation = watch.message().await.map_err(rpc_error)?.ok_or_else(|| {
                    ClientError::Protocol(
                        "propose orientations observation ended before a terminal result".into(),
                    )
                })?;
                if operation.name != name {
                    return Err(ClientError::Protocol(
                        "propose orientations observation name mismatch".into(),
                    ));
                }
                let operation = self.resolve_operation(operation).await?;
                terminal =
                    native::native_operation_view(&operation).map_err(ClientError::Protocol)?;
                if terminal.done {
                    break;
                }
            }
        }
        if let Some(error) = terminal.error {
            return Err(domain_error(error));
        }
        let Some(JobResult::OrientationsProposed {
            occurrence_id: returned_id,
            proposals,
        }) = terminal.result
        else {
            return Err(ClientError::Protocol(
                "propose orientations result missing".into(),
            ));
        };
        Ok((returned_id, proposals))
    }

    pub async fn fetch_stock_report(
        &self,
        record: &spiling_contracts::stock::StockMatchRecord,
        descriptor: &ArtifactView,
    ) -> Result<spiling_contracts::stock::StockMatchReport, ClientError> {
        native::stock::validate_report_resource(record, descriptor)
            .map_err(ClientError::Protocol)?;
        let bytes = self
            .read_bounded_artifact(
                &descriptor.name,
                record.byte_count,
                &descriptor.sha256,
                spiling_contracts::stock::MAX_STOCK_REPORT_BYTES as u64,
            )
            .await?;
        record.validate_bytes(&bytes).map_err(ClientError::Protocol)
    }
    /// Capture the exact reviewed revision; never replace it with a current same-name product.
    pub async fn stock_filament(
        &self,
        report: &spiling_contracts::stock::StockMatchReport,
        index: usize,
        session: &SessionId,
        revision: ProjectRevision,
    ) -> Result<spiling_contracts::library::FilamentRevision, ClientError> {
        report.validate().map_err(ClientError::InvalidRequest)?;
        let candidate = report
            .candidates
            .get(index)
            .ok_or_else(|| ClientError::InvalidRequest("stock candidate is absent".into()))?;
        if candidate.in_project {
            match self
                .project(ProjectCommand::GetFilament {
                    session_id: session.clone(),
                    base_revision: revision,
                    reference: candidate.filament.clone(),
                })
                .await?
            {
                ProjectResponse::Filament { revision } => Ok(revision),
                ProjectResponse::Error { error } => Err(error.into()),
                _ => Err(ClientError::Protocol(
                    "expected captured project filament".into(),
                )),
            }
        } else {
            let library = report.library.as_ref().ok_or_else(|| {
                ClientError::InvalidRequest("stock library identity missing".into())
            })?;
            self.library_filament(&library.id, &candidate.filament)
                .await
        }
    }
    /// Immutable ByteStream retrieval followed by checked packed-layout validation.
    async fn geometry_chunk_bytes(
        &self,
        descriptor: &ArtifactView,
        expected: &ArtifactChunkMetadata,
        summary: &ArtifactSummary,
    ) -> Result<Vec<u8>, ClientError> {
        let size = native::validate_artifact_view(descriptor, u64::from(MAX_GEOMETRY_CHUNK_BYTES))
            .map_err(ClientError::Protocol)?;
        let (count, hash, media_type) = match expected {
            ArtifactChunkMetadata::Mesh { metadata } => (
                metadata.byte_count,
                &metadata.sha256,
                "application/x-spiling-mesh",
            ),
            ArtifactChunkMetadata::Section { metadata } => (
                metadata.byte_count,
                &metadata.sha256,
                "application/x-spiling-section",
            ),
        };
        if size != u64::from(count)
            || size == 0
            || size > u64::from(MAX_GEOMETRY_CHUNK_BYTES)
            || descriptor.sha256 != hash.as_str()
            || descriptor.media_type != media_type
        {
            return Err(GeometryError::new(
                GeometryErrorCode::InvalidGeometry,
                "geometry resource does not match chunk metadata",
            )
            .into());
        }
        match (expected, summary) {
            (
                ArtifactChunkMetadata::Mesh { metadata },
                ArtifactSummary::Mesh {
                    artifact_id,
                    definition_id,
                    chunk_count,
                    total_bytes,
                },
            ) if metadata.artifact_id == *artifact_id
                && metadata.definition_id == *definition_id
                && metadata.chunk_count == *chunk_count
                && metadata.chunk_index < *chunk_count
                && count <= *total_bytes => {}
            (ArtifactChunkMetadata::Section { metadata }, ArtifactSummary::Section { summary })
                if metadata.session_id == summary.session_id
                    && metadata.artifact_id == summary.artifact_id
                    && metadata.chunk_count == summary.chunk_count
                    && metadata.chunk_index < summary.chunk_count
                    && count <= summary.total_bytes =>
            {
                validate_section_summary(summary)?;
            }
            _ => {
                return Err(GeometryError::new(
                    GeometryErrorCode::InvalidGeometry,
                    "geometry chunk and artifact summary disagree",
                )
                .into());
            }
        }
        // Both callers immediately run the packed mesh/section validator,
        // which checks this metadata's SHA-256 as well as every scalar/index.
        // Keep transfer sizing here; do not hash the same immutable bytes twice.
        let bytes = self
            .read_sized_artifact(&descriptor.name, size, u64::from(MAX_GEOMETRY_CHUNK_BYTES))
            .await?;
        Ok(bytes)
    }
    pub async fn read_checked_mesh_chunk(
        &self,
        descriptor: &ArtifactView,
        expected: &ArtifactChunkMetadata,
        summary: &ArtifactSummary,
    ) -> Result<spiling_contracts::display::CheckedMeshChunk, ClientError> {
        let ArtifactChunkMetadata::Mesh { metadata } = expected else {
            return Err(ClientError::Protocol(
                "checked mesh requested for a section".into(),
            ));
        };
        let bytes = self
            .geometry_chunk_bytes(descriptor, expected, summary)
            .await?;
        Ok(spiling_contracts::display::CheckedMeshChunk::new(
            bytes.into(),
            metadata.clone(),
        )?)
    }
    pub async fn read_geometry_chunk(
        &self,
        descriptor: &ArtifactView,
        expected: &ArtifactChunkMetadata,
        summary: &ArtifactSummary,
    ) -> Result<Vec<u8>, ClientError> {
        let bytes = self
            .geometry_chunk_bytes(descriptor, expected, summary)
            .await?;
        match (expected, summary) {
            (
                ArtifactChunkMetadata::Mesh { metadata },
                ArtifactSummary::Mesh {
                    artifact_id,
                    definition_id,
                    ..
                },
            ) => {
                validate_mesh_chunk(
                    &bytes,
                    metadata,
                    &metadata.session_id,
                    *artifact_id,
                    definition_id,
                    metadata.chunk_index,
                )?;
            }
            (ArtifactChunkMetadata::Section { metadata }, ArtifactSummary::Section { summary }) => {
                validate_section_chunk(
                    &bytes,
                    metadata,
                    summary,
                    &summary.session_id,
                    summary.artifact_id,
                    metadata.chunk_index,
                )?;
            }
            _ => unreachable!("checked artifact kind"),
        }
        Ok(bytes)
    }

    /// Schema/integrity validation is not independent emitted-program replay.
    pub async fn fetch_manufacturing_bundle(
        &self,
        record: &ManufacturingArtifactRecord,
        descriptor: &ArtifactView,
    ) -> Result<ManufacturingBundle, ClientError> {
        if record.byte_count == 0 {
            return Err(corrupt_manufacturing("manufacturing artifact is empty"));
        }
        if record.byte_count > MAX_MANUFACTURING_BUNDLE_BYTES {
            return Err(ManufacturingError::new(
                ManufacturingErrorCode::ResourceLimit,
                "manufacturing artifact exceeds bundle byte limit",
            )
            .into());
        }
        record.validate()?;
        let size =
            native::validate_artifact_view(descriptor, u64::from(MAX_MANUFACTURING_BUNDLE_BYTES))
                .map_err(|error| corrupt_manufacturing(&error))?;
        if size != u64::from(record.byte_count)
            || descriptor.sha256 != record.hash.as_str()
            || descriptor.media_type != "application/x-spiling-manufacturing-bundle"
        {
            return Err(corrupt_manufacturing(
                "manufacturing descriptor does not match artifact record",
            ));
        }
        let frames = self.read_frames(&descriptor.name, size).await?;
        decode_manufacturing_frames(&frames, record)
    }

    /// Stream one artifact into compressed frames, refusing any length but `size`.
    async fn read_frames(
        &self,
        name: &str,
        size: u64,
    ) -> Result<spiling_chunks::ChunkSource, ClientError> {
        self.read_frames_impl(name, size, false).await
    }
    async fn read_frames_spooled(
        &self,
        name: &str,
        size: u64,
    ) -> Result<spiling_chunks::ChunkSource, ClientError> {
        self.read_frames_impl(name, size, true).await
    }
    async fn read_frames_impl(
        &self,
        name: &str,
        size: u64,
        spool: bool,
    ) -> Result<spiling_chunks::ChunkSource, ClientError> {
        let mut stream = self
            .read_artifact_range(spiling_contracts::google::bytestream::ReadRequest {
                resource_name: name.to_owned(),
                read_offset: 0,
                read_limit: 0,
            })
            .await
            .map_err(|error| match error {
                ClientError::Rpc(status) => rpc_error(status),
                error => error,
            })?;
        let mut writer = if spool {
            spiling_chunks::ChunkWriter::spooled(size)
                .map_err(|_| corrupt_manufacturing("replay spool unavailable"))?
        } else {
            spiling_chunks::ChunkWriter::new(size)
        };
        while let Some(fragment) = stream.message().await? {
            if fragment.data.is_empty() || fragment.data.len() > 1024 * 1024 {
                return Err(corrupt_manufacturing("artifact fragment range invalid"));
            }
            std::io::Write::write_all(&mut writer, &fragment.data)
                .map_err(|_| corrupt_manufacturing("artifact exceeds its recorded length"))?;
        }
        if writer.len() != size {
            return Err(corrupt_manufacturing("artifact size/checksum mismatch"));
        }
        writer
            .finish()
            .map_err(|_| corrupt_manufacturing("artifact frames could not be sealed"))
    }

    /// Retrieve the exact emitted program named by an artifact record, held as
    /// compressed frames. The engine publishes it as `artifacts/{sha256}`.
    pub async fn fetch_manufacturing_program(
        &self,
        record: &ManufacturingArtifactRecord,
    ) -> Result<spiling_chunks::ChunkSource, ClientError> {
        record.validate()?;
        let program = &record.program;
        let source = self
            .read_frames(
                &format!("artifacts/{}", program.hash.as_str()),
                program.byte_count,
            )
            .await?;
        if !program.matches(source.len(), source.digest()) {
            return Err(corrupt_manufacturing(
                "manufacturing program size or hash mismatch",
            ));
        }
        Ok(source)
    }

    /// Retrieve canonical image bytes only from the checked immutable descriptor.
    pub async fn fetch_surface_image(
        &self,
        record: &spiling_contracts::surface::SurfaceImageRecord,
        descriptor: &ArtifactView,
    ) -> Result<Vec<u8>, ClientError> {
        record.validate()?;
        let limit = spiling_contracts::surface::MAX_SURFACE_IMAGE_BYTES as u64;
        let size =
            native::validate_artifact_view(descriptor, limit).map_err(ClientError::Protocol)?;
        if size != record.byte_count
            || descriptor.sha256 != record.image_hash.as_str()
            || descriptor.name.strip_prefix("artifacts/") != Some(record.image_hash.as_str())
            || descriptor.media_type != "image/x-portable-graymap"
        {
            return Err(ClientError::Protocol(
                "surface image descriptor disagrees with record".into(),
            ));
        }
        let bytes = self
            .read_bounded_artifact(&descriptor.name, size, &descriptor.sha256, limit)
            .await?;
        record.validate_content(&bytes)?;
        Ok(bytes)
    }

    /// Stream and independently admit an indexed exact-motion document. Raw
    /// content is spooled; no whole-job byte vector is required by Review.
    pub async fn fetch_replay_document(
        &self,
        record: &ManufacturingArtifactRecord,
        descriptor: &ReplayDisplayDescriptor,
    ) -> Result<spiling_chunks::ChunkSource, ClientError> {
        descriptor.validate_for_record(record)?;
        let size = native::validate_artifact_view(
            &descriptor.resource,
            u64::from(MAX_REPLAY_DISPLAY_BYTES),
        )
        .map_err(|e| corrupt_manufacturing(&e))?;
        let source = self
            .read_frames_spooled(&descriptor.resource.name, size)
            .await?;
        if spiling_contracts::geometry::SourceHash::from_digest(source.digest()).as_str()
            != descriptor.resource.sha256
        {
            return Err(corrupt_manufacturing("replay document checksum mismatch"));
        }
        validate_replay_reader(source.reader(), descriptor)?;
        Ok(source)
    }
    /// The verified firmware delivery package (Bambu `.gcode.3mf`), spooled,
    /// checked against its descriptor and the bundle record it carries.
    pub async fn fetch_delivery_package(
        &self,
        record: &ManufacturingArtifactRecord,
        descriptor: &DeliveryPackageDescriptor,
    ) -> Result<spiling_chunks::ChunkSource, ClientError> {
        descriptor.validate_for_record(record)?;
        let size = native::validate_artifact_view(&descriptor.resource, MAX_DELIVERY_PACKAGE_BYTES)
            .map_err(|e| corrupt_manufacturing(&e))?;
        let source = self
            .read_frames_spooled(&descriptor.resource.name, size)
            .await?;
        if source.len() != size
            || spiling_contracts::geometry::SourceHash::from_digest(source.digest()).as_str()
                != descriptor.resource.sha256
        {
            return Err(corrupt_manufacturing("delivery package checksum mismatch"));
        }
        Ok(source)
    }
    /// Explicit contiguous convenience for small offline callers. Native Review
    /// and CLI file export consume the spooled document API instead.
    pub async fn fetch_replay_display(
        &self,
        record: &ManufacturingArtifactRecord,
        descriptor: &ReplayDisplayDescriptor,
    ) -> Result<Vec<u8>, ClientError> {
        self.fetch_replay_document(record, descriptor)
            .await?
            .to_vec()
            .map_err(|_| corrupt_manufacturing("replay contiguous allocation failed"))
    }
}

#[cfg(test)]
pub(crate) fn decode_manufacturing_artifact(
    bytes: &[u8],
    record: &ManufacturingArtifactRecord,
) -> Result<ManufacturingBundle, ClientError> {
    let frames = spiling_chunks::ChunkSource::from_slice(bytes, u64::MAX)
        .map_err(|_| corrupt_manufacturing("manufacturing bundle size or hash mismatch"))?;
    decode_manufacturing_frames(&frames, record)
}
/// Check exact bundle identity, then decode it from its frames.
pub(crate) fn decode_manufacturing_frames(
    frames: &spiling_chunks::ChunkSource,
    record: &ManufacturingArtifactRecord,
) -> Result<ManufacturingBundle, ClientError> {
    if frames.len() != u64::from(record.byte_count)
        || SourceHash::from_digest(frames.digest()) != record.hash
    {
        return Err(corrupt_manufacturing(
            "manufacturing bundle size or hash mismatch",
        ));
    }
    let bundle = decode_bundle_from(frames.len(), || frames.reader())?;
    bundle.validate_record(record)?;
    Ok(bundle)
}

impl EngineClient {
    pub async fn fetch_analysis_fields(
        &self,
        input: &SourceHash,
        revision: ProjectRevision,
        descriptor: &ArtifactView,
    ) -> Result<Vec<u8>, ClientError> {
        self.rpc
            .fetch_analysis_fields(input, revision, descriptor)
            .await
    }
    pub async fn fetch_appearance_report(
        &self,
        record: &spiling_contracts::appearance::AppearanceReportRecord,
        descriptor: &ArtifactView,
    ) -> Result<spiling_contracts::appearance::AppearanceReport, ClientError> {
        self.rpc.fetch_appearance_report(record, descriptor).await
    }
    pub async fn fetch_optical_report(
        &self,
        record: &spiling_contracts::optical::OpticalReportRecord,
        descriptor: &ArtifactView,
    ) -> Result<spiling_contracts::optical::OpticalReport, ClientError> {
        self.rpc.fetch_optical_report(record, descriptor).await
    }
    pub async fn geometry(
        &self,
        command: GeometryCommand,
    ) -> Result<GeometryResponse, ClientError> {
        self.rpc.geometry(command).await
    }
    pub async fn layout_overview(
        &self,
        session_id: &spiling_contracts::geometry::SessionId,
        scene_revision: spiling_contracts::geometry::SceneRevision,
        project_revision: ProjectRevision,
    ) -> Result<spiling_contracts::geometry::PrintLayoutOverview, ClientError> {
        self.rpc
            .layout_overview(session_id, scene_revision, project_revision)
            .await
    }
    pub async fn place_on_bed(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: Option<OccurrenceId>,
        center_xy: bool,
    ) -> Result<(SceneSummary, BedGroupPlacement), ClientError> {
        self.rpc
            .place_on_bed(scene, project_revision, occurrence_id, center_xy)
            .await
    }
    pub async fn place_on_bed_oriented(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: Option<OccurrenceId>,
        center_xy: bool,
        auto_orient: bool,
    ) -> Result<(SceneSummary, BedGroupPlacement), ClientError> {
        self.rpc
            .place_on_bed_oriented(
                scene,
                project_revision,
                occurrence_id,
                center_xy,
                auto_orient,
            )
            .await
    }
    pub async fn lay_flat_face_on_bed(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: OccurrenceId,
        face_id: FaceId,
        center_xy: bool,
    ) -> Result<(SceneSummary, BedGroupPlacement), ClientError> {
        self.rpc
            .lay_flat_face_on_bed(scene, project_revision, occurrence_id, face_id, center_xy)
            .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn place_on_bed_with_goal(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: Option<OccurrenceId>,
        center_xy: bool,
        auto_orient: bool,
        orientation_goal: Option<OrientationGoal>,
        load_axis_local: Option<[f64; 3]>,
    ) -> Result<(SceneSummary, BedGroupPlacement), ClientError> {
        self.rpc
            .place_on_bed_with_goal(
                scene,
                project_revision,
                occurrence_id,
                center_xy,
                auto_orient,
                orientation_goal,
                load_axis_local,
            )
            .await
    }
    pub async fn propose_orientations(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        occurrence_id: OccurrenceId,
        load_axis_local: Option<[f64; 3]>,
    ) -> Result<(OccurrenceId, Vec<OrientationProposal>), ClientError> {
        self.rpc
            .propose_orientations(scene, project_revision, occurrence_id, load_axis_local)
            .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn reload_definition(
        &self,
        scene: &SceneSummary,
        project_revision: ProjectRevision,
        definition_id: DefinitionId,
        source: NativePath,
        options: ModelImportOptions,
        display: SourceDisplayDemand,
        preview_only: bool,
        confirm_ambiguous: bool,
    ) -> Result<(SceneSummary, CadRevisionDiff, bool), ClientError> {
        self.rpc
            .reload_definition(
                scene,
                project_revision,
                definition_id,
                source,
                options,
                display,
                preview_only,
                confirm_ambiguous,
            )
            .await
    }
    pub async fn project(&self, command: ProjectCommand) -> Result<ProjectResponse, ClientError> {
        self.rpc.project(command).await
    }
    pub async fn manufacturing(
        &self,
        command: ManufacturingCommand,
    ) -> Result<ManufacturingResponse, ClientError> {
        self.rpc.manufacturing(command).await
    }
    /// Deliver an independently verified manufacturing artifact over the LAN.
    pub async fn send_to_printer(
        &self,
        command: native::SendToPrinterCommand,
    ) -> Result<spiling_contracts::manufacturing::SubmissionReceipt, ClientError> {
        self.rpc.send_to_printer(command).await
    }
    pub async fn native_operation(
        &self,
        name: impl Into<String>,
    ) -> Result<NativeOperationView, ClientError> {
        self.rpc.native_operation(name).await
    }
    pub async fn cancel_operation(&self, name: impl Into<String>) -> Result<(), ClientError> {
        self.rpc.cancel_operation(name).await
    }
    pub async fn read_geometry_chunk(
        &self,
        descriptor: &ArtifactView,
        expected: &ArtifactChunkMetadata,
        summary: &ArtifactSummary,
    ) -> Result<Vec<u8>, ClientError> {
        self.rpc
            .read_geometry_chunk(descriptor, expected, summary)
            .await
    }
    pub async fn fetch_manufacturing_bundle(
        &self,
        record: &ManufacturingArtifactRecord,
        descriptor: &ArtifactView,
    ) -> Result<ManufacturingBundle, ClientError> {
        self.rpc
            .fetch_manufacturing_bundle(record, descriptor)
            .await
    }
    pub async fn fetch_manufacturing_program(
        &self,
        record: &ManufacturingArtifactRecord,
    ) -> Result<spiling_chunks::ChunkSource, ClientError> {
        self.rpc.fetch_manufacturing_program(record).await
    }
    pub async fn fetch_surface_image(
        &self,
        record: &spiling_contracts::surface::SurfaceImageRecord,
        descriptor: &ArtifactView,
    ) -> Result<Vec<u8>, ClientError> {
        self.rpc.fetch_surface_image(record, descriptor).await
    }
    pub async fn fetch_replay_document(
        &self,
        record: &ManufacturingArtifactRecord,
        descriptor: &ReplayDisplayDescriptor,
    ) -> Result<spiling_chunks::ChunkSource, ClientError> {
        self.rpc.fetch_replay_document(record, descriptor).await
    }
    pub async fn fetch_replay_display(
        &self,
        record: &ManufacturingArtifactRecord,
        descriptor: &ReplayDisplayDescriptor,
    ) -> Result<Vec<u8>, ClientError> {
        self.rpc.fetch_replay_display(record, descriptor).await
    }
    pub async fn fetch_delivery_package(
        &self,
        record: &ManufacturingArtifactRecord,
        descriptor: &DeliveryPackageDescriptor,
    ) -> Result<spiling_chunks::ChunkSource, ClientError> {
        self.rpc.fetch_delivery_package(record, descriptor).await
    }
}
