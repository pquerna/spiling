// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

mod catalog;
mod geometry;
mod jobs;
mod library;
mod native;
mod performance;
mod resources;
mod session;
mod transfer;
use geometry::{Control, Reply};
use jobs::Jobs;
use native::NativeHost;
use prost::Message;
use sha2::{Digest, Sha256};
use spiling_contracts::{
    MAX_ARTIFACT_BYTES, MAX_CONTROL_BYTES, StartupInfo,
    google::{bytestream::*, longrunning::*},
    manufacturing::{
        MAX_MANUFACTURING_BUNDLE_BYTES, MAX_MANUFACTURING_PROGRAM_BYTES, MAX_REPLAY_DISPLAY_BYTES,
    },
    rpc::*,
};
use std::io::{BufRead, Read};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, transport::server::TcpIncoming};
use uuid::Uuid;

fn grpc_incoming(listener: tokio::net::TcpListener) -> TcpIncoming {
    // Custom incoming streams bypass Server's socket options. Disable Nagle
    // here so small HTTP/2 replies do not wait for delayed acknowledgements.
    TcpIncoming::from(listener).with_nodelay(Some(true))
}

#[derive(Clone)]
struct Service {
    jobs: Jobs,
    native: NativeHost,
    info: EngineInfo,
    stop: watch::Sender<bool>,
    observers: Arc<Semaphore>,
    downloads: Arc<Semaphore>,
    transfers: transfer::Transfers,
}
#[tonic::async_trait]
impl engine_server::Engine for Service {
    async fn get_engine_info(&self, _: Request<()>) -> Result<Response<EngineInfo>, Status> {
        Ok(Response::new(self.info.clone()))
    }
    async fn name_colors(
        &self,
        req: Request<NameColorsRequest>,
    ) -> Result<Response<NameColorsReply>, Status> {
        let request =
            spiling_contracts::color_naming::ColorNamingRequest::try_from(req.into_inner())
                .map_err(Status::invalid_argument)?;
        let reply =
            spiling_appearance::naming::name_colors(&request).map_err(Status::invalid_argument)?;
        Ok(Response::new(
            NameColorsReply::try_from(&reply).map_err(Status::internal)?,
        ))
    }
    async fn shutdown(&self, _: Request<()>) -> Result<Response<()>, Status> {
        self.stop.send_replace(true);
        Ok(Response::new(()))
    }
    async fn run_diagnostic(
        &self,
        req: Request<RunDiagnosticRequest>,
    ) -> Result<Response<Operation>, Status> {
        Ok(Response::new(self.jobs.start(req.into_inner()).await?))
    }
    type WatchOperationStream = ReceiverStream<Result<Operation, Status>>;
    async fn watch_operation(
        &self,
        req: Request<WatchOperationRequest>,
    ) -> Result<Response<Self::WatchOperationStream>, Status> {
        let permit = self
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("observer limit"))?;
        let mut watch = self.jobs.subscribe(req.into_inner().name).await?;
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let _permit = permit;
            loop {
                let op = watch.borrow_and_update().clone();
                let done = op.done;
                if tx.send(Ok(op)).await.is_err() || done {
                    break;
                }
                tokio::select! { _ = tx.closed() => break, changed = watch.changed() => if changed.is_err() { break; } }
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}
#[tonic::async_trait]
impl operations_server::Operations for Service {
    async fn get_operation(
        &self,
        req: Request<GetOperationRequest>,
    ) -> Result<Response<Operation>, Status> {
        Ok(Response::new(self.jobs.get(req.into_inner().name).await?))
    }
    async fn list_operations(
        &self,
        req: Request<ListOperationsRequest>,
    ) -> Result<Response<ListOperationsResponse>, Status> {
        let req = req.into_inner();
        if req.return_partial_success {
            return Err(Status::unimplemented(
                "wildcard parents and partial success are not supported",
            ));
        }
        Ok(Response::new(
            self.jobs
                .list(req.name, req.filter, req.page_size, req.page_token)
                .await?,
        ))
    }
    async fn delete_operation(
        &self,
        req: Request<DeleteOperationRequest>,
    ) -> Result<Response<()>, Status> {
        self.jobs.delete(req.into_inner().name).await?;
        Ok(Response::new(()))
    }
    async fn cancel_operation(
        &self,
        req: Request<CancelOperationRequest>,
    ) -> Result<Response<()>, Status> {
        self.jobs.cancel(req.into_inner().name).await?;
        Ok(Response::new(()))
    }
    async fn wait_operation(
        &self,
        req: Request<WaitOperationRequest>,
    ) -> Result<Response<Operation>, Status> {
        let _permit = self
            .observers
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("observer limit"))?;
        let req = req.into_inner();
        let duration = match req.timeout {
            Some(d) if d.seconds >= 0 && (0..1_000_000_000).contains(&d.nanos) => {
                Duration::new(d.seconds as u64, d.nanos as u32).min(Duration::from_secs(30))
            }
            Some(_) => return Err(Status::invalid_argument("invalid wait timeout")),
            None => Duration::from_secs(30),
        };
        let mut watch = self.jobs.subscribe(req.name).await?;
        let _ = tokio::time::timeout(duration, async {
            loop {
                if watch.borrow().done {
                    break;
                }
                if watch.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        Ok(Response::new(watch.borrow().clone()))
    }
}
#[tonic::async_trait]
impl artifacts_server::Artifacts for Service {
    async fn get_artifact(
        &self,
        req: Request<GetArtifactRequest>,
    ) -> Result<Response<Artifact>, Status> {
        Ok(Response::new(
            self.jobs.artifact(req.into_inner().name).await?,
        ))
    }
}
#[tonic::async_trait]
impl byte_stream_server::ByteStream for Service {
    type ReadStream = ReceiverStream<Result<ReadResponse, Status>>;
    /// Staged uploads only; artifacts are published by engine operations.
    async fn write(
        &self,
        req: Request<tonic::Streaming<WriteRequest>>,
    ) -> Result<Response<WriteResponse>, Status> {
        Ok(Response::new(self.transfers.write(req.into_inner()).await?))
    }
    async fn query_write_status(
        &self,
        req: Request<QueryWriteStatusRequest>,
    ) -> Result<Response<QueryWriteStatusResponse>, Status> {
        Ok(Response::new(
            self.transfers
                .query_write_status(&req.into_inner().resource_name)?,
        ))
    }
    async fn read(&self, req: Request<ReadRequest>) -> Result<Response<Self::ReadStream>, Status> {
        let permit = self
            .downloads
            .clone()
            .try_acquire_owned()
            .map_err(|_| Status::resource_exhausted("download limit"))?;
        let req = req.into_inner();
        if req.read_offset < 0 {
            return Err(Status::out_of_range("negative read offset"));
        }
        if req.read_limit < 0 {
            return Err(Status::invalid_argument("negative read limit"));
        }
        if req.resource_name.starts_with("blobs/") {
            let fragments =
                self.transfers
                    .read(&req.resource_name, req.read_offset, req.read_limit)?;
            let (tx, rx) = mpsc::channel(2);
            tokio::spawn(async move {
                let _permit = permit;
                for fragment in fragments {
                    if tx.send(fragment).await.is_err() {
                        break;
                    }
                }
            });
            return Ok(Response::new(ReceiverStream::new(rx)));
        }
        let info = self.jobs.artifact(req.resource_name.clone()).await?;
        if req.read_offset as u64 > info.size_bytes {
            return Err(Status::out_of_range("read_offset exceeds artifact size"));
        }
        let end = if req.read_limit == 0 {
            info.size_bytes
        } else {
            (req.read_offset as u64)
                .saturating_add(req.read_limit as u64)
                .min(info.size_bytes)
        };
        let jobs = self.jobs.clone();
        let (tx, rx) = mpsc::channel(2);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if let Err(error) = jobs.stream_artifact(&info, req.read_offset as u64, end, &tx) {
                let _ = tx.blocking_send(Err(error));
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

fn native_digest<T: Message>(method: &str, request: &T) -> String {
    let mut hash = Sha256::new();
    hash.update(method.as_bytes());
    hash.update([0]);
    hash.update(request.encode_to_vec());
    format!("{:x}", hash.finalize())
}
fn request_error(status: spiling_contracts::google::rpc::Status) -> Status {
    Status::with_details(
        tonic::Code::from_i32(status.code),
        status.message.clone(),
        status.encode_to_vec().into(),
    )
}

#[tonic::async_trait]
impl geometry_server::Geometry for Service {
    async fn execute(
        &self,
        req: Request<GeometryRequest>,
    ) -> Result<Response<GeometryReply>, Status> {
        let command = req.into_inner().try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::geometry_request_status(&e))
        })?;
        match self.native.execute(Control::Geometry(command)).await? {
            Reply::Geometry(
                response @ (spiling_contracts::geometry::GeometryResponse::Error { .. }
                | spiling_contracts::geometry::GeometryResponse::ProjectError { .. }),
            ) => Err(native::reply_error(Reply::Geometry(response))),
            Reply::Geometry(response) => GeometryReply::try_from(response)
                .map(Response::new)
                .map_err(jobs::internal),
            reply => Err(native::reply_error(reply)),
        }
    }
    async fn import_part(
        &self,
        req: Request<ImportPartRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Geometry.ImportPart", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::geometry_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Geometry(command),
            reservation: 64 * 1024 * 1024,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn start_section(
        &self,
        req: Request<StartSectionRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Geometry.StartSection", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::geometry_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Geometry(command),
            reservation: 16 * 1024 * 1024,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn prepare_layout(
        &self,
        req: Request<PrepareLayoutRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Geometry.PrepareLayout", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::geometry_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Geometry(command),
            reservation: 0,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn place_on_bed(
        &self,
        req: Request<PlaceOnBedRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Geometry.PlaceOnBed", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::geometry_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Geometry(command),
            reservation: 0,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn reload_definition(
        &self,
        req: Request<ReloadDefinitionRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let preview_only = req.preview_only;
        let digest = native_digest("Geometry.ReloadDefinition", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::geometry_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Geometry(command),
            reservation: if preview_only { 0 } else { 64 * 1024 * 1024 },
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn propose_orientations(
        &self,
        req: Request<ProposeOrientationsRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Geometry.ProposeOrientations", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::geometry_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Geometry(command),
            reservation: 0,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
}
#[tonic::async_trait]
impl projects_server::Projects for Service {
    async fn storage_maintenance(
        &self,
        req: Request<StorageMaintenanceRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.StorageMaintenance", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Project(command),
            reservation: 0,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn execute(
        &self,
        req: Request<ProjectRequest>,
    ) -> Result<Response<ProjectReply>, Status> {
        let req = self.transfers.resolve(req.into_inner())?;
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::project_request_status(&e))
        })?;
        match self.native.execute(Control::Project(command)).await? {
            Reply::Project(
                response @ spiling_contracts::project::ProjectResponse::Error { .. },
            ) => Err(native::reply_error(Reply::Project(response))),
            Reply::Project(response) => {
                let reply = ProjectReply::try_from(response).map_err(jobs::internal)?;
                Ok(Response::new(self.transfers.stage_reply(reply)?))
            }
            reply => Err(native::reply_error(reply)),
        }
    }
    async fn open(&self, req: Request<OpenProjectRequest>) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.Open", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::project_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Project(command),
            // Open republishes retained per-layout bundles and programs with the
            // scene; admit one maximal result beside the smaller ones.
            reservation: 128 * 1024 * 1024
                + u64::from(MAX_MANUFACTURING_BUNDLE_BYTES)
                + u64::from(MAX_MANUFACTURING_PROGRAM_BYTES),
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn save(&self, req: Request<SaveProjectRequest>) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.Save", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::project_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Project(command),
            reservation: 0,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn import_surface_image_finish(
        &self,
        req: Request<ImportSurfaceImageFinishRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.ImportSurfaceImageFinish", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::project_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Project(command),
            reservation: 0,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn get_surface_image(
        &self,
        req: Request<GetSurfaceImageRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.GetSurfaceImage", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::project_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Project(command),
            reservation: spiling_contracts::surface::MAX_SURFACE_IMAGE_BYTES as u64,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn import_appearance_palette(
        &self,
        req: Request<ImportAppearancePaletteRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.ImportAppearancePalette", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation: 0,
                    },
                )
                .await?,
        ))
    }
    async fn prepare_analysis_fastener(
        &self,
        req: Request<PrepareAnalysisFastenerRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.PrepareAnalysisFastener", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation: 0,
                    },
                )
                .await?,
        ))
    }
    async fn prepare_analysis_face(
        &self,
        req: Request<PrepareAnalysisFaceRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.PrepareAnalysisFace", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation: 0,
                    },
                )
                .await?,
        ))
    }
    async fn get_analysis_result(
        &self,
        req: Request<GetAnalysisResultRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.GetAnalysisResult", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation:
                            spiling_contracts::analysis::mechanics::MAX_MECHANICAL_FIELD_BYTES
                                as u64,
                    },
                )
                .await?,
        ))
    }
    async fn run_analysis(
        &self,
        req: Request<RunAnalysisRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.RunAnalysis", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation:
                            spiling_contracts::analysis::mechanics::MAX_MECHANICAL_FIELD_BYTES
                                as u64,
                    },
                )
                .await?,
        ))
    }
    async fn compare_appearance(
        &self,
        req: Request<CompareAppearanceRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.CompareAppearance", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation: spiling_contracts::appearance::MAX_APPEARANCE_REPORT_BYTES
                            as u64,
                    },
                )
                .await?,
        ))
    }
    async fn get_appearance_report(
        &self,
        req: Request<GetAppearanceReportRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.GetAppearanceReport", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation: spiling_contracts::appearance::MAX_APPEARANCE_REPORT_BYTES
                            as u64,
                    },
                )
                .await?,
        ))
    }
    async fn apply_optical_construction(
        &self,
        req: Request<ApplyOpticalConstructionRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.ApplyOpticalConstruction", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation: 0,
                    },
                )
                .await?,
        ))
    }
    async fn match_stock(
        &self,
        req: Request<MatchStockRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.MatchStock", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation: spiling_contracts::stock::MAX_STOCK_REPORT_BYTES as u64,
                    },
                )
                .await?,
        ))
    }
    async fn compare_optical(
        &self,
        req: Request<CompareOpticalRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.CompareOptical", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation: spiling_contracts::appearance::MAX_APPEARANCE_REPORT_BYTES
                            as u64,
                    },
                )
                .await?,
        ))
    }
    async fn get_optical_report(
        &self,
        req: Request<GetOpticalReportRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Projects.GetOpticalReport", &req);
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::project_request_status(&error))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Project(command),
                        reservation: spiling_contracts::appearance::MAX_APPEARANCE_REPORT_BYTES
                            as u64,
                    },
                )
                .await?,
        ))
    }
}
#[tonic::async_trait]
impl manufacturing_server::Manufacturing for Service {
    async fn evaluate_alternative(
        &self,
        req: Request<EvaluateManufacturingAlternativeRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Manufacturing.EvaluateAlternative", &req);
        self.transfers.resolve_alternative(&mut req)?;
        let command = req.try_into().map_err(|error: String| {
            request_error(spiling_contracts::native::manufacturing_request_status(
                &error,
            ))
        })?;
        Ok(Response::new(
            self.jobs
                .start_native(
                    self.native.clone(),
                    jobs::NativeAdmission {
                        parent,
                        request_id: id,
                        digest,
                        command: Control::Manufacturing(command),
                        reservation: u64::from(MAX_MANUFACTURING_BUNDLE_BYTES)
                            + u64::from(MAX_MANUFACTURING_PROGRAM_BYTES)
                            + u64::from(MAX_REPLAY_DISPLAY_BYTES),
                    },
                )
                .await?,
        ))
    }
    async fn execute(
        &self,
        req: Request<ManufacturingRequest>,
    ) -> Result<Response<ManufacturingReply>, Status> {
        let req = self.transfers.resolve(req.into_inner())?;
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::manufacturing_request_status(&e))
        })?;
        match self.native.execute(Control::Manufacturing(command)).await? {
            Reply::Manufacturing(
                response @ spiling_contracts::manufacturing::ManufacturingResponse::Error { .. },
            ) => Err(native::reply_error(Reply::Manufacturing(response))),
            Reply::Manufacturing(response) => {
                let reply = ManufacturingReply::try_from(response).map_err(jobs::internal)?;
                Ok(Response::new(self.transfers.stage_reply(reply)?))
            }
            reply => Err(native::reply_error(reply)),
        }
    }
    async fn preflight(
        &self,
        req: Request<PreflightManufacturingRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Manufacturing.Preflight", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::manufacturing_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Manufacturing(command),
            reservation: 0,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn compile(
        &self,
        req: Request<CompileManufacturingRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Manufacturing.Compile", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::manufacturing_request_status(&e))
        })?;
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Manufacturing(command),
            reservation: u64::from(MAX_MANUFACTURING_BUNDLE_BYTES),
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn verify(
        &self,
        req: Request<VerifyManufacturingRequest>,
    ) -> Result<Response<Operation>, Status> {
        let mut req = req.into_inner();
        let id = std::mem::take(&mut req.request_id);
        let parent = req.parent.clone();
        let digest = native_digest("Manufacturing.Verify", &req);
        let command = req.try_into().map_err(|e: String| {
            request_error(spiling_contracts::native::manufacturing_request_status(&e))
        })?;
        let output = match &command {
            spiling_contracts::manufacturing::ManufacturingCommand::Inspect { output, .. } => {
                Some(*output)
            }
            _ => None,
        };
        let reservation = u64::from(MAX_MANUFACTURING_BUNDLE_BYTES)
            + u64::from(MAX_MANUFACTURING_PROGRAM_BYTES)
            + if output.is_some_and(|o| o.motion()) {
                u64::from(MAX_REPLAY_DISPLAY_BYTES)
            } else {
                0
            }
            + if output.is_some_and(|o| o.delivery_package()) {
                spiling_contracts::manufacturing::MAX_DELIVERY_PACKAGE_BYTES
            } else {
                0
            };
        let input = jobs::NativeAdmission {
            parent,
            request_id: id,
            digest,
            command: Control::Manufacturing(command),
            reservation,
        };
        Ok(Response::new(
            self.jobs.start_native(self.native.clone(), input).await?,
        ))
    }
    async fn send_to_printer(
        &self,
        req: Request<SendToPrinterRequest>,
    ) -> Result<Response<SendToPrinterReply>, Status> {
        let cmd = spiling_contracts::native::SendToPrinterCommand::try_from(req.into_inner())
            .map_err(|e| {
                request_error(spiling_contracts::native::manufacturing_request_status(&e))
            })?;
        let (asset, delivery_objects) = self
            .native
            .delivery_asset(
                cmd.session_id.clone(),
                cmd.layout_id.clone(),
                cmd.base_revision,
            )
            .await?;
        let timeout = Duration::from_secs(u64::from(cmd.timeout_seconds));
        struct CancelOnDrop(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_guard = CancelOnDrop(cancel.clone());
        let cancel_blocking = cancel.clone();
        let receipt = tokio::task::spawn_blocking(move || -> Result<_, spiling_contracts::manufacturing::ManufacturingError> {
            use spiling_contracts::native::PrinterDeliveryTarget;
            use spiling_manufacturing::delivery::network::*;
            let working_set = resources::manufacturing_working_set()?;
            let receipt = spiling_manufacturing::working_set::scope(working_set, || -> Result<_, spiling_contracts::manufacturing::ManufacturingError> {
                let bundle = asset.decode()?;
                let result =
                    spiling_manufacturing::ManufacturingResult::new(bundle, asset.program.clone())?;
                let inspection = spiling_manufacturing::inspect_bundle(
                    &result,
                    &asset.record.hash,
                    spiling_contracts::manufacturing::VerificationOutput::ReportOnly,
                    &cancel_blocking,
                )?;
                if !inspection.report.verified {
                    return Err(spiling_contracts::manufacturing::ManufacturingError::new(
                        spiling_contracts::manufacturing::ManufacturingErrorCode::VerificationFailed,
                        "cannot deliver an unverified manufacturing artifact to a printer",
                    ));
                }
                if cancel_blocking.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(spiling_contracts::manufacturing::ManufacturingError::new(
                        spiling_contracts::manufacturing::ManufacturingErrorCode::Cancelled,
                        "LAN printer delivery cancelled before transmission",
                    ));
                }
                let receipt = match cmd.target {
                    PrinterDeliveryTarget::Moonraker { target, api_key } => {
                        let program_bytes = asset.program.to_vec().map_err(|error| {
                            spiling_contracts::manufacturing::ManufacturingError::new(
                                spiling_contracts::manufacturing::ManufacturingErrorCode::Io,
                                format!("could not decode program stream for LAN delivery: {error}"),
                            )
                        })?;
                        let sub = prepare_moonraker_submission(
                            &target,
                            &inspection.report,
                            &cmd.filename,
                            &program_bytes,
                        )?;
                        if cancel_blocking.load(std::sync::atomic::Ordering::Relaxed) {
                            return Err(spiling_contracts::manufacturing::ManufacturingError::new(
                                spiling_contracts::manufacturing::ManufacturingErrorCode::Cancelled,
                                "LAN printer delivery cancelled before transmission",
                            ));
                        }
                        execute_moonraker_submission(
                            &target,
                            &sub,
                            &program_bytes,
                            api_key.as_deref(),
                            timeout,
                            &cancel_blocking,
                        )
                    }
                    PrinterDeliveryTarget::BambuLan {
                        target,
                        access_code,
                    } => {
                        let pkg = spiling_manufacturing::delivery_package(
                            &result,
                            &asset.record.hash,
                            &inspection.report,
                            &delivery_objects,
                            &cancel_blocking,
                        )?
                        .ok_or_else(|| {
                            spiling_contracts::manufacturing::ManufacturingError::new(
                                spiling_contracts::manufacturing::ManufacturingErrorCode::InvalidSpecification,
                                "active printer workflow does not produce a Bambu .gcode.3mf package",
                            )
                        })?;
                        let package_bytes = pkg.bytes.to_vec().map_err(|error| {
                            spiling_contracts::manufacturing::ManufacturingError::new(
                                spiling_contracts::manufacturing::ManufacturingErrorCode::Io,
                                format!("could not read Bambu .gcode.3mf package for LAN delivery: {error}"),
                            )
                        })?;
                        let sub = prepare_bambu_lan_submission(
                            &target,
                            &result.bundle.provenance.intent,
                            &inspection.report,
                            &cmd.filename,
                            &package_bytes,
                        )?;
                        if cancel_blocking.load(std::sync::atomic::Ordering::Relaxed) {
                            return Err(spiling_contracts::manufacturing::ManufacturingError::new(
                                spiling_contracts::manufacturing::ManufacturingErrorCode::Cancelled,
                                "LAN printer delivery cancelled before transmission",
                            ));
                        }
                        execute_bambu_lan_submission(
                            &target,
                            &sub,
                            &package_bytes,
                            &access_code,
                            timeout,
                            &cancel_blocking,
                        )
                    }
                    PrinterDeliveryTarget::PrusaLink { target, api_key } => {
                        let program_bytes = asset.program.to_vec().map_err(|error| {
                            spiling_contracts::manufacturing::ManufacturingError::new(
                                spiling_contracts::manufacturing::ManufacturingErrorCode::Io,
                                format!("could not decode program stream for LAN delivery: {error}"),
                            )
                        })?;
                        let sub = prepare_prusalink_submission(
                            &target,
                            &inspection.report,
                            &cmd.filename,
                            &program_bytes,
                        )?;
                        if cancel_blocking.load(std::sync::atomic::Ordering::Relaxed) {
                            return Err(spiling_contracts::manufacturing::ManufacturingError::new(
                                spiling_contracts::manufacturing::ManufacturingErrorCode::Cancelled,
                                "LAN printer delivery cancelled before transmission",
                            ));
                        }
                        execute_prusalink_submission(
                            &target,
                            &sub,
                            &program_bytes,
                            &api_key,
                            timeout,
                            &cancel_blocking,
                        )
                    }
                    PrinterDeliveryTarget::OctoPrint { target, api_key } => {
                        let program_bytes = asset.program.to_vec().map_err(|error| {
                            spiling_contracts::manufacturing::ManufacturingError::new(
                                spiling_contracts::manufacturing::ManufacturingErrorCode::Io,
                                format!("could not decode program stream for LAN delivery: {error}"),
                            )
                        })?;
                        let sub = prepare_octoprint_submission(
                            &target,
                            &inspection.report,
                            &cmd.filename,
                            &program_bytes,
                        )?;
                        if cancel_blocking.load(std::sync::atomic::Ordering::Relaxed) {
                            return Err(spiling_contracts::manufacturing::ManufacturingError::new(
                                spiling_contracts::manufacturing::ManufacturingErrorCode::Cancelled,
                                "LAN printer delivery cancelled before transmission",
                            ));
                        }
                        execute_octoprint_submission(
                            &target,
                            &sub,
                            &program_bytes,
                            &api_key,
                            timeout,
                            &cancel_blocking,
                        )
                    }
                };
                receipt.validate()?;
                Ok(receipt)
            })?;
            Ok(receipt)
        })
        .await
        .map_err(jobs::internal)?
        .map_err(|error| native::domain_tonic(error.into()))?;
        drop(cancel_guard);
        Ok(Response::new(SendToPrinterReply {
            receipt: Some(receipt.try_into().map_err(jobs::internal)?),
        }))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ProjectFault {
    CandidateStaged,
    RowsInserted,
    BeforeCommit,
    AfterCommit,
    BeforePublish,
    TargetPublished,
}
impl ProjectFault {
    fn from_env() -> Result<Option<Self>, Box<dyn std::error::Error>> {
        match std::env::var("SPILING_PROJECT_FAULT") {
            Err(std::env::VarError::NotPresent) => Ok(None),
            Ok(value) => match value.as_str() {
                "candidate_staged" => Ok(Some(Self::CandidateStaged)),
                "rows_inserted" => Ok(Some(Self::RowsInserted)),
                "before_commit" => Ok(Some(Self::BeforeCommit)),
                "after_commit" => Ok(Some(Self::AfterCommit)),
                "before_publish" => Ok(Some(Self::BeforePublish)),
                "target_published" => Ok(Some(Self::TargetPublished)),
                _ => Err("unknown SPILING_PROJECT_FAULT stage".into()),
            },
            Err(error) => Err(error.into()),
        }
    }
    pub(crate) fn matches(self, stage: spiling_core::storage::SaveStage) -> bool {
        matches!(
            (self, stage),
            (
                Self::CandidateStaged,
                spiling_core::storage::SaveStage::Staged
            ) | (
                Self::RowsInserted,
                spiling_core::storage::SaveStage::RowsInserted
            ) | (
                Self::BeforeCommit,
                spiling_core::storage::SaveStage::BeforeCommit
            ) | (
                Self::AfterCommit,
                spiling_core::storage::SaveStage::Committed
            ) | (
                Self::BeforePublish,
                spiling_core::storage::SaveStage::BeforePublish
            ) | (
                Self::TargetPublished,
                spiling_core::storage::SaveStage::Published
            )
        )
    }
}
pub(crate) fn diagnostic(level: &str, event: &str, message: &str) {
    eprintln!(
        "{}",
        serde_json::json!({"level":level,"event":event,"message":message})
    );
}

fn parse_compute_settings(
    backend: Option<std::ffi::OsString>,
    fea: Option<std::ffi::OsString>,
) -> Result<spiling_contracts::compute::ComputeSettings, String> {
    use spiling_contracts::compute::{ComputeBackend, ComputeSettings};
    let parse = |value: std::ffi::OsString| {
        ComputeBackend::parse(value.to_str().ok_or("compute backend must be UTF-8")?)
    };
    let default_backend = backend.map(parse).transpose()?.unwrap_or_default();
    let fea_backend = match fea {
        Some(value) if value == "inherit" => None,
        Some(value) => Some(parse(value)?),
        None => None,
    };
    Ok(ComputeSettings {
        default_backend,
        fea_backend,
    })
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    resources::source_memory_limit(std::env::var_os(resources::SOURCE_MEMORY_ENV))?;
    resources::manufacturing_memory_limit(std::env::var_os(resources::MANUFACTURING_MEMORY_ENV))?;
    let mut args = std::env::args_os().skip(1);
    let mut store = None;
    let mut library_path = None;
    let mut compute_backend = None;
    let mut fea_backend = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--store") if store.is_none() => {
                store = Some(PathBuf::from(args.next().ok_or("store path missing")?))
            }
            Some("--library") if library_path.is_none() => {
                library_path = Some(PathBuf::from(args.next().ok_or("library path missing")?))
            }
            Some("--compute-backend") if compute_backend.is_none() => {
                compute_backend = Some(args.next().ok_or("compute backend missing")?)
            }
            Some("--fea-compute-backend") if fea_backend.is_none() => {
                fea_backend = Some(args.next().ok_or("FEA compute backend missing")?)
            }
            _ => return Err("unexpected or duplicate engine argument".into()),
        }
    }
    let store = store.ok_or("engine requires --store PATH")?;
    let compute_settings = parse_compute_settings(
        compute_backend.or_else(|| std::env::var_os("SPILING_COMPUTE_BACKEND")),
        fea_backend.or_else(|| std::env::var_os("SPILING_FEA_COMPUTE_BACKEND")),
    )?;
    if library_path
        .as_ref()
        .is_some_and(|path| !path.is_absolute())
    {
        return Err("library path must be absolute".into());
    }
    let library = library::LibraryService::new(library_path);
    let (stop, mut stopping) = watch::channel(false);
    let (startup_tx, startup_rx) = tokio::sync::oneshot::channel();
    let eof = stop.clone();
    // An ordinary detached reader thread does not prevent async-runtime shutdown.
    // Tokio stdin uses a blocking pool read that cannot be cancelled while owner stdin is open.
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut input = std::io::BufReader::new(stdin.lock());
        let mut capability = Vec::new();
        let result = (&mut input).take(129).read_until(b'\n', &mut capability);
        let _ = startup_tx.send(result.map(|_| capability));
        let mut byte = [0];
        let _ = input.read(&mut byte);
        eof.send_replace(true);
    });
    let compute_task =
        tokio::task::spawn_blocking(move || spiling_compute::configure(compute_settings));
    let capability = tokio::time::timeout(Duration::from_secs(5), startup_rx).await???;
    if capability.len() != 65
        || capability.last() != Some(&b'\n')
        || !capability[..64].iter().all(u8::is_ascii_hexdigit)
    {
        return Err("invalid startup capability".into());
    }
    let capability = String::from_utf8(capability[..64].to_vec())?;
    let jobs = Jobs::open(&store)?;
    let native = NativeHost::with_library(
        jobs.clone(),
        ProjectFault::from_env()?,
        Some(library.location()),
    );
    let (session_id, _, _) = native.capture().await?;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let compute = compute_task.await??;
    diagnostic(
        "info",
        "compute_selected",
        &format!(
            "default={}:{}; fea={}:{}",
            compute.default_device.backend.as_str(),
            compute.default_device.name,
            compute.fea_device.backend.as_str(),
            compute.fea_device.name,
        ),
    );
    let instance_id = Uuid::new_v4().to_string();
    let info = EngineInfo {
        compute: Some((&compute).try_into().map_err(jobs::internal)?),
        instance_id: instance_id.clone(),
        engine_build: spiling_contracts::ENGINE_BUILD_ID.into(),
        pid: std::process::id(),
        kernel: spiling_contracts::geometry::KERNEL_NAME.into(),
        geometry_capabilities: [
            "step_native_trimmed_v2",
            "native_geometry_queries_v2",
            "native_bed_contact_v1",
            "multi_instance_scene_v1",
            "mesh_chunks_v1",
            "native_plane_section_v1",
            "native_vertical_rectangular_wall_v1",
            "native_vertical_cylinder_face_v1",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        session_id: session_id.as_str().to_owned(),
        kernel_identity: Some(
            spiling_contracts::geometry::KernelIdentity {
                name: spiling_contracts::geometry::KERNEL_NAME.into(),
                version: spiling_geometry::KERNEL_VERSION.into(),
                revision: spiling_geometry::KERNEL_REVISION.into(),
            }
            .try_into()
            .map_err(jobs::internal)?,
        ),
        geometry_limits: Some(
            spiling_contracts::geometry::GeometryLimits::FROZEN
                .try_into()
                .map_err(jobs::internal)?,
        ),
        project_capabilities: [
            spiling_contracts::PROJECT_FORMAT_CAPABILITY,
            "project_transactions_v1",
            "project_read_only_v1",
            "source_face_surface_finish_v3",
            "surface_image_assets_v1",
            "source_bound_process_v3",
            "appearance_palette_study_c1a",
            "optical_construction_reference_study_v1",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        manufacturing_capabilities: [
            "planar_software_compile_v1",
            "independent_program_replay_v1",
            "immutable_bundle_bytestream_v1",
            spiling_contracts::MANUFACTURING_SCHEMA_CAPABILITY,
            "mapped_image_relief_v1",
            "varying_z_material_domains_v1",
            "bounded_vertical_rib_construction_v1",
            "bounded_cylindrical_rib_construction_v1",
            "fixed_dual_material_routing_v1",
            "whole_occurrence_layer_cycles_v1",
            "source_bound_surface_color_construction_v1",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        max_message_bytes: MAX_CONTROL_BYTES,
        max_artifact_bytes: MAX_ARTIFACT_BYTES,
    };
    let startup = StartupInfo {
        endpoint: format!("http://{}", listener.local_addr()?),
        instance_id,
        pid: info.pid,
    };
    println!("{}", serde_json::to_string(&startup)?);
    let service = Service {
        jobs,
        native,
        info,
        stop,
        observers: Arc::new(Semaphore::new(16)),
        downloads: Arc::new(Semaphore::new(8)),
        transfers: transfer::Transfers::default(),
    };
    let authenticate = move |request: Request<()>| -> Result<Request<()>, Status> {
        if request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            != Some(capability.as_str())
        {
            return Err(Status::unauthenticated("invalid launch capability"));
        }
        Ok(request)
    };
    let shutdown_jobs = service.jobs.clone();
    let mut drain_signal = stopping.clone();
    let shutdown_native = service.native.clone();
    let server = tonic::transport::Server::builder()
        .max_concurrent_streams(32)
        .add_service(tonic::service::interceptor::InterceptedService::new(
            engine_server::EngineServer::new(service.clone())
                .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
                .max_encoding_message_size(MAX_CONTROL_BYTES as usize),
            authenticate.clone(),
        ))
        .add_service(tonic::service::interceptor::InterceptedService::new(
            operations_server::OperationsServer::new(service.clone())
                .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
                .max_encoding_message_size(MAX_CONTROL_BYTES as usize),
            authenticate.clone(),
        ))
        .add_service(tonic::service::interceptor::InterceptedService::new(
            byte_stream_server::ByteStreamServer::new(service.clone())
                .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
                .max_encoding_message_size(MAX_CONTROL_BYTES as usize),
            authenticate.clone(),
        ))
        .add_service(tonic::service::interceptor::InterceptedService::new(
            geometry_server::GeometryServer::new(service.clone())
                .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
                .max_encoding_message_size(MAX_CONTROL_BYTES as usize),
            authenticate.clone(),
        ))
        .add_service(tonic::service::interceptor::InterceptedService::new(
            projects_server::ProjectsServer::new(service.clone())
                .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
                .max_encoding_message_size(MAX_CONTROL_BYTES as usize),
            authenticate.clone(),
        ))
        .add_service(tonic::service::interceptor::InterceptedService::new(
            manufacturing_server::ManufacturingServer::new(service.clone())
                .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
                .max_encoding_message_size(MAX_CONTROL_BYTES as usize),
            authenticate.clone(),
        ))
        .add_service(tonic::service::interceptor::InterceptedService::new(
            libraries_server::LibrariesServer::new(library)
                .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
                .max_encoding_message_size(
                    spiling_contracts::hardware::MAX_HARDWARE_CATALOG_BYTES as usize,
                ),
            authenticate.clone(),
        ))
        .add_service(tonic::service::interceptor::InterceptedService::new(
            artifacts_server::ArtifactsServer::new(service)
                .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
                .max_encoding_message_size(MAX_CONTROL_BYTES as usize),
            authenticate,
        ))
        .serve_with_incoming_shutdown(grpc_incoming(listener), async move {
            if !*stopping.borrow() {
                let _ = stopping.changed().await;
            }
        });
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result?,
        _ = drain_signal.changed() => {
            // Bound drain time even when a consumer holds an unread stream.
            if let Ok(result) = tokio::time::timeout(Duration::from_secs(2), &mut server).await { result?; }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(12), shutdown_native.shutdown()).await;
    shutdown_jobs.interrupt_all().await?;
    Ok(())
}

fn main() -> std::process::ExitCode {
    // Before any runtime or worker thread allocates.
    resources::configure_allocator();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!(
                "{}",
                serde_json::json!({"level":"error", "event":"engine_exit", "message":error.to_string()})
            );
            return std::process::ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!(
                "{}",
                serde_json::json!({"level":"error", "event":"engine_exit", "message":error.to_string()})
            );
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod transport_tests {
    use super::grpc_incoming;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_stream::StreamExt;

    #[test]
    fn compute_launch_preferences_are_strict_and_inheritable() {
        use spiling_contracts::compute::{ComputeBackend, ComputeSettings};
        assert_eq!(
            super::parse_compute_settings(None, None).unwrap(),
            ComputeSettings::default()
        );
        let settings =
            super::parse_compute_settings(Some("vulkan".into()), Some("inherit".into())).unwrap();
        assert_eq!(settings.default_backend, ComputeBackend::Vulkan);
        assert_eq!(settings.fea_backend, None);
        let settings =
            super::parse_compute_settings(Some("metal".into()), Some("dx12".into())).unwrap();
        assert_eq!(settings.default_backend, ComputeBackend::Metal);
        assert_eq!(settings.fea_backend, Some(ComputeBackend::Dx12));
        let settings =
            super::parse_compute_settings(Some("cpu".into()), Some("auto".into())).unwrap();
        assert_eq!(settings.fea_backend, Some(ComputeBackend::Auto));
        assert!(super::parse_compute_settings(Some("inherit".into()), None).is_err());
        assert!(super::parse_compute_settings(None, Some("unknown".into())).is_err());
    }

    #[tokio::test]
    async fn accepted_grpc_socket_disables_nagle() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let mut incoming = grpc_incoming(listener);
            let (client, accepted) = tokio::join!(TcpStream::connect(address), incoming.next());
            let _client = client.unwrap();
            let accepted = accepted.unwrap().unwrap();
            assert!(accepted.nodelay().unwrap());
        })
        .await
        .expect("loopback connection timed out");
    }
}
