// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Frontend orchestration of native manufacturing. No planner, verifier or G-code parser.
use spiling_contracts::{
    ArtifactView,
    geometry::{NativePath, SessionId},
    manufacturing::*,
    project::ProjectInfo,
};
use spiling_engine_client::{ClientError, EngineRpc, export::OutputDirectory};
use std::{io::Read, path::PathBuf, sync::Arc};

#[derive(Debug, Clone)]
pub struct LoadedIntent {
    pub nonce: u64,
    pub label: String,
    pub intent: Arc<ManufacturingIntent>,
}
#[derive(Debug, Clone)]
pub struct LoadedMaterial {
    pub nonce: u64,
    pub label: String,
    pub project: spiling_contracts::project::ProjectId,
    pub revision: spiling_contracts::project::ProjectRevision,
    pub session: SessionId,
    pub selection: MaterialProfileSelection,
}
#[derive(Debug, Clone)]
pub struct LoadedCatalog {
    pub nonce: u64,
    pub label: String,
    pub project: spiling_contracts::project::ProjectId,
    pub session: SessionId,
    pub catalog: Arc<MaterialCatalog>,
}
#[derive(Debug, Clone)]
pub struct MaterialReview {
    pub project: spiling_contracts::project::ProjectId,
    pub session: SessionId,
    pub request: Arc<MaterialReviewRequest>,
    pub report: MaterialReviewReport,
}
impl MaterialReview {
    pub fn current(&self, project: &ProjectInfo, session: &SessionId) -> bool {
        self.project == project.project_id
            && self.session == *session
            && self.report.input_revision == project.revision
    }
}
#[derive(Debug, Clone)]
pub struct Capture {
    pub layout_id: spiling_contracts::project::PrintLayoutId,
    pub nonce: u64,
    pub session: SessionId,
    pub observed_revision: spiling_contracts::project::ProjectRevision,
    pub record: ManufacturingArtifactRecord,
    pub report: VerificationReport,
    pub provenance: ManufacturingInspectionProvenance,
    pub resource: ArtifactView,
    pub replay: Option<ReplayDisplayDescriptor>,
    /// The verified firmware delivery package, for printers that take one.
    pub package: Option<spiling_contracts::manufacturing::DeliveryPackageDescriptor>,
}
#[derive(Debug, Clone)]
pub struct Review {
    pub capture: Arc<Capture>,
    pub bundle: Arc<ManufacturingBundle>,
    pub motion: Option<spiling_chunks::ChunkSource>,
    pub display: Option<Arc<crate::replay::Replay>>,
    /// Why a verified result has no toolpath preview, when it has none.
    pub display_note: Option<String>,
}
/// A report-only inspection carries no actual-motion document.
pub const PREVIEW_OMITTED: &str = "Toolpaths were not requested for this inspection. Verification passed and export is available.";
#[derive(Debug, Clone)]
pub struct InspectedOption {
    pub project: spiling_contracts::project::ProjectId,
    pub revision: spiling_contracts::project::ProjectRevision,
    pub session: SessionId,
    pub option: spiling_contracts::project::ManufacturingOption,
}
#[derive(Debug, Clone)]
pub struct AppliedSettings {
    pub interior_edit: Option<spiling_contracts::manufacturing::InteriorToolPolicyEdit>,
    pub nonce: u64,
    pub project: spiling_contracts::project::ProjectId,
    pub session: SessionId,
    pub base_revision: spiling_contracts::project::ProjectRevision,
    pub revision: spiling_contracts::project::ProjectRevision,
    pub intent: Arc<ManufacturingIntent>,
}
#[derive(Debug, Clone, Default)]
pub struct State {
    pub interior_opportunity: Option<spiling_contracts::manufacturing::InteriorPolicyOpportunity>,
    pub layout_id: Option<spiling_contracts::project::PrintLayoutId>,
    pub context_hash: Option<spiling_contracts::geometry::SourceHash>,
    pub alternative: Option<Arc<ManufacturingAlternativeEvaluation>>,
    pub alternative_review: Option<Arc<Review>>,
    pub reference_review: Option<Arc<Review>>,
    pub alternative_loading: bool,
    pub inspected_option: Option<Arc<InspectedOption>>,
    pub applied_settings: Option<Arc<AppliedSettings>>,
    pub revision: Option<(
        spiling_contracts::project::ProjectId,
        spiling_contracts::project::ProjectRevision,
    )>,
    pub intent: Option<Arc<ManufacturingIntent>>,
    pub artifact: Option<ManufacturingArtifactRecord>,
    pub resource: Option<ArtifactView>,
    pub loaded: Option<Arc<LoadedIntent>>,
    pub loaded_material: Option<Arc<LoadedMaterial>>,
    pub loaded_catalog: Option<Arc<LoadedCatalog>>,
    pub preflight: Option<Arc<PreflightReport>>,
    pub material_review: Option<Arc<MaterialReview>>,
    pub capture: Option<Arc<Capture>>,
    pub review: Option<Arc<Review>>,
    pub retired_display_bytes: usize,
    pub loading: bool,
    pub export_busy: bool,
    pub last_export: Option<String>,
}
impl State {
    pub fn current_capture(
        &self,
        project: &ProjectInfo,
        session: &SessionId,
    ) -> Option<&Arc<Capture>> {
        self.capture.as_ref().filter(|c| {
            &c.session == session
                && c.layout_id == project.layout_id
                && self.layout_id.as_ref() == Some(&project.layout_id)
                && c.provenance.project_id == project.project_id
                && c.observed_revision == project.revision
                && self.artifact.as_ref() == Some(&c.record)
                && self.resource.as_ref() == Some(&c.resource)
        })
    }
    pub fn display_bytes(&self) -> usize {
        let reviews = [
            self.review.as_ref(),
            self.reference_review.as_ref(),
            self.alternative_review.as_ref(),
        ];
        let displays = reviews
            .iter()
            .flatten()
            .filter_map(|review| review.display.as_ref())
            .map(|display| (display, display.owned_bytes));
        self.retired_display_bytes.max(unique_bytes(displays))
    }
    pub fn invalidate(&mut self) {
        // Conservatively retain the prior GPU charge until this engine session ends.
        self.retired_display_bytes = self.display_bytes();
        self.material_review = None;
        self.capture = None;
        self.review = None;
        self.last_export = None;
        self.loading = false;
    }
}
fn unique_bytes<'value, Value: 'value>(
    values: impl Iterator<Item = (&'value Arc<Value>, usize)>,
) -> usize {
    let mut seen = Vec::new();
    let mut total = 0;
    for (value, bytes) in values {
        let pointer = Arc::as_ptr(value);
        if !seen.contains(&pointer) {
            seen.push(pointer);
            total += bytes;
        }
    }
    total
}
fn invalid(message: impl Into<String>) -> ClientError {
    ClientError::InvalidRequest(message.into())
}
fn read_declaration(path: &NativePath) -> Result<(Vec<u8>, String), String> {
    read_declaration_within(path, MAX_PROFILE_JSON_BYTES)
}
fn read_declaration_within(path: &NativePath, limit: u32) -> Result<(Vec<u8>, String), String> {
    let path = PathBuf::from(path.to_os_string().map_err(|e| e.to_string())?);
    let file = std::fs::File::open(&path).map_err(|e| format!("Cannot open declaration: {e}"))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Declaration must be a regular JSON file".into());
    }
    let mut bytes = Vec::new();
    file.take(u64::from(limit) + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > limit as usize {
        return Err("Declaration exceeds its JSON byte limit".into());
    }
    let label = spiling_contracts::geometry::bounded_text(
        &path.file_name().unwrap_or_default().to_string_lossy(),
        256,
    );
    Ok((bytes, label))
}
pub fn read_intent(path: &NativePath) -> Result<(Arc<ManufacturingIntent>, String), String> {
    let (bytes, label) = read_declaration_within(path, MAX_INTENT_JSON_BYTES)?;
    let intent = decode_intent(&bytes).map_err(|e| e.to_string())?;
    Ok((Arc::new(intent), label))
}
pub fn read_material(path: &NativePath) -> Result<(MaterialProfileSelection, String), String> {
    let (bytes, label) = read_declaration(path)?;
    let selection: MaterialProfileSelection = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Invalid material profile selection: {e}"))?;
    selection.validate().map_err(|e| e.to_string())?;
    Ok((selection, label))
}
pub fn read_catalog(path: &NativePath) -> Result<(Arc<MaterialCatalog>, String), String> {
    let (bytes, label) = read_declaration(path)?;
    let catalog: MaterialCatalog =
        serde_json::from_slice(&bytes).map_err(|e| format!("Invalid material catalog: {e}"))?;
    catalog.validate().map_err(|e| e.to_string())?;
    Ok((Arc::new(catalog), label))
}
pub async fn check_current(rpc: &EngineRpc, capture: &Capture) -> Result<(), ClientError> {
    capture.provenance.validate_for_record(&capture.record)?;
    match rpc
        .manufacturing(ManufacturingCommand::Get {
            layout_id: capture.layout_id.clone(),
            session_id: capture.session.clone(),
        })
        .await?
    {
        ManufacturingResponse::Status {
            info,
            artifact: Some(record),
            resource: Some(resource),
            ..
        } if info.layout_id == capture.layout_id
            && info.project_id == capture.provenance.project_id
            && info.revision == capture.observed_revision
            && record == capture.record
            && resource == capture.resource =>
        {
            Ok(())
        }
        _ => Err(invalid(
            "The freshly verified manufacturing output is no longer current; verify again",
        )),
    }
}
pub async fn load_review(
    rpc: EngineRpc,
    capture: Arc<Capture>,
    origin: glam::DVec3,
) -> Result<Arc<Review>, ClientError> {
    check_current(&rpc, &capture).await?;
    let review = load_checked_review(rpc.clone(), capture, origin).await?;
    check_current(&rpc, &review.capture).await?;
    Ok(review)
}
pub async fn load_checked_review(
    rpc: EngineRpc,
    capture: Arc<Capture>,
    origin: glam::DVec3,
) -> Result<Arc<Review>, ClientError> {
    capture.provenance.validate_for_record(&capture.record)?;
    let bundle = rpc
        .fetch_manufacturing_bundle(&capture.record, &capture.resource)
        .await?;
    if bundle.provenance.input_hash != capture.provenance.input_hash {
        return Err(invalid("Captured bundle/provenance input mismatch"));
    }
    let motion: Option<spiling_chunks::ChunkSource> = match &capture.replay {
        Some(descriptor) => Some(
            rpc.fetch_replay_document(&capture.record, descriptor)
                .await?,
        ),
        None => None,
    };
    // Display preparation failure retains exact motion and verified export.
    let (motion, display, display_note) = match (motion, &capture.replay) {
        (Some(bytes), Some(descriptor)) => {
            match crate::replay::Replay::project_document(&bytes, descriptor, origin) {
                Ok(display) => (Some(bytes), Some(Arc::new(display)), None),
                Err(error) => (
                    Some(bytes),
                    None,
                    Some(format!(
                        "Toolpath display unavailable: {error}. Verification and export remain available."
                    )),
                ),
            }
        }
        _ => (None, None, Some(PREVIEW_OMITTED.to_owned())),
    };
    Ok(Arc::new(Review {
        capture,
        bundle: Arc::new(bundle),
        motion,
        display,
        display_note,
    }))
}
pub struct StagedFile {
    temp_path: PathBuf,
    destination: PathBuf,
    committed: bool,
}
impl StagedFile {
    fn commit(mut self) -> Result<(), String> {
        std::fs::rename(&self.temp_path, &self.destination)
            .map_err(|e| format!("Could not finalize exported file: {e}"))?;
        self.committed = true;
        Ok(())
    }
}
impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}
pub enum StagedOutput {
    Directory(OutputDirectory),
    SingleFile(StagedFile),
}
impl StagedOutput {
    pub fn commit(self) -> Result<(), String> {
        match self {
            Self::Directory(mut dir) => {
                dir.commit();
                Ok(())
            }
            Self::SingleFile(file) => file.commit(),
        }
    }
}
pub struct StagedExport {
    pub output: StagedOutput,
    pub capture: Arc<Capture>,
    pub label: String,
    pub message: String,
}
pub async fn stage_export(
    rpc: EngineRpc,
    review: Arc<Review>,
    path: NativePath,
) -> Result<StagedExport, String> {
    check_current(&rpc, &review.capture)
        .await
        .map_err(|e| e.to_string())?;
    let capture = review.capture.clone();
    let program = rpc
        .fetch_manufacturing_program(&capture.record)
        .await
        .map_err(|e| e.to_string())?;
    let package = match &capture.package {
        Some(descriptor) => Some((
            descriptor.clone(),
            rpc.fetch_delivery_package(&capture.record, descriptor)
                .await
                .map_err(|e| e.to_string())?,
        )),
        None => None,
    };
    let path = PathBuf::from(path.to_os_string().map_err(|e| e.to_string())?);
    let label = spiling_contracts::geometry::bounded_text(
        &path.file_name().unwrap_or_default().to_string_lossy(),
        256,
    );
    let has_package = package.is_some();
    let output = tokio::task::spawn_blocking(move || {
        let mut output = OutputDirectory::create(&path).map_err(|e| e.to_string())?;
        output
            .write_manufacturing_bundle(
                &review.bundle,
                &program,
                &review.capture.report,
                &review.capture.provenance,
            )
            .map_err(|e| e.to_string())?;
        if let Some((descriptor, bytes)) = &package {
            output
                .write_delivery_package(&review.bundle, descriptor, bytes)
                .map_err(|e| e.to_string())?;
        }
        Ok::<_, String>(output)
    })
    .await
    .map_err(|e| e.to_string())??;
    check_current(&rpc, &capture)
        .await
        .map_err(|e| e.to_string())?;
    let message = if has_package {
        "Exported program.gcode.3mf, plan.json, program.gcode, verification.json and provenance.json"
            .into()
    } else {
        "Exported plan.json, program.gcode, verification.json and provenance.json".into()
    };
    Ok(StagedExport {
        output: StagedOutput::Directory(output),
        capture,
        label,
        message,
    })
}

