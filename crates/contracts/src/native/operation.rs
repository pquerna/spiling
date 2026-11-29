// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0
use super::{
    artifact_from_view, artifact_to_view, required, validate_artifact, validate_operation_name,
};
use crate::{
    ArtifactView, NATIVE_METADATA_TYPE, NATIVE_RESULT_TYPE, geometry::*, google, manufacturing::*,
    project::*, rpc, surface::*,
};
use prost::Message;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

fn validate_analysis_resource(resource: &ArtifactView) -> Result<(), String> {
    if resource.media_type != crate::analysis::mechanics::ANALYSIS_FIELDS_MIME {
        return Err("analysis field media type differs".into());
    }
    validate_artifact(
        &artifact_from_view(
            resource.clone(),
            crate::analysis::mechanics::MAX_MECHANICAL_FIELD_BYTES as u64,
        )?,
        crate::analysis::mechanics::MAX_MECHANICAL_FIELD_BYTES as u64,
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, TS, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NativeOperationView {
    pub name: String,
    pub session_id: SessionId,
    pub captured_scene_revision: SceneRevision,
    pub captured_project_revision: ProjectRevision,
    pub done: bool,
    pub state_version: String,
    pub status: JobStatus,
    pub stage: String,
    pub completed_units: u32,
    pub total_units: u32,
    pub create_time: Option<String>,
    pub update_time: Option<String>,
    pub end_time: Option<String>,
    pub outputs: Vec<ArtifactView>,
    pub result: Option<JobResult>,
    pub error: Option<JobError>,
}
pub fn native_metadata(
    operation: &google::longrunning::Operation,
) -> Result<rpc::NativeOperationMetadata, String> {
    let any = operation
        .metadata
        .as_ref()
        .ok_or("native metadata missing")?;
    if any.type_url != NATIVE_METADATA_TYPE || any.value.len() > crate::MAX_CONTROL_BYTES as usize {
        return Err("unexpected or oversized native metadata".into());
    }
    rpc::NativeOperationMetadata::decode(any.value.as_slice()).map_err(|e| e.to_string())
}
pub fn native_result(
    operation: &google::longrunning::Operation,
) -> Result<Option<JobResult>, String> {
    match &operation.result {
        Some(google::longrunning::operation::Result::Response(any)) => {
            // Inline results fit one control frame; a client installs a
            // larger staged result only after its exact artifact check.
            if any.type_url != NATIVE_RESULT_TYPE
                || any.value.len() as u64 > super::transfer::MAX_STAGED_BLOB_BYTES
            {
                return Err("unexpected or oversized native result".into());
            }
            let result: JobResult = rpc::NativeOperationResult::decode(any.value.as_slice())
                .map_err(|e| e.to_string())?
                .try_into()?;
            if matches!(result, JobResult::ProjectSaveUncertain { .. }) {
                return Err("ProjectSaveUncertain is permitted only on failed operations".into());
            }
            Ok(Some(result))
        }
        Some(google::longrunning::operation::Result::Error(status)) => {
            let (_, receipt) = super::error::status_error_and_receipt(status)?;
            if receipt.is_some()
                && (!operation.done
                    || native_metadata(operation)?.state
                        != rpc::NativeOperationState::NativeFailed as i32)
            {
                return Err("save receipt requires failed terminal native operation".into());
            }
            Ok(receipt)
        }
        None => Ok(None),
    }
}
fn timestamp(value: &prost_types::Timestamp) -> Result<(), String> {
    if !(0..1_000_000_000).contains(&value.nanos)
        || !(-62_135_596_800..=253_402_300_799).contains(&value.seconds)
    {
        return Err("invalid native timestamp".into());
    }
    Ok(())
}
/// Largest admitted size for each published artifact media type.
pub fn native_artifact_limit(media: &str) -> Result<u64, String> {
    match media {
        crate::analysis::mechanics::ANALYSIS_FIELDS_MIME => {
            Ok(crate::analysis::mechanics::MAX_MECHANICAL_FIELD_BYTES as u64)
        }
        "application/x-spiling-mesh" | "application/x-spiling-section" => {
            Ok(u64::from(MAX_GEOMETRY_CHUNK_BYTES))
        }
        "application/x-spiling-manufacturing-bundle" => {
            Ok(u64::from(MAX_MANUFACTURING_BUNDLE_BYTES))
        }
        "application/x-spiling-replay-motion" => Ok(u64::from(MAX_REPLAY_DISPLAY_BYTES)),
        crate::manufacturing::BAMBU_PACKAGE_MEDIA_TYPE => {
            Ok(crate::manufacturing::MAX_DELIVERY_PACKAGE_BYTES)
        }
        super::transfer::NATIVE_RESULT_MEDIA_TYPE => Ok(super::transfer::MAX_STAGED_BLOB_BYTES),
        crate::manufacturing::MANUFACTURING_PROGRAM_MEDIA_TYPE => Ok(u64::from(
            crate::manufacturing::MAX_MANUFACTURING_PROGRAM_BYTES,
        )),
        SURFACE_IMAGE_MEDIA_TYPE => Ok(MAX_SURFACE_IMAGE_BYTES as u64),
        crate::appearance::APPEARANCE_REPORT_MIME => {
            Ok(crate::appearance::MAX_APPEARANCE_REPORT_BYTES as u64)
        }
        crate::stock::STOCK_REPORT_MIME => Ok(crate::stock::MAX_STOCK_REPORT_BYTES as u64),
        crate::optical::OPTICAL_REPORT_MIME => {
            Ok(crate::appearance::MAX_APPEARANCE_REPORT_BYTES as u64)
        }
        _ => Err("unexpected native artifact media type".into()),
    }
}
pub(super) fn validate_verified(
    record: &ManufacturingArtifactRecord,
    report: &VerificationReport,
    provenance: &ManufacturingInspectionProvenance,
    replay_display: Option<&ReplayDisplayDescriptor>,
) -> Result<(), String> {
    report.validate().map_err(|e| e.to_string())?;
    report
        .validate_time_model(&provenance.workflow)
        .map_err(|e| e.to_string())?;
    provenance
        .validate_for_record(record)
        .map_err(|e| e.to_string())?;
    match (&provenance.workflow, &report.routing) {
        (JobWorkflow::FixedDualMarlin { job }, Some(routing))
            if job
                .tools
                .iter()
                .zip(&routing.tools)
                .all(|(declared, decoded)| declared.material.id == decoded.material_id) => {}
        (JobWorkflow::DiagnosticBodyOnly, None) if report.lifecycle_motion_count == 0 => {}
        (JobWorkflow::CompleteMarlin { .. }, None) if report.lifecycle_motion_count == 4 => {}
        _ => return Err("inspection workflow/routing mismatch".into()),
    }
    if let JobWorkflow::FixedDualMarlin { job } = &provenance.workflow {
        for face in &provenance.surface_color {
            if job.surface_constructions[usize::from(face.construction_index)]
                .optical_origin
                .is_some()
                && face.reference.is_none()
            {
                return Err("engine inspection omitted captured optical reassessment".into());
            }
        }
    }
    if let Some(display) = replay_display {
        display
            .validate_for_record(record)
            .map_err(|e| e.to_string())?;
        if display.info.verifier_version != provenance.verifier_version
            || display.info.travel_count != report.travel_segments
            || display.info.process_count
                != report.retraction_count * 2 - if report.routing.is_some() { 2 } else { 0 }
            || display.info.lifecycle_count != report.lifecycle_motion_count
            || display.info.waste_count
                != report.routing.as_ref().map_or(0, |routing| {
                    routing
                        .tools
                        .iter()
                        .map(|tool| tool.waste_deposition_segments)
                        .sum()
                })
            || display.info.tool_epoch_count
                != report
                    .routing
                    .as_ref()
                    .map_or(0, |routing| routing.selection_count)
        {
            return Err("replay/provenance/report mismatch".into());
        }
    }
    if !report.verified
        || report.layer_height != record.summary.layer_height
        || report.deposition_segments != record.summary.deposition_segments
        || report.support_deposition_segments != record.summary.support_deposition_segments
        || report.support_deposited_volume_mm3 != record.summary.support_deposited_volume_mm3
        || report.support_filament_length_mm != record.summary.support_filament_length_mm
        || report.adhesion_deposition_segments != record.summary.adhesion_deposition_segments
        || report.adhesion_filament_length_mm != record.summary.adhesion_filament_length_mm
        || report.deposited_volume_mm3 != record.summary.deposited_volume_mm3
        || report.filament_length_mm != record.summary.filament_length_mm
        || report.routing != record.summary.routing
    {
        return Err("verification/record mismatch".into());
    }
    Ok(())
}
pub fn native_operation_view(
    operation: &google::longrunning::Operation,
) -> Result<NativeOperationView, String> {
    validate_operation_name(&operation.name)?;
    let meta = native_metadata(operation)?;
    let session_id = SessionId::parse(meta.session_id.clone()).map_err(|e| e.to_string())?;
    if !operation
        .name
        .starts_with(&format!("sessions/{}/operations/", session_id.as_str()))
    {
        return Err("operation session mismatch".into());
    }
    let status = match rpc::NativeOperationState::try_from(meta.state)
        .map_err(|_| "unknown native state")?
    {
        rpc::NativeOperationState::NativeQueued => JobStatus::Queued,
        rpc::NativeOperationState::NativeRunning => JobStatus::Running,
        rpc::NativeOperationState::NativeCancelling => JobStatus::Cancelling,
        rpc::NativeOperationState::NativeSucceeded => JobStatus::Completed,
        rpc::NativeOperationState::NativeFailed => JobStatus::Failed,
        rpc::NativeOperationState::NativeCancelled => JobStatus::Cancelled,
        rpc::NativeOperationState::NativeInterrupted => JobStatus::Interrupted,
        _ => return Err("unspecified native state".into()),
    };
    if status.is_terminal() != operation.done
        || operation.done != operation.result.is_some()
        || meta.state_version == 0
        || meta.total_units == 0
        || meta.total_units > MAX_DISPLAY_TRIANGLES
        || meta.completed_units > meta.total_units
        || meta.phase.is_empty()
        || meta.phase.len() > MAX_DISPLAY_LABEL_BYTES as usize
        || meta.phase.contains('\0')
        || meta.outputs.len() > 256
        || (status == JobStatus::Completed && meta.completed_units != meta.total_units)
    {
        return Err("inconsistent native snapshot".into());
    }
    let create = required(meta.create_time.as_ref(), "create_time")?;
    let update = required(meta.update_time.as_ref(), "update_time")?;
    timestamp(create)?;
    timestamp(update)?;
    if (create.seconds, create.nanos) > (update.seconds, update.nanos)
        || operation.done != meta.end_time.is_some()
    {
        return Err("inconsistent native timestamps".into());
    }
    if let Some(end) = &meta.end_time {
        timestamp(end)?;
        if (end.seconds, end.nanos) != (update.seconds, update.nanos) {
            return Err("inconsistent native end_time".into());
        }
    }
    let mut names = std::collections::BTreeSet::new();
    let mut bytes = 0u64;
    for output in &meta.outputs {
        validate_artifact(output, native_artifact_limit(&output.media_type)?)?;
        if !names.insert(&output.name) {
            return Err("duplicate native output".into());
        }
        bytes = bytes
            .checked_add(output.size_bytes)
            .ok_or("native output overflow")?;
    }
    let (result, error) = match &operation.result {
        Some(google::longrunning::operation::Result::Error(error)) => {
            if status == JobStatus::Completed || error.code == 0 {
                return Err("inconsistent native failure".into());
            }
            if status == JobStatus::Cancelled && error.code != 1
                || status == JobStatus::Interrupted && error.code != 10
            {
                return Err("incorrect cancellation/interruption status".into());
            }
            let (error, receipt) = super::error::status_error_and_receipt(error)?;
            (receipt, Some(error))
        }
        Some(google::longrunning::operation::Result::Response(_)) => {
            if status != JobStatus::Completed {
                return Err("response on unsuccessful native operation".into());
            }
            (native_result(operation)?, None)
        }
        None => (None, None),
    };
    if let Some(error) = &error {
        let diagnostic_preview = matches!(error,JobError::Geometry{error} if error.import_diagnostic.as_ref().is_some_and(|d|d.preview.is_some()));
        if diagnostic_preview {
            if status != JobStatus::Failed
                || meta.outputs.is_empty()
                || meta
                    .outputs
                    .iter()
                    .any(|a| a.media_type != "application/x-spiling-mesh")
            {
                return Err("invalid rejected-source display outputs".into());
            }
        } else if !meta.outputs.is_empty() {
            return Err("outputs on an unrelated native failure".into());
        }
    }
    if let Some(result) = &result {
        if matches!(result, JobResult::ProjectSaveUncertain { .. }) && status != JobStatus::Failed {
            return Err("uncertain save receipt requires Failed state".into());
        }
        match result {
            JobResult::AnalysisResultPrepared {
                read_revision,
                record,
                resource,
                ..
            } => {
                validate_analysis_resource(resource)?;
                if read_revision.0 != meta.captured_project_revision
                    || record.captured_revision > *read_revision
                    || record.hash.as_str() != resource.sha256
                    || record.byte_count.to_string() != resource.size_bytes
                    || meta.outputs.len() != 1
                    || ArtifactView::from(&meta.outputs[0]) != *resource
                {
                    return Err("saved analysis read/output mismatch".into());
                }
            }
            JobResult::AnalysisCompleted {
                captured_revision,
                resource,
                ..
            } => {
                validate_analysis_resource(resource)?;
                if captured_revision.0 != meta.captured_project_revision
                    || meta.outputs.len() != 1
                    || !meta.outputs.iter().any(|output| {
                        output.name == resource.name
                            && output.sha256 == resource.sha256
                            && output.size_bytes.to_string() == resource.size_bytes
                            && output.media_type == resource.media_type
                    })
                {
                    return Err("analysis capture/output mismatch".into());
                }
            }
            JobResult::AnalysisFastenerPrepared { preparation } => {
                preparation.validate().map_err(|error| error.to_string())?;
                if preparation.project_revision.0 != meta.captured_project_revision
                    || preparation.reference.scene_revision.0 != meta.captured_scene_revision
                    || preparation.reference.session_id.as_str() != meta.session_id
                    || !meta.outputs.is_empty()
                {
                    return Err("native face preparation capture/output mismatch".into());
                }
            }
            JobResult::AnalysisFacePrepared { preparation } => {
                preparation.validate().map_err(|error| error.to_string())?;
                if preparation.project_revision.0 != meta.captured_project_revision
                    || preparation.reference.scene_revision.0 != meta.captured_scene_revision
                    || preparation.reference.session_id.as_str() != meta.session_id
                    || !meta.outputs.is_empty()
                {
                    return Err("native face preparation capture/output mismatch".into());
                }
            }
            JobResult::ProjectStorageMaintained { stats, .. } => {
                stats.validate().map_err(|error| error.to_string())?;
                if !meta.outputs.is_empty() {
                    return Err("storage maintenance must not publish artifacts".into());
                }
            }
            JobResult::AppearancePaletteImported { info, palette } => {
                if info.revision.0
                    != meta
                        .captured_project_revision
                        .checked_add(1)
                        .ok_or("project revision overflow")?
                    || info.appearance_study.palette.as_ref() != Some(palette)
                    || !meta.outputs.is_empty()
                {
                    return Err(
                        "appearance import receipt differs from captured project/palette".into(),
                    );
                }
            }
            JobResult::AppearanceCompared {
                captured_revision,
                record,
                resource,
                ..
            } => {
                super::appearance::validate_report_resource(record, resource)?;
                if captured_revision.0 != meta.captured_project_revision
                    || meta.outputs.len() != 1
                    || !meta.outputs.iter().any(|output| {
                        output.name == resource.name
                            && output.sha256 == resource.sha256
                            && output.size_bytes == record.byte_count
                            && output.media_type == resource.media_type
                    })
                {
                    return Err("appearance report captured revision or outputs mismatch".into());
                }
            }
            JobResult::OpticalConstructionApplied {
                info,
                construction_index,
            } => {
                if *construction_index >= 16
                    || info.revision.0
                        != meta
                            .captured_project_revision
                            .checked_add(1)
                            .ok_or("project revision overflow")?
                    || !meta.outputs.is_empty()
                {
                    return Err("applied optical construction revision/output mismatch".into());
                }
            }
            JobResult::StockMatched {
                captured_revision,
                record,
                resource,
                ..
            } => {
                super::stock::validate_report_resource(record, resource)?;
                if captured_revision.0 != meta.captured_project_revision
                    || meta.outputs.len() != 1
                    || !meta.outputs.iter().any(|output| {
                        output.name == resource.name
                            && output.sha256 == resource.sha256
                            && output.size_bytes == record.byte_count
                            && output.media_type == resource.media_type
                    })
                {
                    return Err("optical report captured revision or outputs mismatch".into());
                }
            }
            JobResult::OpticalCompared {
                captured_revision,
                record,
                resource,
                ..
            } => {
                super::optical::validate_report_resource(record, resource)?;
                if captured_revision.0 != meta.captured_project_revision
                    || meta.outputs.len() != 1
                    || !meta.outputs.iter().any(|output| {
                        output.name == resource.name
                            && output.sha256 == resource.sha256
                            && output.size_bytes == record.byte_count
                            && output.media_type == resource.media_type
                    })
                {
                    return Err("optical report captured revision or outputs mismatch".into());
                }
            }
            JobResult::SurfaceImageImported {
                info,
                image,
                layer_id,
            } => {
                super::validate_surface_image_imported_binding(info, image, *layer_id)?;
                if info.revision.0
                    != meta
                        .captured_project_revision
                        .checked_add(1)
                        .ok_or("image import revision overflow")?
                    || !meta.outputs.is_empty()
                {
                    return Err("image import revision or output mismatch".into());
                }
            }
            JobResult::SurfaceImagePrepared {
                project_id,
                captured_revision,
                record,
                resource,
            } => {
                super::validate_surface_image_prepared_binding(
                    project_id,
                    *captured_revision,
                    record,
                    resource,
                )?;
                if captured_revision.0 != meta.captured_project_revision
                    || meta.outputs.len() != 1
                    || !meta.outputs.iter().any(|a| {
                        a.name == resource.name
                            && a.size_bytes == record.byte_count
                            && a.sha256 == resource.sha256
                            && a.media_type == resource.media_type
                    })
                {
                    return Err("prepared image revision or published output mismatch".into());
                }
            }
            JobResult::ManufacturingPreflight { report } => {
                if report.input_revision != ProjectRevision(meta.captured_project_revision)
                    || !meta.outputs.is_empty()
                {
                    return Err("preflight revision or output mismatch".into());
                }
            }
            JobResult::ManufacturingAlternativeEvaluated { evaluation } => {
                evaluation.validate().map_err(|error| error.to_string())?;
                validate_verified(
                    &evaluation.record,
                    &evaluation.report,
                    &evaluation.provenance,
                    Some(&evaluation.replay_display),
                )?;
                if evaluation.captured_revision.get() != meta.captured_project_revision
                    || meta.outputs.len() != 3
                {
                    return Err("alternative captured revision or output count mismatch".into());
                }
                // Bundle, its separately published program and the replay display.
                let program = &evaluation.record.program;
                if !meta.outputs.iter().any(|output| {
                    output.name == format!("artifacts/{}", program.hash.as_str())
                        && output.sha256 == program.hash.as_str()
                        && output.size_bytes == program.byte_count
                        && output.media_type
                            == crate::manufacturing::MANUFACTURING_PROGRAM_MEDIA_TYPE
                }) {
                    return Err("alternative program output not published".into());
                }
                for resource in [&evaluation.resource, &evaluation.replay_display.resource] {
                    if !meta.outputs.iter().any(|output| {
                        output.name == resource.name
                            && output.sha256 == resource.sha256
                            && output.size_bytes.to_string() == resource.size_bytes
                            && output.media_type == resource.media_type
                    }) {
                        return Err("alternative output not published".into());
                    }
                }
            }
            JobResult::LayoutPrepared { proposal } => {
                proposal.validate().map_err(|e| e.to_string())?;
                if proposal.session_id != session_id
                    || proposal.scene_revision.get() != meta.captured_scene_revision
                    || proposal.project_revision.get() != meta.captured_project_revision
                    || !meta.outputs.is_empty()
                {
                    return Err("layout capture or outputs mismatch".into());
                }
            }
            JobResult::BedPlaced { summary, placement } => {
                placement.validate().map_err(|error| error.to_string())?;
                if summary.session_id != session_id || !meta.outputs.is_empty() {
                    return Err("bed placement capture or outputs mismatch".into());
                }
            }
            JobResult::DefinitionReloaded { summary, .. } => {
                if summary.session_id != session_id {
                    return Err("definition reload capture session mismatch".into());
                }
            }
            JobResult::OrientationsProposed { .. } => {
                if !meta.outputs.is_empty() {
                    return Err("orientation proposal must not publish binary outputs".into());
                }
            }
            JobResult::Scene { summary } => {
                if summary.session_id != session_id {
                    return Err("scene result session mismatch".into());
                }
                // Open republishes the immutable saved program independently
                // of whether native geometry has a display mesh.
                if summary.unique_mesh_bytes == 0
                    && meta.outputs.iter().any(|output| {
                        output.media_type != "application/x-spiling-manufacturing-bundle"
                            && output.media_type
                                != crate::manufacturing::MANUFACTURING_PROGRAM_MEDIA_TYPE
                    })
                {
                    return Err("geometry-only scene may publish saved manufacturing bundles and programs, not display artifacts".into());
                }
            }
            JobResult::ManufacturingCompiled { resource, .. }
            | JobResult::ManufacturingVerified { resource, .. } => {
                let size = super::validate_artifact_view(
                    resource,
                    u64::from(MAX_MANUFACTURING_BUNDLE_BYTES),
                )?;
                if !meta.outputs.iter().any(|a| {
                    a.name == resource.name
                        && a.size_bytes == size
                        && a.sha256 == resource.sha256
                        && a.media_type == resource.media_type
                }) {
                    return Err("manufacturing result not published in outputs".into());
                }
            }
            _ => {}
        }
        if let JobResult::ManufacturingVerified {
            replay_display: Some(display),
            ..
        } = result
        {
            let size =
                super::validate_artifact_view(&display.resource, MAX_REPLAY_DISPLAY_BYTES as u64)?;
            if !meta.outputs.iter().any(|a| {
                a.name == display.resource.name
                    && a.size_bytes == size
                    && a.sha256 == display.resource.sha256
                    && a.media_type == display.resource.media_type
            }) {
                return Err("replay result not published in outputs".into());
            }
        }
        if let JobResult::ManufacturingVerified {
            delivery_package: Some(package),
            ..
        } = result
        {
            let size =
                super::validate_artifact_view(&package.resource, MAX_DELIVERY_PACKAGE_BYTES)?;
            if !meta.outputs.iter().any(|a| {
                a.name == package.resource.name
                    && a.size_bytes == size
                    && a.sha256 == package.resource.sha256
                    && a.media_type == package.resource.media_type
            }) {
                return Err("delivery package not published in outputs".into());
            }
        }
        if matches!(
            &operation.result,
            Some(google::longrunning::operation::Result::Error(_))
        ) && status != JobStatus::Failed
        {
            return Err("save receipt requires failed native operation".into());
        }
    }
    Ok(NativeOperationView {
        name: operation.name.clone(),
        session_id,
        captured_scene_revision: SceneRevision(meta.captured_scene_revision),
        captured_project_revision: ProjectRevision(meta.captured_project_revision),
        done: operation.done,
        state_version: meta.state_version.to_string(),
        status,
        stage: meta.phase,
        completed_units: meta.completed_units,
        total_units: meta.total_units,
        create_time: meta.create_time.map(|v| v.to_string()),
        update_time: meta.update_time.map(|v| v.to_string()),
        end_time: meta.end_time.map(|v| v.to_string()),
        outputs: meta
            .outputs
            .into_iter()
            .map(|v| {
                let limit = native_artifact_limit(&v.media_type)?;
                artifact_to_view(v, limit)
            })
            .collect::<Result<_, _>>()?,
        result,
        error,
    })
}
impl TryFrom<rpc::NativeOperationResult> for JobResult {
    type Error = String;
    fn try_from(v: rpc::NativeOperationResult) -> Result<Self, String> {
        use rpc::native_operation_result::Result as R;
        Ok(match required(v.result, "native result")? {
            R::Staged(_) => return Err("staged native result was not resolved".into()),
            R::ManufacturingAlternativeEvaluated(value) => {
                Self::ManufacturingAlternativeEvaluated {
                    evaluation: value.try_into()?,
                }
            }
            R::AppearancePaletteImported(value) => {
                let info: ProjectInfo =
                    required(value.info, "palette import project info")?.try_into()?;
                let palette: crate::appearance::PaletteRecord =
                    required(value.palette, "imported palette metadata")?.try_into()?;
                if info.appearance_study.palette.as_ref() != Some(&palette) {
                    return Err("imported palette differs from authoritative study".into());
                }
                Self::AppearancePaletteImported { info, palette }
            }
            R::AnalysisFastenerPrepared(value) => Self::AnalysisFastenerPrepared {
                preparation: value.try_into()?,
            },
            R::AnalysisFacePrepared(value) => Self::AnalysisFacePrepared {
                preparation: value.try_into()?,
            },
            R::AnalysisResultPrepared(value) => {
                let resource = artifact_to_view(
                    required(value.resource, "saved analysis fields")?,
                    crate::analysis::mechanics::MAX_MECHANICAL_FIELD_BYTES as u64,
                )?;
                validate_analysis_resource(&resource)?;
                let record: crate::analysis::AnalysisResultRecord =
                    required(value.record, "saved analysis record")?.try_into()?;
                if record.hash.as_str() != resource.sha256
                    || record.byte_count.to_string() != resource.size_bytes
                    || record.captured_revision.0 > value.read_revision
                {
                    return Err("saved analysis descriptor mismatch".into());
                }
                Self::AnalysisResultPrepared {
                    project_id: ProjectId::parse(value.project_id)
                        .map_err(|error| error.to_string())?,
                    read_revision: ProjectRevision(value.read_revision),
                    record,
                    resource,
                }
            }
            R::AnalysisCompleted(value) => {
                let resource = artifact_to_view(
                    required(value.resource, "analysis fields")?,
                    crate::analysis::mechanics::MAX_MECHANICAL_FIELD_BYTES as u64,
                )?;
                validate_analysis_resource(&resource)?;
                Self::AnalysisCompleted {
                    project_id: ProjectId::parse(value.project_id)
                        .map_err(|error| error.to_string())?,
                    captured_revision: ProjectRevision(value.captured_revision),
                    input_hash: SourceHash::parse(value.input_hash)
                        .map_err(|error| error.to_string())?,
                    resource,
                }
            }
            R::AppearanceCompared(value) => {
                let record = required(value.record, "appearance report record")?.try_into()?;
                let resource = artifact_to_view(
                    required(value.resource, "appearance report resource")?,
                    crate::appearance::MAX_APPEARANCE_REPORT_BYTES as u64,
                )?;
                super::appearance::validate_report_resource(&record, &resource)?;
                Self::AppearanceCompared {
                    project_id: ProjectId::parse(value.project_id)
                        .map_err(|error| error.to_string())?,
                    captured_revision: ProjectRevision(value.captured_revision),
                    record,
                    resource,
                }
            }
            R::OpticalConstructionApplied(value) => {
                let construction_index: u16 = value
                    .construction_index
                    .try_into()
                    .map_err(|_| "applied construction index overflow")?;
                if construction_index >= 16 {
                    return Err("applied construction index exceeds its bounded table".into());
                }
                Self::OpticalConstructionApplied {
                    info: required(value.info, "applied project info")?.try_into()?,
                    construction_index,
                }
            }
            R::StockMatched(value) => {
                let record = required(value.record, "optical report record")?.try_into()?;
                let resource = artifact_to_view(
                    required(value.resource, "optical report resource")?,
                    crate::appearance::MAX_APPEARANCE_REPORT_BYTES as u64,
                )?;
                super::stock::validate_report_resource(&record, &resource)?;
                Self::StockMatched {
                    project_id: ProjectId::parse(value.project_id)
                        .map_err(|error| error.to_string())?,
                    captured_revision: ProjectRevision(value.captured_revision),
                    record,
                    resource,
                }
            }
            R::OpticalCompared(value) => {
                let record = required(value.record, "optical report record")?.try_into()?;
                let resource = artifact_to_view(
                    required(value.resource, "optical report resource")?,
                    crate::appearance::MAX_APPEARANCE_REPORT_BYTES as u64,
                )?;
                super::optical::validate_report_resource(&record, &resource)?;
                Self::OpticalCompared {
                    project_id: ProjectId::parse(value.project_id)
                        .map_err(|error| error.to_string())?,
                    captured_revision: ProjectRevision(value.captured_revision),
                    record,
                    resource,
                }
            }
            R::Scene(summary) => Self::Scene {
                summary: summary.try_into()?,
            },
            R::SectionArtifactId(id) => Self::Section {
                artifact_id: ArtifactId::new(id).map_err(|e| e.to_string())?,
            },
            R::ProjectSaved(info) => {
                let info: crate::project::ProjectInfo = info.try_into()?;
                if info.save_uncertain {
                    return Err("ProjectSaved requires confirmed publication".into());
                }
                Self::ProjectSaved { info }
            }
            R::ProjectStorageMaintained(value) => Self::ProjectStorageMaintained {
                action: value.action.try_into()?,
                stats: required(value.stats, "PTAC storage statistics")?.try_into()?,
            },
            R::ProjectSaveUncertain(info) => {
                let info: crate::project::ProjectInfo = info.try_into()?;
                if !info.save_uncertain || !info.dirty {
                    return Err("ProjectSaveUncertain requires uncertain dirty project info".into());
                }
                Self::ProjectSaveUncertain { info }
            }
            R::SurfaceImageImported(v) => {
                let info = required(v.info, "image import project info")?.try_into()?;
                let image = required(v.image, "imported image metadata")?.try_into()?;
                let layer_id = SurfaceLayerId::new(v.layer_id).map_err(|e| e.to_string())?;
                super::validate_surface_image_imported_binding(&info, &image, layer_id)?;
                Self::SurfaceImageImported {
                    info,
                    image,
                    layer_id,
                }
            }
            R::SurfaceImagePrepared(v) => {
                let project_id = ProjectId::parse(v.project_id).map_err(|e| e.to_string())?;
                let captured_revision = ProjectRevision(v.captured_revision);
                let record = required(v.record, "prepared image metadata")?.try_into()?;
                let resource = artifact_to_view(
                    required(v.resource, "prepared image resource")?,
                    MAX_SURFACE_IMAGE_BYTES as u64,
                )?;
                super::validate_surface_image_prepared_binding(
                    &project_id,
                    captured_revision,
                    &record,
                    &resource,
                )?;
                Self::SurfaceImagePrepared {
                    project_id,
                    captured_revision,
                    record,
                    resource,
                }
            }
            R::ManufacturingPreflight(v) => Self::ManufacturingPreflight {
                report: required(v.report, "preflight report")?.try_into()?,
            },
            R::LayoutPrepared(value) => Self::LayoutPrepared {
                proposal: value.try_into()?,
            },
            R::BedPlaced(value) => Self::BedPlaced {
                summary: required(value.summary, "bed placement summary")?.try_into()?,
                placement: required(value.placement, "bed placement")?.try_into()?,
            },
            R::DefinitionReloaded(value) => Self::DefinitionReloaded {
                summary: required(value.summary, "definition reload summary")?.try_into()?,
                diff: required(value.diff, "definition reload diff")?.try_into()?,
                applied: value.applied,
            },
            R::OrientationsProposed(value) => Self::OrientationsProposed {
                occurrence_id: OccurrenceId::new(value.occurrence_id)
                    .map_err(|error| error.to_string())?,
                proposals: value
                    .proposals
                    .into_iter()
                    .map(OrientationProposal::try_from)
                    .collect::<Result<Vec<_>, _>>()?,
            },
            R::ManufacturingCompiled(v) => {
                let record: ManufacturingArtifactRecord =
                    required(v.record, "manufacturing record")?.try_into()?;
                let resource = required(v.resource, "manufacturing resource")?;
                super::manufacturing::validate_resource(&record, &resource)?;
                Self::ManufacturingCompiled {
                    info: required(v.info, "project info")?.try_into()?,
                    record,
                    resource: artifact_to_view(
                        resource,
                        u64::from(MAX_MANUFACTURING_BUNDLE_BYTES),
                    )?,
                }
            }
            R::ManufacturingVerified(v) => {
                let record: ManufacturingArtifactRecord =
                    required(v.record, "manufacturing record")?.try_into()?;
                let resource = required(v.resource, "manufacturing resource")?;
                super::manufacturing::validate_resource(&record, &resource)?;
                let report: VerificationReport =
                    required(v.report, "verification report")?.try_into()?;
                let provenance: ManufacturingInspectionProvenance =
                    required(v.provenance, "inspection provenance")?.try_into()?;
                let replay_display: Option<ReplayDisplayDescriptor> =
                    v.replay_display.map(TryInto::try_into).transpose()?;
                validate_verified(&record, &report, &provenance, replay_display.as_ref())?;
                let delivery_package: Option<DeliveryPackageDescriptor> =
                    v.delivery_package.map(TryInto::try_into).transpose()?;
                if let Some(package) = &delivery_package {
                    package
                        .validate_for_record(&record)
                        .map_err(|e| e.to_string())?;
                }
                Self::ManufacturingVerified {
                    record,
                    report,
                    provenance,
                    replay_display,
                    delivery_package,
                    resource: artifact_to_view(
                        resource,
                        u64::from(MAX_MANUFACTURING_BUNDLE_BYTES),
                    )?,
                }
            }
        })
    }
}
impl TryFrom<JobResult> for rpc::NativeOperationResult {
    type Error = String;
    fn try_from(v: JobResult) -> Result<Self, String> {
        use rpc::native_operation_result::Result as R;
        let result = match v {
            JobResult::ManufacturingAlternativeEvaluated { evaluation } => {
                validate_verified(
                    &evaluation.record,
                    &evaluation.report,
                    &evaluation.provenance,
                    Some(&evaluation.replay_display),
                )?;
                R::ManufacturingAlternativeEvaluated(evaluation.try_into()?)
            }
            JobResult::AppearancePaletteImported { info, palette } => {
                if info.appearance_study.palette.as_ref() != Some(&palette) {
                    return Err("imported palette differs from authoritative study".into());
                }
                R::AppearancePaletteImported(rpc::AppearancePaletteImportedResult {
                    info: Some(info.try_into()?),
                    palette: Some(palette.try_into()?),
                })
            }
            JobResult::AnalysisFastenerPrepared { preparation } => {
                R::AnalysisFastenerPrepared(preparation.try_into()?)
            }
            JobResult::AnalysisFacePrepared { preparation } => {
                R::AnalysisFacePrepared(preparation.try_into()?)
            }
            JobResult::AnalysisResultPrepared {
                project_id,
                read_revision,
                record,
                resource,
            } => {
                validate_analysis_resource(&resource)?;
                if record.hash.as_str() != resource.sha256
                    || record.byte_count.to_string() != resource.size_bytes
                    || record.captured_revision > read_revision
                {
                    return Err("saved analysis descriptor mismatch".into());
                }
                R::AnalysisResultPrepared(rpc::AnalysisResultPrepared {
                    project_id: project_id.as_str().into(),
                    read_revision: read_revision.0,
                    record: Some(record.into()),
                    resource: Some(artifact_from_view(
                        resource,
                        crate::analysis::mechanics::MAX_MECHANICAL_FIELD_BYTES as u64,
                    )?),
                })
            }
            JobResult::AnalysisCompleted {
                project_id,
                captured_revision,
                input_hash,
                resource,
            } => {
                validate_analysis_resource(&resource)?;
                R::AnalysisCompleted(rpc::AnalysisCompletedResult {
                    project_id: project_id.as_str().into(),
                    captured_revision: captured_revision.0,
                    input_hash: input_hash.as_str().into(),
                    resource: Some(artifact_from_view(
                        resource,
                        crate::analysis::mechanics::MAX_MECHANICAL_FIELD_BYTES as u64,
                    )?),
                })
            }
            JobResult::AppearanceCompared {
                project_id,
                captured_revision,
                record,
                resource,
            } => {
                super::appearance::validate_report_resource(&record, &resource)?;
                R::AppearanceCompared(rpc::AppearanceComparedResult {
                    project_id: project_id.as_str().into(),
                    captured_revision: captured_revision.0,
                    record: Some(record.try_into()?),
                    resource: Some(artifact_from_view(
                        resource,
                        crate::appearance::MAX_APPEARANCE_REPORT_BYTES as u64,
                    )?),
                })
            }
            JobResult::OpticalConstructionApplied {
                info,
                construction_index,
            } => {
                if construction_index >= 16 {
                    return Err("applied construction index exceeds its bounded table".into());
                }
                R::OpticalConstructionApplied(rpc::OpticalConstructionAppliedResult {
                    info: Some(info.try_into()?),
                    construction_index: u32::from(construction_index),
                })
            }
            JobResult::StockMatched {
                project_id,
                captured_revision,
                record,
                resource,
            } => {
                super::stock::validate_report_resource(&record, &resource)?;
                R::StockMatched(rpc::StockMatchedResult {
                    project_id: project_id.as_str().into(),
                    captured_revision: captured_revision.0,
                    record: Some(record.try_into()?),
                    resource: Some(artifact_from_view(
                        resource,
                        crate::appearance::MAX_APPEARANCE_REPORT_BYTES as u64,
                    )?),
                })
            }
            JobResult::OpticalCompared {
                project_id,
                captured_revision,
                record,
                resource,
            } => {
                super::optical::validate_report_resource(&record, &resource)?;
                R::OpticalCompared(rpc::OpticalComparedResult {
                    project_id: project_id.as_str().into(),
                    captured_revision: captured_revision.0,
                    record: Some(record.try_into()?),
                    resource: Some(artifact_from_view(
                        resource,
                        crate::appearance::MAX_APPEARANCE_REPORT_BYTES as u64,
                    )?),
                })
            }
            JobResult::Scene { summary } => R::Scene(summary.try_into()?),
            JobResult::Section { artifact_id } => R::SectionArtifactId(artifact_id.get()),
            JobResult::LayoutPrepared { proposal } => R::LayoutPrepared(proposal.try_into()?),
            JobResult::BedPlaced { summary, placement } => R::BedPlaced(rpc::BedPlacedResult {
                summary: Some(summary.try_into()?),
                placement: Some(placement.try_into()?),
            }),
            JobResult::DefinitionReloaded {
                summary,
                diff,
                applied,
            } => R::DefinitionReloaded(rpc::DefinitionReloadedResult {
                summary: Some(summary.try_into()?),
                diff: Some(diff.try_into()?),
                applied,
            }),
            JobResult::OrientationsProposed {
                occurrence_id,
                proposals,
            } => R::OrientationsProposed(rpc::OrientationsProposedResult {
                occurrence_id: occurrence_id.get(),
                proposals: proposals
                    .into_iter()
                    .map(rpc::OrientationProposal::try_from)
                    .collect::<Result<Vec<_>, _>>()?,
            }),
            JobResult::ProjectSaved { info } => {
                if info.save_uncertain {
                    return Err("ProjectSaved requires confirmed publication".into());
                }
                R::ProjectSaved(info.try_into()?)
            }
            JobResult::ProjectStorageMaintained { action, stats } => {
                R::ProjectStorageMaintained(rpc::ProjectStorageMaintainedResult {
                    action: rpc::StorageMaintenanceAction::from(action) as i32,
                    stats: Some(stats.try_into()?),
                })
            }
            JobResult::ProjectSaveUncertain { info } => {
                if !info.save_uncertain || !info.dirty {
                    return Err("ProjectSaveUncertain requires uncertain dirty project info".into());
                }
                R::ProjectSaveUncertain(info.try_into()?)
            }
            JobResult::SurfaceImageImported {
                info,
                image,
                layer_id,
            } => {
                super::validate_surface_image_imported_binding(&info, &image, layer_id)?;
                R::SurfaceImageImported(rpc::SurfaceImageImportedResult {
                    info: Some(info.try_into()?),
                    image: Some(image.try_into()?),
                    layer_id: layer_id.get(),
                })
            }
            JobResult::SurfaceImagePrepared {
                project_id,
                captured_revision,
                record,
                resource,
            } => {
                super::validate_surface_image_prepared_binding(
                    &project_id,
                    captured_revision,
                    &record,
                    &resource,
                )?;
                R::SurfaceImagePrepared(rpc::SurfaceImagePreparedResult {
                    project_id: project_id.as_str().into(),
                    captured_revision: captured_revision.0,
                    record: Some(record.try_into()?),
                    resource: Some(artifact_from_view(
                        resource,
                        MAX_SURFACE_IMAGE_BYTES as u64,
                    )?),
                })
            }
            JobResult::ManufacturingPreflight { report } => {
                R::ManufacturingPreflight(rpc::ManufacturingPreflightResult {
                    report: Some(report.try_into()?),
                })
            }
            JobResult::ManufacturingCompiled {
                info,
                record,
                resource,
            } => {
                let resource =
                    artifact_from_view(resource, u64::from(MAX_MANUFACTURING_BUNDLE_BYTES))?;
                super::manufacturing::validate_resource(&record, &resource)?;
                R::ManufacturingCompiled(rpc::ManufacturingCompiledResult {
                    info: Some(info.try_into()?),
                    record: Some(record.try_into()?),
                    resource: Some(resource),
                })
            }
            JobResult::ManufacturingVerified {
                record,
                report,
                resource,
                provenance,
                replay_display,
                delivery_package,
            } => {
                validate_verified(&record, &report, &provenance, replay_display.as_ref())?;
                if let Some(package) = &delivery_package {
                    package
                        .validate_for_record(&record)
                        .map_err(|e| e.to_string())?;
                }
                let resource =
                    artifact_from_view(resource, u64::from(MAX_MANUFACTURING_BUNDLE_BYTES))?;
                super::manufacturing::validate_resource(&record, &resource)?;
                R::ManufacturingVerified(rpc::ManufacturingVerifiedResult {
                    record: Some(record.try_into()?),
                    report: Some(report.try_into()?),
                    resource: Some(resource),
                    provenance: Some(provenance.try_into()?),
                    replay_display: replay_display.map(TryInto::try_into).transpose()?,
                    delivery_package: delivery_package.map(TryInto::try_into).transpose()?,
                })
            }
        };
        Ok(Self {
            result: Some(result),
        })
    }
}
