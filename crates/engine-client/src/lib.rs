// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Shared gRPC client. RPC cancellation does not own accepted operations or the process.
pub mod export;
mod library;
mod native;
pub use native::NativeOperationWatch;
pub use spiling_chunks::ChunkSource;
#[cfg(test)]
mod tests;

use sha2::{Digest, Sha256};
use spiling_contracts::{
    Hello, MAX_ARTIFACT_BYTES, MAX_CONTROL_BYTES, StartupInfo,
    google::{bytestream::*, longrunning::*},
    metadata,
    rpc::*,
};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    time::timeout,
};
use tonic::{
    Request, Status,
    transport::{Channel, Endpoint},
};
use uuid::Uuid;

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("engine I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("engine startup JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("engine transport: {0}")]
    Transport(#[from] tonic::transport::Error),
    #[error("engine RPC: {0}")]
    Rpc(#[from] Status),
    #[error("engine contract: {0}")]
    Protocol(String),
    #[error("engine exchange timed out")]
    Timeout,
    #[error("geometry: {0}")]
    Geometry(#[from] spiling_contracts::geometry::GeometryError),
    #[error("project: {0}")]
    Project(#[from] spiling_contracts::project::ProjectError),
    #[error("library: {0}")]
    Library(#[from] spiling_contracts::library::LibraryError),
    #[error("manufacturing: {0}")]
    Manufacturing(#[from] spiling_contracts::manufacturing::ManufacturingError),
    #[error("invalid local request: {0}")]
    InvalidRequest(String),
    #[error("engine exited: {0}")]
    UnexpectedExit(String),
}

impl ClientError {
    /// RPC observations do not own accepted work or child lifetime. Domain failures,
    /// bad local input and individual call deadlines leave the session usable.
    pub fn is_fatal(&self) -> bool {
        !matches!(
            self,
            Self::Geometry(_)
                | Self::Library(_)
                | Self::Project(_)
                | Self::Manufacturing(_)
                | Self::InvalidRequest(_)
                | Self::Timeout
                | Self::Rpc(_)
        )
    }
}

/// Cloneable RPC access without process ownership. Dropping a call never kills the child.
#[derive(Clone)]
pub struct EngineRpc {
    channel: Channel,
    bulk_channel: Channel,
    capability: String,
}
impl EngineRpc {
    fn request<T>(&self, value: T) -> Request<T> {
        self.request_with_timeout(value, REQUEST_TIMEOUT)
    }
    fn request_with_timeout<T>(&self, value: T, timeout: Duration) -> Request<T> {
        let mut request = Request::new(value);
        request.metadata_mut().insert(
            "authorization",
            self.capability
                .parse()
                .expect("validated hexadecimal capability"),
        );
        request.set_timeout(timeout);
        request
    }
    fn engine(&self) -> engine_client::EngineClient<Channel> {
        engine_client::EngineClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
            .max_encoding_message_size(MAX_CONTROL_BYTES as usize)
    }
    fn operations(&self) -> operations_client::OperationsClient<Channel> {
        operations_client::OperationsClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
            .max_encoding_message_size(MAX_CONTROL_BYTES as usize)
    }
    fn artifacts(&self) -> artifacts_client::ArtifactsClient<Channel> {
        artifacts_client::ArtifactsClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
            .max_encoding_message_size(MAX_CONTROL_BYTES as usize)
    }
    pub async fn name_colors(
        &self,
        request: &spiling_contracts::color_naming::ColorNamingRequest,
    ) -> Result<spiling_contracts::color_naming::ColorNamingResponse, ClientError> {
        let wire = spiling_contracts::rpc::NameColorsRequest::try_from(request)
            .map_err(ClientError::Protocol)?;
        let reply = self
            .engine()
            .name_colors(self.request(wire))
            .await?
            .into_inner();
        let reply = spiling_contracts::color_naming::ColorNamingResponse::try_from(reply)
            .map_err(ClientError::Protocol)?;
        if reply.mode != request.mode
            || reply
                .colors
                .iter()
                .map(|v| v.srgb8)
                .ne(request.colors.iter().copied())
        {
            return Err(ClientError::Protocol(
                "color names do not match requested samples/mode".into(),
            ));
        }
        Ok(reply)
    }
    pub async fn info(&self) -> Result<EngineInfo, ClientError> {
        Ok(self
            .engine()
            .get_engine_info(self.request(()))
            .await?
            .into_inner())
    }
    pub async fn run_diagnostic(
        &self,
        request: RunDiagnosticRequest,
    ) -> Result<Operation, ClientError> {
        Ok(self
            .engine()
            .run_diagnostic(self.request(request))
            .await?
            .into_inner())
    }
    pub async fn get_operation(&self, name: impl Into<String>) -> Result<Operation, ClientError> {
        Ok(self
            .operations()
            .get_operation(self.request(GetOperationRequest { name: name.into() }))
            .await?
            .into_inner())
    }
    pub async fn cancel_operation(&self, name: impl Into<String>) -> Result<(), ClientError> {
        self.operations()
            .cancel_operation(self.request(CancelOperationRequest { name: name.into() }))
            .await?;
        Ok(())
    }
    pub async fn list_operations(
        &self,
        request: ListOperationsRequest,
    ) -> Result<ListOperationsResponse, ClientError> {
        Ok(self
            .operations()
            .list_operations(self.request(request))
            .await?
            .into_inner())
    }
    pub async fn wait_operation(
        &self,
        name: impl Into<String>,
        duration: Duration,
    ) -> Result<Operation, ClientError> {
        let mut request = self.request(WaitOperationRequest {
            name: name.into(),
            timeout: Some(prost_types_duration(duration)),
        });
        request.set_timeout(duration.min(Duration::from_secs(30)) + Duration::from_secs(1));
        Ok(self
            .operations()
            .wait_operation(request)
            .await?
            .into_inner())
    }
    pub async fn watch_operation(
        &self,
        name: impl Into<String>,
    ) -> Result<tonic::Streaming<Operation>, ClientError> {
        let mut request = self.request(WatchOperationRequest { name: name.into() });
        // A watch is explicitly long lived, unlike unary acceptance/status calls.
        request.metadata_mut().remove("grpc-timeout");
        Ok(self.engine().watch_operation(request).await?.into_inner())
    }
    pub async fn get_artifact(&self, name: impl Into<String>) -> Result<Artifact, ClientError> {
        Ok(self
            .artifacts()
            .get_artifact(self.request(GetArtifactRequest { name: name.into() }))
            .await?
            .into_inner())
    }
    pub async fn read_artifact_range(
        &self,
        request: ReadRequest,
    ) -> Result<tonic::Streaming<ReadResponse>, ClientError> {
        Ok(
            byte_stream_client::ByteStreamClient::new(self.bulk_channel.clone())
                .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
                .read(self.request(request))
                .await?
                .into_inner(),
        )
    }
    /// Upload content too large for one control frame through ByteStream and
    /// return the reference the request carries instead.
    pub async fn upload_staged(&self, bytes: Vec<u8>) -> Result<StagedBlob, ClientError> {
        use spiling_contracts::native::transfer;
        let blob = transfer::staged_blob(&bytes);
        let name = transfer::upload_resource_name(&Uuid::new_v4(), &blob)
            .map_err(ClientError::InvalidRequest)?;
        let bytes: std::sync::Arc<[u8]> = bytes.into();
        let fragments = bytes.len().div_ceil(transfer::STAGED_FRAGMENT_BYTES);
        let requests = tokio_stream::iter((0..fragments).map(move |index| {
            let start = index * transfer::STAGED_FRAGMENT_BYTES;
            let end = (start + transfer::STAGED_FRAGMENT_BYTES).min(bytes.len());
            WriteRequest {
                resource_name: if index == 0 {
                    name.clone()
                } else {
                    String::new()
                },
                write_offset: start as i64,
                finish_write: index + 1 == fragments,
                data: bytes[start..end].to_vec(),
            }
        }));
        let response = byte_stream_client::ByteStreamClient::new(self.bulk_channel.clone())
            .max_encoding_message_size(MAX_CONTROL_BYTES as usize)
            .max_decoding_message_size(MAX_CONTROL_BYTES as usize)
            .write(self.request(requests))
            .await?
            .into_inner();
        if u64::try_from(response.committed_size).ok() != Some(blob.size_bytes) {
            return Err(ClientError::Protocol(
                "staged upload committed a different size".into(),
            ));
        }
        Ok(blob)
    }
    /// Read one staged download and check its exact size and SHA-256.
    pub async fn fetch_staged(&self, blob: &StagedBlob) -> Result<Vec<u8>, ClientError> {
        use spiling_contracts::native::transfer;
        let name = transfer::blob_resource_name(blob).map_err(ClientError::Protocol)?;
        let size = usize::try_from(blob.size_bytes)
            .map_err(|_| ClientError::Protocol("staged download exceeds address width".into()))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| ClientError::Protocol("staged download allocation failed".into()))?;
        let mut stream = self
            .read_artifact_range(ReadRequest {
                resource_name: name,
                read_offset: 0,
                read_limit: 0,
            })
            .await?;
        while let Some(fragment) = stream.message().await? {
            if fragment.data.is_empty()
                || fragment.data.len() > transfer::STAGED_FRAGMENT_BYTES
                || bytes.len() + fragment.data.len() > size
            {
                return Err(ClientError::Protocol(
                    "staged download fragment range invalid".into(),
                ));
            }
            bytes.extend_from_slice(&fragment.data);
        }
        transfer::verify_staged_bytes(blob, &bytes).map_err(ClientError::Protocol)?;
        Ok(bytes)
    }
    pub async fn read_artifact(&self, artifact: &Artifact) -> Result<Vec<u8>, ClientError> {
        self.read_bounded_artifact(
            &artifact.name,
            artifact.size_bytes,
            &artifact.sha256,
            u64::from(MAX_ARTIFACT_BYTES),
        )
        .await
    }

    async fn read_bounded_artifact(
        &self,
        name: &str,
        size_bytes: u64,
        sha256: &str,
        limit: u64,
    ) -> Result<Vec<u8>, ClientError> {
        let bytes = self.read_sized_artifact(name, size_bytes, limit).await?;
        if format!("{:x}", Sha256::digest(&bytes)) != sha256 {
            return Err(ClientError::Protocol(
                "artifact size/checksum mismatch".into(),
            ));
        }
        Ok(bytes)
    }

    // Packed-format validators own hashing; keep transfer sizing separate so a
    // checked replay is not hashed once here and again by its packed validator.
    pub(crate) async fn read_sized_artifact(
        &self,
        name: &str,
        size_bytes: u64,
        limit: u64,
    ) -> Result<Vec<u8>, ClientError> {
        if size_bytes > limit || usize::try_from(size_bytes).is_err() {
            return Err(ClientError::Protocol(
                "artifact exceeds client allocation limit".into(),
            ));
        }
        let mut stream = self
            .read_artifact_range(ReadRequest {
                resource_name: name.to_owned(),
                read_offset: 0,
                read_limit: 0,
            })
            .await?;
        let mut bytes = Vec::with_capacity(size_bytes as usize);
        while let Some(fragment) = stream.message().await? {
            if fragment.data.is_empty()
                || fragment.data.len() > 1024 * 1024
                || fragment.data.len() > (size_bytes as usize).saturating_sub(bytes.len())
            {
                return Err(ClientError::Protocol(
                    "artifact fragment range invalid".into(),
                ));
            }
            bytes.extend_from_slice(&fragment.data);
        }
        if bytes.len() as u64 != size_bytes {
            return Err(ClientError::Protocol(
                "artifact size/checksum mismatch".into(),
            ));
        }
        Ok(bytes)
    }
    pub async fn triangle(&self) -> Result<Vec<u8>, ClientError> {
        let op = self
            .run_diagnostic(RunDiagnosticRequest {
                parent: "diagnostics/default".into(),
                request_id: Uuid::new_v4().to_string(),
                chunk_count: 1,
                delay_ms: 0,
                chunk_bytes: 64,
                input_revision: "diagnostic".into(),
            })
            .await?;
        let mut watch = self.watch_operation(op.name).await?;
        while let Some(op) = watch.message().await? {
            if op.done {
                if let Some(operation::Result::Error(error)) = &op.result {
                    return Err(ClientError::Protocol(error.message.clone()));
                }
                let meta = metadata(&op).map_err(ClientError::Protocol)?;
                return self
                    .read_artifact(
                        meta.outputs.first().ok_or_else(|| {
                            ClientError::Protocol("triangle artifact missing".into())
                        })?,
                    )
                    .await;
            }
        }
        Err(ClientError::Protocol(
            "watch ended without terminal operation".into(),
        ))
    }
}
fn prost_types_duration(value: Duration) -> prost_types::Duration {
    prost_types::Duration {
        seconds: value.as_secs().min(30) as i64,
        nanos: value.subsec_nanos() as i32,
    }
}

fn validate_engine_cutover(hello: &Hello) -> Result<(), ClientError> {
    let required = [
        (&hello.geometry_capabilities, "step_native_trimmed_v2"),
        (&hello.geometry_capabilities, "native_geometry_queries_v2"),
        (&hello.geometry_capabilities, "native_bed_contact_v1"),
        (
            &hello.geometry_capabilities,
            "native_vertical_rectangular_wall_v1",
        ),
        (
            &hello.geometry_capabilities,
            "native_vertical_cylinder_face_v1",
        ),
        (
            &hello.project_capabilities,
            spiling_contracts::PROJECT_FORMAT_CAPABILITY,
        ),
        (&hello.project_capabilities, "source_face_surface_finish_v3"),
        (&hello.project_capabilities, "surface_image_assets_v1"),
        (&hello.project_capabilities, "source_bound_process_v3"),
        (&hello.project_capabilities, "appearance_palette_study_c1a"),
        (
            &hello.project_capabilities,
            "optical_construction_reference_study_v1",
        ),
        (
            &hello.manufacturing_capabilities,
            spiling_contracts::MANUFACTURING_SCHEMA_CAPABILITY,
        ),
        (&hello.manufacturing_capabilities, "mapped_image_relief_v1"),
        (
            &hello.manufacturing_capabilities,
            "fixed_dual_material_routing_v1",
        ),
        (
            &hello.manufacturing_capabilities,
            "whole_occurrence_layer_cycles_v1",
        ),
        (
            &hello.manufacturing_capabilities,
            "varying_z_material_domains_v1",
        ),
        (
            &hello.manufacturing_capabilities,
            "bounded_vertical_rib_construction_v1",
        ),
        (
            &hello.manufacturing_capabilities,
            "bounded_cylindrical_rib_construction_v1",
        ),
    ];
    if hello.engine_build != spiling_contracts::ENGINE_BUILD_ID
        || hello.kernel != spiling_contracts::geometry::KERNEL_NAME
        || hello.kernel_identity.name != spiling_contracts::geometry::KERNEL_NAME
        || required.iter().any(|(capabilities, expected)| {
            !capabilities.iter().any(|value| value.as_str() == *expected)
        })
    {
        return Err(ClientError::Protocol(
            "engine build, native kernel or source-bound authoring format/API capabilities mismatch".into(),
        ));
    }
    Ok(())
}

pub struct EngineClient {
    child: Child,
    _liveness: ChildStdin,
    rpc: EngineRpc,
    hello: Hello,
    _temporary_store: Option<tempfile::TempDir>,
}
impl EngineClient {
    pub async fn spawn(path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let directory = tempfile::tempdir()?;
        let mut client = Self::spawn_in(path, directory.path()).await?;
        client._temporary_store = Some(directory);
        Ok(client)
    }
    pub async fn spawn_in(
        path: impl AsRef<Path>,
        store: impl AsRef<Path>,
    ) -> Result<Self, ClientError> {
        Self::spawn_command(Command::new(path.as_ref()), store).await
    }

    /// Start the same supervised engine with caller-scoped environment/arguments.
    /// The client still owns authentication, storage, stdio and child cleanup.
    pub async fn spawn_command_with_compute(
        mut command: Command,
        store: impl AsRef<Path>,
        settings: spiling_contracts::compute::ComputeSettings,
    ) -> Result<Self, ClientError> {
        command
            .arg("--compute-backend")
            .arg(settings.default_backend.as_str())
            .arg("--fea-compute-backend")
            .arg(
                settings
                    .fea_backend
                    .map_or("inherit", |backend| backend.as_str()),
            );
        let client = Self::spawn_command(command, store).await?;
        if client.hello().compute.settings != settings {
            return Err(ClientError::Protocol(
                "engine compute settings differ from launch".into(),
            ));
        }
        Ok(client)
    }

    pub async fn spawn_command(
        mut command: Command,
        store: impl AsRef<Path>,
    ) -> Result<Self, ClientError> {
        let mut child = command
            .arg("--store")
            .arg(store.as_ref())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let result = async {
            let mut input = child
                .stdin
                .take()
                .ok_or_else(|| ClientError::Protocol("stdin missing".into()))?;
            let output = child
                .stdout
                .take()
                .ok_or_else(|| ClientError::Protocol("stdout missing".into()))?;
            let capability = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            input
                .write_all(format!("{capability}\n").as_bytes())
                .await?;
            input.flush().await?;
            let mut line = Vec::new();
            let reader = BufReader::new(output);
            timeout(
                REQUEST_TIMEOUT,
                reader.take(4097).read_until(b'\n', &mut line),
            )
            .await
            .map_err(|_| ClientError::Timeout)??;
            if line.len() > 4096 || line.last() != Some(&b'\n') {
                return Err(ClientError::Protocol(
                    "invalid bounded startup response".into(),
                ));
            }
            let startup: StartupInfo = serde_json::from_slice(&line)?;
            let address = startup
                .endpoint
                .strip_prefix("http://")
                .and_then(|s| s.parse::<std::net::SocketAddrV4>().ok())
                .ok_or_else(|| ClientError::Protocol("invalid local endpoint".into()))?;
            if *address.ip() != std::net::Ipv4Addr::LOCALHOST
                || address.port() == 0
                || Some(startup.pid) != child.id()
            {
                return Err(ClientError::Protocol(
                    "startup child identity invalid".into(),
                ));
            }
            let endpoint =
                Endpoint::from_shared(startup.endpoint)?.connect_timeout(REQUEST_TIMEOUT);
            let channel = endpoint.connect().await?;
            let bulk_channel = endpoint.connect().await?;
            let rpc = EngineRpc {
                channel,
                bulk_channel,
                capability,
            };
            let info = rpc.info().await?;
            if info.pid != startup.pid
                || info.instance_id != startup.instance_id
                || info.max_message_bytes != MAX_CONTROL_BYTES
                || info.max_artifact_bytes != MAX_ARTIFACT_BYTES
            {
                return Err(ClientError::Protocol(
                    "engine readiness identity/limits invalid".into(),
                ));
            }
            let hello = Hello::try_from(info).map_err(ClientError::Protocol)?;
            validate_engine_cutover(&hello)?;
            if hello.geometry_limits != spiling_contracts::geometry::GeometryLimits::FROZEN {
                return Err(ClientError::Protocol(
                    "native geometry limits mismatch".into(),
                ));
            }
            Ok((input, rpc, hello))
        }
        .await;
        match result {
            Ok((input, rpc, hello)) => Ok(Self {
                child,
                _liveness: input,
                rpc,
                hello,
                _temporary_store: None,
            }),
            Err(error) => {
                let _ = child.start_kill();
                let _ = timeout(REQUEST_TIMEOUT, child.wait()).await;
                Err(error)
            }
        }
    }
    pub fn hello(&self) -> &Hello {
        &self.hello
    }
    pub fn rpc(&self) -> EngineRpc {
        self.rpc.clone()
    }
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }
    pub async fn status(&mut self) -> Result<bool, ClientError> {
        Ok(self.child.try_wait()?.is_none())
    }
    /// Observe and reap an actual child exit, including fault-injected native exits.
    pub async fn wait_exit(&mut self) -> Result<std::process::ExitStatus, ClientError> {
        timeout(REQUEST_TIMEOUT, self.child.wait())
            .await
            .map_err(|_| ClientError::Timeout)?
            .map_err(ClientError::Io)
    }
    pub async fn ping(&self) -> Result<(), ClientError> {
        self.rpc.info().await?;
        Ok(())
    }
    pub async fn triangle(&self) -> Result<Vec<u8>, ClientError> {
        self.rpc.triangle().await
    }
    pub async fn shutdown(&mut self) -> Result<(), ClientError> {
        self.rpc.engine().shutdown(self.rpc.request(())).await?;
        let status = timeout(REQUEST_TIMEOUT, self.child.wait())
            .await
            .map_err(|_| ClientError::Timeout)??;
        if !status.success() {
            return Err(ClientError::UnexpectedExit(status.to_string()));
        }
        Ok(())
    }
    pub async fn terminate(&mut self) -> Result<(), ClientError> {
        if self.child.try_wait()?.is_none() {
            self.child.start_kill()?;
            timeout(REQUEST_TIMEOUT, self.child.wait())
                .await
                .map_err(|_| ClientError::Timeout)??;
        }
        Ok(())
    }
}

pub mod hardware;