/// Stage a single ready-to-print verified file (`.gcode.3mf` when the active
/// printer produces a delivery package, otherwise `.gcode`) into a sibling
/// temporary file so stale/failed exports roll back cleanly before commit.
pub async fn stage_export_program(
    rpc: EngineRpc,
    review: Arc<Review>,
    path: NativePath,
) -> Result<StagedExport, String> {
    check_current(&rpc, &review.capture)
        .await
        .map_err(|e| e.to_string())?;
    if !review.capture.report.verified {
        return Err("Cannot export an unverified manufacturing artifact".into());
    }
    let capture = review.capture.clone();
    let (bytes, expected_sha256, expected_len) = match &capture.package {
        Some(descriptor) => {
            if descriptor.info.program_hash != review.bundle.program.hash {
                return Err("Delivery package does not match the verified program".into());
            }
            let bytes = rpc
                .fetch_delivery_package(&capture.record, descriptor)
                .await
                .map_err(|e| e.to_string())?;
            let size_bytes = descriptor
                .resource
                .size_bytes
                .parse::<u64>()
                .map_err(|_| "Invalid delivery package byte length".to_owned())?;
            (bytes, descriptor.resource.sha256.clone(), size_bytes)
        }
        None => {
            let program = rpc
                .fetch_manufacturing_program(&capture.record)
                .await
                .map_err(|e| e.to_string())?;
            (
                program,
                review.bundle.program.hash.as_str().to_owned(),
                review.bundle.program.byte_count,
            )
        }
    };
    if bytes.len() != expected_len
        || spiling_contracts::geometry::SourceHash::from_digest(bytes.digest()).as_str()
            != expected_sha256
    {
        return Err("Fetched program bytes do not match the verified digest".into());
    }
    let destination = PathBuf::from(path.to_os_string().map_err(|e| e.to_string())?);
    let label = spiling_contracts::geometry::bounded_text(
        &destination
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        256,
    );
    let label_for_msg = label.clone();
    let output = tokio::task::spawn_blocking(move || {
        let parent = destination
            .parent()
            .ok_or_else(|| "Export destination must have a parent directory".to_owned())?;
        let temp_path = parent.join(format!(".spiling-export-{}.tmp", uuid::Uuid::new_v4()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|e| format!("Could not stage exported file: {e}"))?;
        let staged = StagedFile {
            temp_path,
            destination,
            committed: false,
        };
        std::io::copy(&mut bytes.reader(), &mut file)
            .map_err(|e| format!("Could not write exported file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("Could not flush exported file: {e}"))?;
        drop(file);
        Ok::<_, String>(StagedOutput::SingleFile(staged))
    })
    .await
    .map_err(|e| e.to_string())??;
    check_current(&rpc, &capture)
        .await
        .map_err(|e| e.to_string())?;
    Ok(StagedExport {
        output,
        capture,
        label,
        message: format!("Exported verified program to {label_for_msg}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn alternative_reference_budget_counts_each_shared_allocation_once() {
        let current = Arc::new(1);
        let candidate = Arc::new(2);
        let reference = current.clone();
        assert_eq!(
            unique_bytes([(&current, 20), (&reference, 20), (&candidate, 30)].into_iter()),
            50
        );
        let replacement_current = Arc::new(3);
        assert_eq!(
            unique_bytes(
                [
                    (&replacement_current, 40),
                    (&reference, 20),
                    (&candidate, 30)
                ]
                .into_iter()
            ),
            90
        );
    }
    #[test]
    fn profile_files_are_bounded_strict_and_preserve_setup_and_overrides() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("Matériau Ω.json");
        let native = NativePath::from_os_str(path.as_os_str()).unwrap();
        let mut selection: MaterialProfileSelection = serde_json::from_slice(include_bytes!(
            "../../../fixtures/manufacturing/material-profile-a.json"
        ))
        .unwrap();
        selection.overrides.flow_multiplier = Some(0.95);
        std::fs::write(&path, serde_json::to_vec(&selection).unwrap()).unwrap();
        let (loaded, label) = read_material(&native).unwrap();
        assert_eq!(loaded, selection);
        assert_eq!(label, "Matériau Ω.json");
        let mut unknown = serde_json::to_value(&selection).unwrap();
        unknown["implicit_default"] = serde_json::Value::Bool(true);
        std::fs::write(&path, serde_json::to_vec(&unknown).unwrap()).unwrap();
        assert!(
            read_material(&native)
                .unwrap_err()
                .contains("unknown field")
        );
        std::fs::write(&path, vec![b' '; MAX_PROFILE_JSON_BYTES as usize + 1]).unwrap();
        assert!(read_material(&native).unwrap_err().contains("byte limit"));
        selection.setup.hotend_id = "incompatible".into();
        std::fs::write(&path, serde_json::to_vec(&selection).unwrap()).unwrap();
        assert!(read_material(&native).is_err());
    }
}
