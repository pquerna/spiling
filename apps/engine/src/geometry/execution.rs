// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Native execution correlation only; durable public handles are Google Operations.
use spiling_contracts::{geometry::*, manufacturing::*, project::*};

#[expect(
    clippy::large_enum_variant,
    reason = "The eight-slot native dispatcher retains typed controls inline without a per-command allocation"
)]
pub(crate) enum Control {
    Geometry(GeometryCommand),
    Project(ProjectCommand),
    Manufacturing(ManufacturingCommand),
}

pub(crate) enum Reply {
    Geometry(GeometryResponse),
    Project(ProjectResponse),
    Manufacturing(ManufacturingResponse),
    Accepted(JobId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct JobId(u32);
impl JobId {
    pub fn new(value: u32) -> Result<Self, GeometryError> {
        if value == 0 {
            Err(GeometryError::new(
                GeometryErrorCode::InvalidGeometry,
                "JobId must be nonzero",
            ))
        } else {
            Ok(Self(value))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobStatus {
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
}
impl JobStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum JobResult {
    AnalysisFastenerPrepared {
        preparation: spiling_contracts::analysis::fastener::AnalysisFastenerPreparation,
    },
    AnalysisFacePrepared {
        preparation: spiling_contracts::analysis::load::AnalysisFacePreparation,
    },
    AnalysisCompleted {
        read_revision: Option<ProjectRevision>,
        project_id: ProjectId,
        captured_revision: ProjectRevision,
        input_hash: SourceHash,
    },
    ProjectStorageMaintained {
        action: StorageMaintenanceAction,
        stats: ProjectStorageStats,
    },
    OpticalConstructionApplied {
        info: ProjectInfo,
        construction_index: u16,
    },
    Scene {
        summary: SceneSummary,
    },
    Section {
        artifact_id: ArtifactId,
    },
    LayoutPrepared {
        proposal: LayoutProposal,
    },
    BedPlaced {
        summary: SceneSummary,
        placement: BedGroupPlacement,
    },
    DefinitionReloaded {
        summary: SceneSummary,
        diff: CadRevisionDiff,
        applied: bool,
    },
    OrientationsProposed {
        occurrence_id: OccurrenceId,
        proposals: Vec<OrientationProposal>,
    },
    ProjectSaved {
        info: ProjectInfo,
    },
    ProjectSaveUncertain {
        info: ProjectInfo,
    },
    SurfaceImageImported {
        info: ProjectInfo,
        image: spiling_contracts::surface::SurfaceImageRecord,
        layer_id: spiling_contracts::surface::SurfaceLayerId,
    },
    SurfaceImagePrepared {
        project_id: ProjectId,
        captured_revision: ProjectRevision,
        record: spiling_contracts::surface::SurfaceImageRecord,
    },
    AppearancePaletteImported {
        info: ProjectInfo,
        palette: spiling_contracts::appearance::PaletteRecord,
    },
    AppearanceCompared {
        project_id: ProjectId,
        captured_revision: ProjectRevision,
        record: spiling_contracts::appearance::AppearanceReportRecord,
    },
    StockMatched {
        project_id: ProjectId,
        captured_revision: ProjectRevision,
        record: spiling_contracts::stock::StockMatchRecord,
    },
    OpticalCompared {
        project_id: ProjectId,
        captured_revision: ProjectRevision,
        record: spiling_contracts::optical::OpticalReportRecord,
    },
    ManufacturingCompiled {
        info: ProjectInfo,
        record: ManufacturingArtifactRecord,
    },
    ManufacturingAlternativeEvaluated {
        evaluation: ManufacturingAlternativeEvaluation,
    },
    ManufacturingPreflight {
        report: PreflightReport,
    },
    ManufacturingVerified {
        record: ManufacturingArtifactRecord,
        report: VerificationReport,
        provenance: ManufacturingInspectionProvenance,
        replay: Option<ReplayDisplayInfo>,
        package: Option<spiling_contracts::manufacturing::DeliveryPackageInfo>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum JobError {
    Geometry { error: GeometryError },
    Project { error: ProjectError },
    Manufacturing { error: ManufacturingError },
}
impl From<GeometryError> for JobError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry { error }
    }
}
impl From<ProjectError> for JobError {
    fn from(error: ProjectError) -> Self {
        Self::Project { error }
    }
}
impl From<ManufacturingError> for JobError {
    fn from(error: ManufacturingError) -> Self {
        Self::Manufacturing { error }
    }
}
impl From<JobError> for spiling_contracts::geometry::JobError {
    fn from(error: JobError) -> Self {
        match error {
            JobError::Geometry { error } => Self::Geometry { error },
            JobError::Project { error } => Self::Project { error },
            JobError::Manufacturing { error } => Self::Manufacturing { error },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EngineJob {
    pub job_id: JobId,
    pub status: JobStatus,
    pub stage: String,
    pub result: Option<JobResult>,
    pub error: Option<JobError>,
}
