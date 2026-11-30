// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

mod analysis;
mod appearance;
mod auto_orient;
mod bed_group;
mod bed_pose;
mod execution;
mod import_diagnostic;
mod layout;
mod manufacturing;
mod optical;
mod overview;
mod placement;
mod source;
pub(crate) mod stock;
mod storage;
mod surface_image;
mod worker;
pub(crate) use execution::{Control, EngineJob, JobError, JobId, JobResult, JobStatus, Reply};

use crate::session::Watchdog;
use spiling_contracts::manufacturing::*;
use spiling_contracts::project::*;
use spiling_contracts::surface::{
    ImageReliefParameters, SurfaceImageRecord, SurfaceLayerId, SurfaceScope, SurfaceScopeKind,
};
use spiling_contracts::{display::EncodedSection, geometry::*};
use spiling_core::storage::{PublicationOutcome, SaveReceipt, SaveStage, Storage};
use spiling_core::{Edit, PreparedEdit, Project};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::TryRecvError,
    },
};
use worker::{Command, Event, Product, Transition, Work, Worker};

type Domain<T> = Result<T, GeometryError>;
pub fn error(code: GeometryErrorCode, message: impl AsRef<str>) -> GeometryError {
    GeometryError::new(code, message)
}
fn unknown() -> GeometryError {
    error(
        GeometryErrorCode::UnknownHandle,
        "handle is not live in this session",
    )
}
fn resource(message: &str) -> GeometryError {
    error(GeometryErrorCode::ResourceLimit, message)
}
fn busy() -> GeometryError {
    error(
        GeometryErrorCode::Busy,
        "a geometry job or promotion is active",
    )
}
fn stale() -> GeometryError {
    error(
        GeometryErrorCode::StaleRevision,
        "session or scene revision is stale",
    )
}
fn check_cancel(cancel: &AtomicBool) -> Domain<()> {
    if cancel.load(Ordering::Acquire) {
        Err(error(
            GeometryErrorCode::Cancelled,
            "geometry job cancelled",
        ))
    } else {
        Ok(())
    }
}

struct DefinitionState {
    record: DefinitionRecord,
    faces: Vec<FaceInfo>,
    vertices: u32,
    triangles: u32,
    bytes: u32,
}
struct Artifact {
    summary: ArtifactSummary,
    chunks: Vec<ArtifactChunkMetadata>,
    bytes: Vec<Vec<u8>>,
    loops: Vec<SectionLoopMetadata>,
    leased: bool,
    pinned: bool,
}
impl Artifact {
    fn total_bytes(&self) -> u32 {
        match &self.summary {
            ArtifactSummary::Mesh { total_bytes, .. } => *total_bytes,
            ArtifactSummary::Section { summary } => summary.total_bytes,
        }
    }
    fn section(section: EncodedSection) -> Self {
        let mut metadata = Vec::with_capacity(section.chunks.len());
        let mut bytes = Vec::with_capacity(section.chunks.len());
        for chunk in section.chunks {
            metadata.push(ArtifactChunkMetadata::Section {
                metadata: chunk.metadata,
            });
            bytes.push(chunk.bytes);
        }
        Self {
            summary: ArtifactSummary::Section {
                summary: section.summary,
            },
            chunks: metadata,
            bytes,
            loops: section.loops,
            leased: true,
            pinned: false,
        }
    }
}
enum Purpose {
    PrepareAnalysisFastener,
    PrepareAnalysisFace,
    GetAnalysisResult,
    RunAnalysis {
        maximum_seconds: u32,
    },
    Import {
        pose: RigidPoseMm,
    },
    Section,
    PlaceOnBed,
    ReloadDefinition,
    ProposeOrientations,
    PrepareLayout,
    Open,
    Save,
    StorageMaintenance,
    Compile,
    EvaluateAlternative,
    Preflight,
    Verify,
    ImportSurfaceImage {
        reference: FaceRef,
        scope: SurfaceScopeKind,
        parameters: ImageReliefParameters,
    },
    GetSurfaceImage,
    ImportAppearancePalette,
    CompareAppearance,
    GetAppearanceReport,
    MatchStock,
    CompareOptical,
    GetOpticalReport,
    ApplyOpticalConstruction,
}
struct Publication {
    kind: PublicationKind,
    artifact: Option<Artifact>,
}
#[expect(
    clippy::large_enum_variant,
    reason = "Single-writer bounded publication values stay inline without extra heap indirection"
)]
enum PublicationKind {
    AnalysisFastenerPrepared(spiling_contracts::analysis::fastener::AnalysisFastenerPreparation),
    AnalysisFacePrepared(spiling_contracts::analysis::load::AnalysisFacePreparation),
    AnalysisCompleted(Arc<spiling_analysis::run::RunProduct>),
    Import {
        edit: PreparedEdit,
        definitions: Vec<DefinitionState>,
        artifacts: Vec<(ArtifactId, Artifact)>,
        revision: SceneRevision,
    },
    Open {
        project: Project,
        definitions: Vec<DefinitionState>,
        artifacts: Vec<(ArtifactId, Artifact)>,
        revision: SceneRevision,
    },
    Save {
        receipt: SaveReceipt,
        copy_only: bool,
    },
    StorageMaintenance(storage::MaintenanceProduct),
    SurfaceImageImported {
        edit: PreparedEdit,
        image: SurfaceImageRecord,
        layer_id: SurfaceLayerId,
    },
    SurfaceImagePrepared(Arc<spiling_core::SurfaceImageAsset>),
    AppearancePaletteImported {
        edit: PreparedEdit,
        palette: spiling_contracts::appearance::PaletteRecord,
    },
    AppearanceCompared(Arc<appearance::ReportPublication>),
    OpticalCompared(Arc<optical::OpticalReportPublication>),
    StockMatched(Arc<stock::StockPublication>),
    OpticalConstructionApplied {
        edit: PreparedEdit,
        construction_index: u16,
    },
    Section,
    Manufacturing {
        edit: PreparedEdit,
        record: ManufacturingArtifactRecord,
    },
    Preflight(PreflightReport),
    AlternativeEvaluated {
        evaluation: ManufacturingAlternativeEvaluation,
        asset: Arc<spiling_core::ManufacturingAsset>,
        replay: spiling_manufacturing::EncodedReplayDisplay,
    },
    BedPlaced {
        edit: Option<(PreparedEdit, SceneRevision)>,
        placement: BedGroupPlacement,
    },
    DefinitionReloaded {
        edit: Option<(PreparedEdit, SceneRevision)>,
        definition: Option<DefinitionState>,
        artifact: Option<(ArtifactId, Artifact)>,
        diff: CadRevisionDiff,
    },
    OrientationsProposed {
        occurrence_id: OccurrenceId,
        proposals: Vec<OrientationProposal>,
    },
    LayoutPrepared(LayoutProposal),
    Verified {
        record: ManufacturingArtifactRecord,
        inspection: spiling_manufacturing::ManufacturingInspection,
        package: Option<spiling_manufacturing::delivery::EncodedDeliveryPackage>,
    },
}
struct Active {
    id: JobId,
    base: SceneRevision,
    project_base: ProjectRevision,
    artifact: ArtifactId,
    purpose: Purpose,
    cancel: Arc<AtomicBool>,
    deciding: bool,
    promote: bool,
    publication: Option<Publication>,
    failure: Option<JobError>,
}

struct StatusContext {
    snapshot: std::sync::Weak<spiling_core::Snapshot>,
    hash: SourceHash,
}

/// The dedicated native dispatcher owns bounded metadata and immutable encoded buffers.
/// Native values exist exclusively on Worker; publication is a two-phase ACK boundary.
pub struct Runtime {
    prepared_analysis_faces: Vec<spiling_contracts::analysis::load::AnalysisFacePreparation>,
    prepared_analysis_fasteners:
        Vec<spiling_contracts::analysis::fastener::AnalysisFastenerPreparation>,
    analysis_publication: Option<(JobId, Arc<spiling_analysis::run::RunProduct>)>,
    analysis_candidate: Option<Arc<spiling_analysis::run::RunProduct>>,
    pub session_id: SessionId,
    revision: SceneRevision,
    definitions: BTreeMap<DefinitionId, DefinitionState>,
    project: Project,
    uncertain_copy: Option<Arc<Storage>>,
    status_context: std::cell::RefCell<Option<StatusContext>>,
    artifacts: BTreeMap<ArtifactId, Artifact>,
    rejected_import_artifact: Option<(ArtifactId, SceneRevision, ProjectRevision)>,
    // One <=16 MiB replay allocation is staged by the sole worker, then borrowed
    // into the terminal ledger transaction after ACK and released immediately.
    replay_publication: Option<(JobId, spiling_manufacturing::EncodedReplayDisplay)>,
    // The verified delivery package, staged and released like the replay.
    package_publication: Option<(
        JobId,
        spiling_manufacturing::delivery::EncodedDeliveryPackage,
    )>,
    alternative_publication: Option<(JobId, Arc<spiling_core::ManufacturingAsset>)>,
    image_publication: Option<(JobId, Arc<spiling_core::SurfaceImageAsset>)>,
    appearance_publication: Option<(JobId, Arc<appearance::ReportPublication>)>,
    appearance_comparison: Option<(
        ProjectId,
        ProjectRevision,
        Arc<appearance::ReportPublication>,
    )>,
    optical_publication: Option<(JobId, Arc<optical::OpticalReportPublication>)>,
    pub(crate) stock_library: Option<stock::LibraryLocation>,
    stock_publication: Option<(JobId, Arc<stock::StockPublication>)>,
    optical_comparison: Option<(
        ProjectId,
        ProjectRevision,
        Arc<optical::OpticalReportPublication>,
    )>,
    released: VecDeque<ArtifactId>,
    jobs: BTreeMap<JobId, EngineJob>,
    terminal: VecDeque<JobId>,
    layout_proposal: Option<LayoutProposal>,
    next_job: u32,
    next_artifact: u32,
    active: Option<Active>,
    worker: Worker,
    watchdog: Watchdog,
    fault: Option<crate::ProjectFault>,
}
impl Runtime {
    pub fn new(fault: Option<crate::ProjectFault>) -> Self {
        Self {
            analysis_publication: None,
            analysis_candidate: None,
            prepared_analysis_faces: Vec::new(),
            prepared_analysis_fasteners: Vec::new(),
            session_id: SessionId::new(),
            revision: SceneRevision::ZERO,
            definitions: BTreeMap::new(),
            project: crate::resources::observed_project(Project::new()),
            uncertain_copy: None,
            status_context: Default::default(),
            artifacts: BTreeMap::new(),
            rejected_import_artifact: None,
            replay_publication: None,
            package_publication: None,
            alternative_publication: None,
            released: VecDeque::new(),
            image_publication: None,
            appearance_publication: None,
            appearance_comparison: None,
            optical_publication: None,
            stock_library: None,
            stock_publication: None,
            optical_comparison: None,
            jobs: BTreeMap::new(),
            terminal: VecDeque::new(),
            layout_proposal: None,
            next_job: 0,
            next_artifact: 0,
            active: None,
            worker: Worker::new(),
            watchdog: Watchdog::new(),
            fault,
        }
    }
    pub fn execute(&mut self, control: Control) -> Reply {
        match control {
            Control::Geometry(command) => self.control(command),
            Control::Project(command) => self.project_control(command),
            Control::Manufacturing(command) => self.manufacturing_control(command),
        }
    }

    pub fn revisions(&self) -> (SceneRevision, ProjectRevision) {
        (self.revision, self.project.info().revision)
    }

    /// Ephemeral native execution snapshot, never a second public job handle.
    pub fn job(&self, id: JobId) -> Option<EngineJob> {
        self.jobs.get(&id).cloned()
    }

    /// Returns whether cancellation lost to the promotion/durable commit boundary.
    /// Unknown and terminal correlations have no active cancellation boundary.
    pub fn cancel(&mut self, id: JobId) -> bool {
        let Some(job) = self.jobs.get_mut(&id) else {
            return false;
        };
        if job.status.is_terminal() {
            return false;
        }
        let committing = self.watchdog.cancel(id);
        if committing {
            job.stage = "committing".into();
        } else {
            job.status = JobStatus::Cancelling;
            job.stage = "cancelling".into();
        }
        committing
    }

    /// Current scene meshes are published only after native ACK and core commit.
    pub fn scene_artifacts(&self) -> impl Iterator<Item = ArtifactId> + '_ {
        let snapshot = self.project.snapshot();
        self.definitions
            .iter()
            .filter(move |(id, _)| snapshot.sources.contains_key(*id))
            .filter_map(|(_, definition)| match &definition.record.display {
                DefinitionDisplay::Mesh { artifact_id } => Some(*artifact_id),
                DefinitionDisplay::Unavailable { .. } | DefinitionDisplay::NotRequested => None,
            })
    }

    /// Publication borrows immutable retained buffers; staged output is inaccessible.
    pub fn artifact_chunks(
        &self,
        id: ArtifactId,
    ) -> Domain<impl Iterator<Item = (&ArtifactChunkMetadata, &[u8])>> {
        let artifact = self.artifacts.get(&id).ok_or_else(unknown)?;
        Ok(artifact
            .chunks
            .iter()
            .zip(artifact.bytes.iter().map(Vec::as_slice)))
    }

    pub fn replay_publication(
        &self,
        id: JobId,
    ) -> Option<&spiling_manufacturing::EncodedReplayDisplay> {
        self.replay_publication
            .as_ref()
            .filter(|(job, _)| *job == id)
            .map(|(_, replay)| replay)
    }

    pub fn release_replay_publication(&mut self, id: JobId) {
        if self
            .replay_publication
            .as_ref()
            .is_some_and(|(job, _)| *job == id)
        {
            self.replay_publication = None;
        }
        if self
            .package_publication
            .as_ref()
            .is_some_and(|(job, _)| *job == id)
        {
            self.package_publication = None;
        }
    }

    pub fn package_publication(
        &self,
        id: JobId,
    ) -> Option<&spiling_manufacturing::delivery::EncodedDeliveryPackage> {
        self.package_publication
            .as_ref()
            .filter(|(job, _)| *job == id)
            .map(|(_, package)| package)
    }

    pub fn alternative_publication(&self, id: JobId) -> Option<&spiling_core::ManufacturingAsset> {
        self.alternative_publication
            .as_ref()
            .filter(|(job, _)| *job == id)
            .map(|(_, asset)| asset.as_ref())
    }

    pub fn release_alternative_publication(&mut self, id: JobId) {
        if self
            .alternative_publication
            .as_ref()
            .is_some_and(|(job, _)| *job == id)
        {
            self.alternative_publication = None;
        }
        self.release_replay_publication(id);
    }

    pub fn poll(&mut self) -> Result<(), String> {
        loop {
            match self.worker.result.try_recv() {
                Ok(event) => self.event(event)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return Err("native worker disconnected; session interrupted".into());
                }
            }
        }
        if let Some((job, stage)) = self.worker.progress.lock().take()
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.id == job && !active.deciding)
            && let Some(current) = self.jobs.get_mut(&job)
            && current.status == JobStatus::Running
        {
            current.stage = stage;
        }
        if let Some(active) = &self.active
            && active.cancel.load(Ordering::Acquire)
            && !active.deciding
        {
            let job = self.jobs.get_mut(&active.id).unwrap();
            job.status = JobStatus::Cancelling;
            job.stage = "cancelling".into();
        }
        Ok(())
    }
    fn event(&mut self, event: Event) -> Result<(), String> {
        match event {
            Event {
                job,
                transition: Transition::Staged,
                staged: Some(result),
            } => {
                let mut active = self
                    .active
                    .take()
                    .ok_or("native result without an active job")?;
                if active.id != job || active.deciding {
                    return Err("native result correlation failure".into());
                }
                // Comparing produces evidence only, never a Core transaction. A
                // cancelled traversal must still deliver its incomplete report.
                let mut result = result;
                let rejected = self.worker.rejected_import.lock().take();
                if active.base == self.revision
                    && active.project_base == self.project.info().revision
                    && !active.cancel.load(Ordering::Acquire)
                    && let Err(JobError::Geometry { error }) = &mut result
                    && error.import_diagnostic.is_some()
                    && let Some((owner, mesh)) = rejected
                    && owner == job
                {
                    self.attach_import_preview(error, mesh)?;
                }
                let report_only = matches!(
                    active.purpose,
                    Purpose::CompareAppearance | Purpose::CompareOptical | Purpose::MatchStock
                );
                let durable = matches!(
                    &result,
                    Ok(Product::Saved {
                        copy_only: false,
                        ..
                    })
                ) || matches!(&result, Ok(Product::StorageMaintained(product)) if product.action != StorageMaintenanceAction::Stats);
                let publication =
                    if !durable && !report_only && active.cancel.load(Ordering::Acquire) {
                        Err(cancelled(&active.purpose))
                    } else if active.base != self.revision
                        || (matches!(
                            active.purpose,
                            Purpose::Compile
                                | Purpose::EvaluateAlternative
                                | Purpose::Preflight
                                | Purpose::Verify
                                | Purpose::ImportSurfaceImage { .. }
                                | Purpose::GetSurfaceImage
                                | Purpose::PrepareLayout
                                | Purpose::PlaceOnBed
                                | Purpose::ReloadDefinition
                                | Purpose::ProposeOrientations
                                | Purpose::ImportAppearancePalette
                                | Purpose::CompareAppearance
                                | Purpose::RunAnalysis { .. }
                                | Purpose::GetAnalysisResult
                                | Purpose::PrepareAnalysisFace
                                | Purpose::PrepareAnalysisFastener
                                | Purpose::GetAppearanceReport
                                | Purpose::CompareOptical
                                | Purpose::MatchStock
                                | Purpose::GetOpticalReport
                                | Purpose::ApplyOpticalConstruction
                        ) && active.project_base != self.project.info().revision)
                    {
                        Err(
                            if matches!(
                                active.purpose,
                                Purpose::Compile
                                    | Purpose::EvaluateAlternative
                                    | Purpose::Preflight
                                    | Purpose::Verify
                            ) {
                                ManufacturingError::new(
                                    ManufacturingErrorCode::StaleRevision,
                                    "manufacturing input revision is stale",
                                )
                                .into()
                            } else if matches!(
                                active.purpose,
                                Purpose::ImportSurfaceImage { .. } | Purpose::GetSurfaceImage
                            ) {
                                project_error(
                                    ProjectErrorCode::StaleRevision,
                                    "surface image input revision is stale",
                                )
                                .into()
                            } else {
                                stale().into()
                            },
                        )
                    } else {
                        result.and_then(|product| self.prepare(&active, product))
                    };
                match publication {
                    Ok(publication) => {
                        if durable || report_only || self.watchdog.begin_commit(job) {
                            let snapshot = match &publication.kind {
                                PublicationKind::Import { edit, .. } => Some(edit.snapshot()),
                                PublicationKind::Open { project, .. } => Some(project.snapshot()),
                                _ => None,
                            };
                            if let Some(snapshot) = snapshot {
                                let mut live = self.worker.live.lock();
                                for id in snapshot.sources.keys() {
                                    live.reserve(id.clone());
                                }
                            }
                            active.promote = true;
                            active.publication = Some(publication);
                        } else {
                            active.failure = Some(cancelled(&active.purpose));
                        }
                    }
                    Err(failure) => active.failure = Some(failure),
                }
                active.deciding = true;
                let record = self.jobs.get_mut(&job).unwrap();
                record.stage = if active.promote {
                    "committing"
                } else {
                    "discarding"
                }
                .into();
                record.status = if active.failure.as_ref().is_some_and(is_cancelled) {
                    JobStatus::Cancelling
                } else {
                    JobStatus::Running
                };
                self.worker
                    .command
                    .send(Command::decide(job, active.promote))
                    .map_err(|_| "native promotion channel disconnected")?;
                self.active = Some(active);
            }
            Event {
                job,
                transition: Transition::Acknowledged { promoted },
                staged: None,
            } => {
                let mut active = self.active.take().ok_or("native ACK without active job")?;
                if active.id != job || !active.deciding || active.promote != promoted {
                    return Err("native promotion ACK correlation failure".into());
                }
                let result = if promoted {
                    let publication = active
                        .publication
                        .ok_or("native promotion lacks staged metadata")?;
                    match publication.kind {
                        PublicationKind::Import {
                            edit,
                            definitions,
                            artifacts,
                            revision,
                        } => {
                            self.project
                                .commit(edit)
                                .map_err(|e| format!("core import ACK invariant: {e}"))?;
                            for definition in definitions {
                                self.definitions
                                    .insert(definition.record.definition_id.clone(), definition);
                            }
                            self.artifacts.extend(artifacts);
                            self.revision = revision;
                            Some(JobResult::Scene {
                                summary: self.summary(),
                            })
                        }
                        PublicationKind::Open {
                            project,
                            definitions,
                            artifacts,
                            revision,
                        } => {
                            self.project = project;
                            for definition in definitions {
                                self.definitions
                                    .insert(definition.record.definition_id.clone(), definition);
                            }
                            self.artifacts.extend(artifacts);
                            self.revision = revision;
                            Some(JobResult::Scene {
                                summary: self.summary(),
                            })
                        }
                        PublicationKind::Save { receipt, copy_only } => {
                            let outcome = receipt.outcome;
                            let durability_error = receipt.durability_error.clone();
                            if copy_only {
                                if outcome != PublicationOutcome::PublishedConfirmed {
                                    let error = durability_error.unwrap_or_else(|| {
                                        ProjectError::new(
                                            ProjectErrorCode::Io,
                                            "autosave copy publication did not confirm",
                                        )
                                    });
                                    active.failure = Some(error.into());
                                    None
                                } else {
                                    Some(JobResult::ProjectSaved {
                                        info: self.project.info(),
                                    })
                                }
                            } else {
                                self.project
                                    .mark_saved(receipt)
                                    .map_err(|e| format!("durable save ACK invariant: {e}"))?;
                                if outcome != PublicationOutcome::PublishedConfirmed {
                                    let error = durability_error.unwrap_or_else(|| {
                                        ProjectError::new(
                                            ProjectErrorCode::Io,
                                            "project save publication is uncertain; inspect or reopen explicitly before retrying",
                                        )
                                    });
                                    active.failure = Some(error.into());
                                    Some(JobResult::ProjectSaveUncertain {
                                        info: self.project.info(),
                                    })
                                } else {
                                    Some(JobResult::ProjectSaved {
                                        info: self.project.info(),
                                    })
                                }
                            }
                        }
                        PublicationKind::StorageMaintenance(product) => {
                            if let Some(receipt) = product.copy {
                                if receipt.outcome != PublicationOutcome::PublishedConfirmed {
                                    self.uncertain_copy = Some(receipt.storage);
                                    active.failure = Some(receipt.durability_error.unwrap_or_else(|| project_error(
                                        ProjectErrorCode::Io,
                                        "compact publication is uncertain; inspect target explicitly before retrying",
                                    )).into());
                                    None
                                } else if let Some(stats) = product.stats {
                                    Some(JobResult::ProjectStorageMaintained {
                                        action: product.action,
                                        stats,
                                    })
                                } else {
                                    active.failure = Some(project_error(ProjectErrorCode::Io,
                                        "compact target publication is confirmed but statistics could not be read; inspect target explicitly").into());
                                    None
                                }
                            } else {
                                Some(JobResult::ProjectStorageMaintained {
                                    action: product.action,
                                    stats: product
                                        .stats
                                        .ok_or("storage maintenance has no statistics")?,
                                })
                            }
                        }
                        PublicationKind::SurfaceImageImported {
                            edit,
                            image,
                            layer_id,
                        } => {
                            self.project
                                .commit(edit)
                                .map_err(|e| format!("core surface image ACK invariant: {e}"))?;
                            Some(JobResult::SurfaceImageImported {
                                info: self.project.info(),
                                image,
                                layer_id,
                            })
                        }
                        PublicationKind::SurfaceImagePrepared(asset) => {
                            if self.image_publication.is_some() {
                                return Err("unreleased surface image publication".into());
                            }
                            let record = asset.record().clone();
                            self.image_publication = Some((job, asset));
                            Some(JobResult::SurfaceImagePrepared {
                                project_id: self.project.info().project_id,
                                captured_revision: active.project_base,
                                record,
                            })
                        }
                        PublicationKind::AppearancePaletteImported { edit, palette } => {
                            self.project
                                .commit(edit)
                                .map_err(|error| format!("core palette ACK invariant: {error}"))?;
                            self.appearance_comparison = None;
                            self.optical_comparison = None;
                            Some(JobResult::AppearancePaletteImported {
                                info: self.project.info(),
                                palette,
                            })
                        }
                        PublicationKind::AnalysisCompleted(report) => {
                            if self.analysis_publication.is_some() {
                                return Err("unreleased analysis field publication".into());
                            }
                            let input_hash = report.summary.input_hash.clone();
                            let captured_revision = report.summary.captured_revision;
                            if matches!(active.purpose, Purpose::RunAnalysis { .. }) {
                                self.analysis_candidate = Some(report.clone());
                            }
                            self.analysis_publication = Some((job, report));
                            Some(JobResult::AnalysisCompleted {
                                read_revision: matches!(active.purpose, Purpose::GetAnalysisResult)
                                    .then_some(active.project_base),
                                project_id: self.project.info().project_id,
                                captured_revision,
                                input_hash,
                            })
                        }
                        PublicationKind::AppearanceCompared(report) => {
                            if self.appearance_publication.is_some() {
                                return Err("unreleased appearance report publication".into());
                            }
                            if matches!(active.purpose, Purpose::CompareAppearance) {
                                self.appearance_comparison =
                                    if !active.cancel.load(Ordering::Acquire)
                                        && report.record.complete
                                    {
                                        Some((
                                            self.project.info().project_id,
                                            active.project_base,
                                            report.clone(),
                                        ))
                                    } else {
                                        None
                                    };
                            }
                            let record = report.record.clone();
                            self.appearance_publication = Some((job, report));
                            Some(JobResult::AppearanceCompared {
                                project_id: self.project.info().project_id,
                                captured_revision: active.project_base,
                                record,
                            })
                        }
                        PublicationKind::OpticalConstructionApplied {
                            edit,
                            construction_index,
                        } => {
                            self.project.commit(edit).map_err(|error| {
                                format!("core optical construction ACK invariant: {error}")
                            })?;
                            Some(JobResult::OpticalConstructionApplied {
                                info: self.project.info(),
                                construction_index,
                            })
                        }
                        PublicationKind::StockMatched(report) => {
                            if self.stock_publication.is_some() {
                                return Err("unreleased stock publication".into());
                            }
                            let record = report.record.clone();
                            self.stock_publication = Some((job, report));
                            Some(JobResult::StockMatched {
                                project_id: self.project.info().project_id,
                                captured_revision: active.project_base,
                                record,
                            })
                        }
                        PublicationKind::OpticalCompared(report) => {
                            if self.optical_publication.is_some() {
                                return Err("unreleased optical report publication".into());
                            }
                            if matches!(active.purpose, Purpose::CompareOptical) {
                                self.optical_comparison = if !active.cancel.load(Ordering::Acquire)
                                    && report.record.complete
                                {
                                    Some((
                                        self.project.info().project_id,
                                        active.project_base,
                                        report.clone(),
                                    ))
                                } else {
                                    None
                                };
                            }
                            let record = report.record.clone();
                            self.optical_publication = Some((job, report));
                            Some(JobResult::OpticalCompared {
                                project_id: self.project.info().project_id,
                                captured_revision: active.project_base,
                                record,
                            })
                        }
                        PublicationKind::Manufacturing { edit, record } => {
                            self.project
                                .commit(edit)
                                .map_err(|e| format!("core manufacturing ACK invariant: {e}"))?;
                            Some(JobResult::ManufacturingCompiled {
                                info: self.project.info(),
                                record,
                            })
                        }
                        PublicationKind::Preflight(report) => {
                            Some(JobResult::ManufacturingPreflight { report })
                        }
                        PublicationKind::AlternativeEvaluated {
                            evaluation,
                            asset,
                            replay,
                        } => {
                            if self.alternative_publication.is_some()
                                || self.replay_publication.is_some()
                            {
                                return Err("unreleased alternative publication".into());
                            }
                            self.alternative_publication = Some((job, asset));
                            self.replay_publication = Some((job, replay));
                            Some(JobResult::ManufacturingAlternativeEvaluated { evaluation })
                        }
                        PublicationKind::LayoutPrepared(proposal) => {
                            self.layout_proposal = Some(proposal.clone());
                            Some(JobResult::LayoutPrepared { proposal })
                        }
                        PublicationKind::AnalysisFastenerPrepared(preparation) => {
                            self.prepared_analysis_fasteners
                                .retain(|face| face.reference != preparation.reference);
                            if self.prepared_analysis_fasteners.len()
                                >= spiling_contracts::analysis::MAX_ANALYSIS_PATCHES * 2
                            {
                                self.prepared_analysis_fasteners.remove(0);
                            }
                            self.prepared_analysis_fasteners.push(preparation.clone());
                            Some(JobResult::AnalysisFastenerPrepared { preparation })
                        }
                        PublicationKind::AnalysisFacePrepared(preparation) => {
                            self.prepared_analysis_faces
                                .retain(|face| face.reference != preparation.reference);
                            if self.prepared_analysis_faces.len()
                                >= spiling_contracts::analysis::MAX_ANALYSIS_PATCHES * 2
                            {
                                self.prepared_analysis_faces.remove(0);
                            }
                            self.prepared_analysis_faces.push(preparation.clone());
                            Some(JobResult::AnalysisFacePrepared { preparation })
                        }
                        PublicationKind::BedPlaced { edit, placement } => {
                            // One Core transaction (one undo step) for the group.
                            if let Some((edit, revision)) = edit {
                                self.project.commit(edit).map_err(|e| {
                                    format!("core bed placement ACK invariant: {e}")
                                })?;
                                self.revision = revision;
                                self.synchronize_native_pins();
                            }
                            Some(JobResult::BedPlaced {
                                summary: self.summary(),
                                placement,
                            })
                        }
                        PublicationKind::DefinitionReloaded {
                            edit,
                            definition,
                            artifact,
                            diff,
                        } => {
                            let applied = edit.is_some();
                            if let Some((edit, revision)) = edit {
                                self.project.commit(edit).map_err(|e| {
                                    format!("core definition reload ACK invariant: {e}")
                                })?;
                                if let Some(def) = definition {
                                    self.definitions
                                        .insert(def.record.definition_id.clone(), def);
                                }
                                if let Some((id, art)) = artifact {
                                    self.artifacts.insert(id, art);
                                }
                                self.revision = revision;
                                self.synchronize_native_pins();
                            }
                            Some(JobResult::DefinitionReloaded {
                                summary: self.summary(),
                                diff,
                                applied,
                            })
                        }
                        PublicationKind::OrientationsProposed {
                            occurrence_id,
                            proposals,
                        } => Some(JobResult::OrientationsProposed {
                            occurrence_id,
                            proposals,
                        }),
                        PublicationKind::Verified {
                            record,
                            inspection,
                            package,
                        } => {
                            let replay =
                                inspection.replay.as_ref().map(|replay| replay.info.clone());
                            if let Some(display) = inspection.replay {
                                if self.replay_publication.is_some() {
                                    return Err("unreleased replay publication".into());
                                }
                                self.replay_publication = Some((job, display));
                            }
                            let package_info = package.as_ref().map(|p| p.info.clone());
                            if let Some(package) = package {
                                if self.package_publication.is_some() {
                                    return Err("unreleased package publication".into());
                                }
                                self.package_publication = Some((job, package));
                            }
                            Some(JobResult::ManufacturingVerified {
                                record,
                                report: inspection.report,
                                provenance: inspection.provenance,
                                replay,
                                package: package_info,
                            })
                        }
                        PublicationKind::Section => {
                            self.artifacts.insert(
                                active.artifact,
                                publication
                                    .artifact
                                    .ok_or("section promotion lacks artifact")?,
                            );
                            Some(JobResult::Section {
                                artifact_id: active.artifact,
                            })
                        }
                    }
                } else {
                    None
                };
                let record = self.jobs.get_mut(&job).unwrap();
                record.status = if promoted && active.failure.is_none() {
                    JobStatus::Completed
                } else if active.failure.as_ref().is_some_and(is_cancelled) {
                    JobStatus::Cancelled
                } else {
                    JobStatus::Failed
                };
                record.stage = match record.status {
                    JobStatus::Completed => "completed",
                    JobStatus::Cancelled => "cancelled",
                    _ => "failed",
                }
                .into();
                record.result = result;
                record.error = active.failure;
                self.watchdog.finish(job);
                self.terminal.push_back(job);
                while self.terminal.len() > MAX_TERMINAL_JOBS as usize {
                    if let Some(old) = self.terminal.pop_front() {
                        self.jobs.remove(&old);
                    }
                }
                self.synchronize_native_pins();
            }
            _ => return Err("native event phase and staged payload disagree".into()),
        }
        Ok(())
    }
    fn prepare(&mut self, active: &Active, product: Product) -> Result<Publication, JobError> {
        match (&active.purpose, product) {
            (Purpose::PrepareAnalysisFastener, Product::AnalysisFastenerPrepared(preparation)) => {
                preparation.validate()?;
                if preparation.reference.session_id != self.session_id
                    || preparation.reference.scene_revision != active.base
                    || preparation.project_revision != active.project_base
                    || preparation.project_id != self.project.info().project_id
                {
                    return Err(stale().into());
                }
                Ok(Publication {
                    kind: PublicationKind::AnalysisFastenerPrepared(preparation),
                    artifact: None,
                })
            }
            (Purpose::PrepareAnalysisFace, Product::AnalysisFacePrepared(preparation)) => {
                preparation.validate()?;
                if preparation.reference.session_id != self.session_id
                    || preparation.reference.scene_revision != active.base
                    || preparation.project_revision != active.project_base
                    || preparation.project_id != self.project.info().project_id
                {
                    return Err(stale().into());
                }
                Ok(Publication {
                    kind: PublicationKind::AnalysisFacePrepared(preparation),
                    artifact: None,
                })
            }
            (
                Purpose::RunAnalysis { .. } | Purpose::GetAnalysisResult,
                Product::AnalysisCompleted(report),
            ) => Ok(Publication {
                kind: PublicationKind::AnalysisCompleted(report),
                artifact: None,
            }),
            (Purpose::MatchStock, Product::StockReport(report)) => Ok(Publication {
                kind: PublicationKind::StockMatched(report),
                artifact: None,
            }),
            (Purpose::ApplyOpticalConstruction, Product::OpticalConstruction(candidate)) => {
                let construction_index = candidate.construction_index();
                let edit = self
                    .project
                    .prepare(Edit::ApplyOpticalConstruction { candidate })?;
                Ok(Publication {
                    kind: PublicationKind::OpticalConstructionApplied {
                        edit,
                        construction_index,
                    },
                    artifact: None,
                })
            }
            (Purpose::ImportAppearancePalette, Product::AppearancePalette(asset)) => {
                let edit = self
                    .project
                    .prepare(Edit::ImportAppearancePalette { asset })?;
                let palette = edit
                    .snapshot()
                    .appearance_study
                    .palette
                    .clone()
                    .ok_or_else(|| {
                        project_error(ProjectErrorCode::InvalidProject, "prepared palette missing")
                    })?;
                Ok(Publication {
                    kind: PublicationKind::AppearancePaletteImported { edit, palette },
                    artifact: None,
                })
            }
            (
                Purpose::CompareAppearance | Purpose::GetAppearanceReport,
                Product::AppearanceReport(report),
            ) => Ok(Publication {
                kind: PublicationKind::AppearanceCompared(report),
                artifact: None,
            }),
            (
                Purpose::CompareOptical | Purpose::GetOpticalReport,
                Product::OpticalReport(report),
            ) => Ok(Publication {
                kind: PublicationKind::OpticalCompared(report),
                artifact: None,
            }),
            (
                Purpose::ImportSurfaceImage {
                    reference,
                    scope,
                    parameters,
                },
                Product::SurfaceImage(asset),
            ) => self.prepare_surface_image(reference, *scope, parameters, asset),
            (Purpose::GetSurfaceImage, Product::SurfaceImage(asset)) => Ok(Publication {
                kind: PublicationKind::SurfaceImagePrepared(asset),
                artifact: None,
            }),
            (Purpose::Import { pose }, Product::Import(parts)) => {
                let revision = self.revision.next()?;
                // Each source placement keeps its relation to the others; the
                // requested pose places the whole source.
                let mut occurrences = Vec::new();
                for (imported, placements) in &parts {
                    for placement in placements {
                        let placed = pose.compose(*placement);
                        placement::scene_bounds(placed, imported.bounds)?;
                        occurrences.push((imported.source.clone(), placed));
                    }
                }
                let edit = self
                    .project
                    .prepare(Edit::ImportParts { parts: occurrences })?;
                let mut definitions = Vec::new();
                let mut artifacts = Vec::new();
                let mut staged_bytes = 0;
                let mut staged_vertices = 0;
                let mut staged_triangles = 0;
                for (index, (imported, _)) in parts.into_iter().enumerate() {
                    let artifact_id = if index == 0 {
                        active.artifact
                    } else {
                        ArtifactId::new(allocate(&mut self.next_artifact, "artifact ID")?)?
                    };
                    let (definition, artifact) =
                        self.prepare_definition(imported, artifact_id, staged_bytes)?;
                    if let Some(definition) = definition {
                        staged_vertices += definition.vertices;
                        staged_triangles += definition.triangles;
                        staged_bytes += definition.bytes;
                        definitions.push(definition);
                    }
                    if let Some(artifact) = artifact {
                        artifacts.push((artifact_id, artifact));
                    }
                }
                // Staged artifacts are pinned definition meshes; their bytes,
                // not their count, are admitted.
                if self.definitions.len()
                    + definitions
                        .iter()
                        .filter(|definition| {
                            !self
                                .definitions
                                .contains_key(&definition.record.definition_id)
                        })
                        .count()
                    > MAX_DEFINITIONS as usize
                    || self.definitions.values().map(|d| d.vertices).sum::<u32>() + staged_vertices
                        > MAX_DISPLAY_VERTICES
                    || self.definitions.values().map(|d| d.triangles).sum::<u32>()
                        + staged_triangles
                        > MAX_DISPLAY_TRIANGLES
                {
                    return Err(resource("import exceeds retained/staged scene budget").into());
                }
                Ok(Publication {
                    kind: PublicationKind::Import {
                        edit,
                        definitions,
                        artifacts,
                        revision,
                    },
                    artifact: None,
                })
            }
            (
                Purpose::Open,
                Product::Open {
                    mut project,
                    imports,
                },
            ) => {
                let revision = self.revision.next()?;
                project.retain_high_water(&self.project)?;
                let mut definitions = Vec::new();
                let mut artifacts = Vec::new();
                let mut staged_bytes = 0;
                let mut staged_vertices = 0;
                let mut staged_triangles = 0;
                for imported in imports {
                    let artifact_id =
                        ArtifactId::new(allocate(&mut self.next_artifact, "artifact ID")?)?;
                    let (definition, artifact) =
                        self.prepare_definition(imported, artifact_id, staged_bytes)?;
                    if let Some(definition) = definition {
                        staged_vertices += definition.vertices;
                        staged_triangles += definition.triangles;
                        staged_bytes += definition.bytes;
                        definitions.push(definition);
                    }
                    if let Some(artifact) = artifact {
                        artifacts.push((artifact_id, artifact));
                    }
                }
                // Staged artifacts are pinned definition meshes; their bytes,
                // not their count, are admitted.
                if self.definitions.len()
                    + definitions
                        .iter()
                        .filter(|definition| {
                            !self
                                .definitions
                                .contains_key(&definition.record.definition_id)
                        })
                        .count()
                    > MAX_DEFINITIONS as usize
                    || self.definitions.values().map(|d| d.vertices).sum::<u32>() + staged_vertices
                        > MAX_DISPLAY_VERTICES
                    || self.definitions.values().map(|d| d.triangles).sum::<u32>()
                        + staged_triangles
                        > MAX_DISPLAY_TRIANGLES
                {
                    return Err(resource("open exceeds retained/staged scene budget").into());
                }
                for occurrence in project.snapshot().occurrences.values() {
                    let definition = definitions
                        .iter()
                        .find(|d| d.record.definition_id == occurrence.definition_id)
                        .or_else(|| self.definitions.get(&occurrence.definition_id))
                        .ok_or_else(stale)?;
                    placement::scene_bounds(occurrence.pose, definition.record.bounds_mm)?;
                }
                Ok(Publication {
                    kind: PublicationKind::Open {
                        project,
                        definitions,
                        artifacts,
                        revision,
                    },
                    artifact: None,
                })
            }
            (Purpose::Save, Product::Saved { receipt, copy_only }) => Ok(Publication {
                kind: PublicationKind::Save { receipt, copy_only },
                artifact: None,
            }),
            (Purpose::StorageMaintenance, Product::StorageMaintained(product)) => Ok(Publication {
                kind: PublicationKind::StorageMaintenance(product),
                artifact: None,
            }),
            (Purpose::Compile, Product::Compiled(asset)) => {
                let record = asset.record.clone();
                let edit = self
                    .project
                    .prepare(Edit::PublishManufacturing { asset })
                    .map_err(manufacturing::project_error)?;
                Ok(Publication {
                    kind: PublicationKind::Manufacturing { edit, record },
                    artifact: None,
                })
            }
            (Purpose::Preflight, Product::Preflight(report)) => {
                report.validate()?;
                Ok(Publication {
                    kind: PublicationKind::Preflight(report),
                    artifact: None,
                })
            }
            (
                Purpose::EvaluateAlternative,
                Product::AlternativeEvaluated {
                    evaluation,
                    asset,
                    replay,
                },
            ) => {
                evaluation.validate()?;
                Ok(Publication {
                    kind: PublicationKind::AlternativeEvaluated {
                        evaluation,
                        asset,
                        replay,
                    },
                    artifact: None,
                })
            }
            (Purpose::PrepareLayout, Product::LayoutPrepared(proposal)) => {
                proposal.validate()?;
                if proposal.session_id != self.session_id
                    || proposal.project_id != self.project.info().project_id
                    || proposal.scene_revision != active.base
                    || proposal.project_revision != active.project_base
                {
                    return Err(stale().into());
                }
                // Re-run Core admission against all retained history before exposing Apply.
                if !self.project.info().read_only
                    && (!proposal.placements.is_empty() || !proposal.additional_plates.is_empty())
                {
                    self.project.prepare(Edit::ApplyPlacement {
                        placements: proposal.placements.clone(),
                        additional: proposal
                            .additional_plates
                            .iter()
                            .map(|p| p.placements.clone())
                            .collect(),
                    })?;
                }
                Ok(Publication {
                    kind: PublicationKind::LayoutPrepared(proposal),
                    artifact: None,
                })
            }
            (Purpose::PlaceOnBed, Product::BedPlaced { moves, placement }) => {
                placement.validate()?;
                let edit = if moves.is_empty() {
                    None
                } else {
                    let edit = self.project.prepare(Edit::ApplyPlacement {
                        placements: moves,
                        additional: vec![],
                    })?;
                    Some((edit, self.revision.next()?))
                };
                Ok(Publication {
                    kind: PublicationKind::BedPlaced { edit, placement },
                    artifact: None,
                })
            }
            (
                Purpose::ReloadDefinition,
                Product::Reloaded {
                    imported,
                    diff,
                    preview_only,
                    confirm_ambiguous,
                },
            ) => {
                if preview_only {
                    return Ok(Publication {
                        kind: PublicationKind::DefinitionReloaded {
                            edit: None,
                            definition: None,
                            artifact: None,
                            diff,
                        },
                        artifact: None,
                    });
                }
                let imported = imported.ok_or_else(|| {
                    error(
                        GeometryErrorCode::KernelFailure,
                        "reload commit missing imported source",
                    )
                })?;
                let revision = self.revision.next()?;
                let new_source = imported.source.clone();
                let new_bounds = imported.bounds;
                let snapshot = self.project.snapshot();
                for occ in snapshot.occurrences.values() {
                    if occ.definition_id == diff.old_definition_id {
                        placement::scene_bounds(occ.pose, new_bounds)?;
                    }
                }
                let face_remapping = diff.accepted_remapping(confirm_ambiguous);
                let edit = self.project.prepare(Edit::ReloadDefinition {
                    old_definition_id: diff.old_definition_id.clone(),
                    new_source,
                    face_remapping,
                })?;
                let artifact_id = active.artifact;
                let (definition, artifact) = self.prepare_definition(imported, artifact_id, 0)?;
                if let Some(def) = &definition
                    && (self.definitions.len()
                        + usize::from(!self.definitions.contains_key(&def.record.definition_id))
                        > MAX_DEFINITIONS as usize
                        || self.definitions.values().map(|d| d.vertices).sum::<u32>()
                            + def.vertices
                            > MAX_DISPLAY_VERTICES
                        || self.definitions.values().map(|d| d.triangles).sum::<u32>()
                            + def.triangles
                            > MAX_DISPLAY_TRIANGLES)
                {
                    return Err(resource("reload exceeds retained/staged scene budget").into());
                }
                Ok(Publication {
                    kind: PublicationKind::DefinitionReloaded {
                        edit: Some((edit, revision)),
                        definition,
                        artifact: artifact.map(|a| (artifact_id, a)),
                        diff,
                    },
                    artifact: None,
                })
            }
            (
                Purpose::ProposeOrientations,
                Product::OrientationsProposed {
                    occurrence_id,
                    proposals,
                },
            ) => Ok(Publication {
                kind: PublicationKind::OrientationsProposed {
                    occurrence_id,
                    proposals,
                },
                artifact: None,
            }),
            (
                Purpose::Verify,
                Product::Verified {
                    record,
                    inspection,
                    package,
                },
            ) => Ok(Publication {
                kind: PublicationKind::Verified {
                    record,
                    inspection,
                    package,
                },
                artifact: None,
            }),
            (Purpose::Section, Product::Section(section)) => {
                if section.summary.total_bytes > MAX_ENGINE_ARTIFACT_BYTES - self.artifact_bytes() {
                    return Err(resource("section exceeds remaining artifact budget").into());
                }
                Ok(Publication {
                    kind: PublicationKind::Section,
                    artifact: Some(Artifact::section(section)),
                })
            }
            _ => Err(error(
                GeometryErrorCode::KernelFailure,
                "native staged product differs from requested job",
            )
            .into()),
        }
    }
    fn prepare_definition(
        &self,
        imported: worker::Imported,
        artifact_id: ArtifactId,
        staged_bytes: u32,
    ) -> Domain<(Option<DefinitionState>, Option<Artifact>)> {
        let definition_id = imported.definition_id;
        let (display, mesh) = match imported.display {
            worker::ImportedDisplay::Reused => {
                if !self.definitions.contains_key(&definition_id) {
                    return Err(stale());
                }
                return Ok((None, None));
            }
            worker::ImportedDisplay::Mesh(mesh) => {
                (DefinitionDisplay::Mesh { artifact_id }, Some(mesh))
            }
            worker::ImportedDisplay::Unavailable(error) => {
                (DefinitionDisplay::Unavailable { error }, None)
            }
            worker::ImportedDisplay::NotRequested => (DefinitionDisplay::NotRequested, None),
        };
        let record = DefinitionRecord {
            definition_id: definition_id.clone(),
            provenance: imported.provenance,
            face_count: imported.faces.len() as u32,
            bounds_mm: imported.bounds,
            display,
        };
        record.validate()?;
        if let Some(existing) = self.definitions.get(&definition_id) {
            let mut expected = existing.record.clone();
            expected.display = record.display.clone();
            if !matches!(existing.record.display, DefinitionDisplay::NotRequested)
                || matches!(record.display, DefinitionDisplay::NotRequested)
                || expected != record
                || existing.faces != imported.faces
            {
                return Err(error(
                    GeometryErrorCode::KernelFailure,
                    "duplicate native definition stage changed source or existing preview",
                ));
            }
        }
        let mut definition = DefinitionState {
            record,
            faces: imported.faces,
            vertices: 0,
            triangles: 0,
            bytes: 0,
        };
        let Some(mesh) = mesh else {
            return Ok((Some(definition), None));
        };
        let vertices: u32 = self.definitions.values().map(|d| d.vertices).sum();
        let triangles: u32 = self.definitions.values().map(|d| d.triangles).sum();
        let bytes: u32 = self.definitions.values().map(|d| d.bytes).sum();
        if mesh.vertex_count > MAX_DISPLAY_VERTICES - vertices
            || mesh.triangle_count > MAX_DISPLAY_TRIANGLES - triangles
            || mesh.total_bytes > (MAX_SCENE_MESH_BYTES - bytes).saturating_sub(staged_bytes)
            || mesh.total_bytes
                > (MAX_ENGINE_ARTIFACT_BYTES - self.artifact_bytes()).saturating_sub(staged_bytes)
        {
            return Err(resource(
                "staged mesh exceeds remaining scene/artifact budget",
            ));
        }
        definition.vertices = mesh.vertex_count;
        definition.triangles = mesh.triangle_count;
        definition.bytes = mesh.total_bytes;
        let mut chunks = Vec::with_capacity(mesh.chunks.len());
        let mut bytes = Vec::with_capacity(mesh.chunks.len());
        for chunk in mesh.chunks {
            chunks.push(ArtifactChunkMetadata::Mesh {
                metadata: chunk
                    .descriptor
                    .into_metadata(self.session_id.clone(), artifact_id),
            });
            bytes.push(chunk.bytes);
        }
        let artifact = Artifact {
            summary: ArtifactSummary::Mesh {
                artifact_id,
                definition_id,
                chunk_count: chunks.len() as u32,
                total_bytes: mesh.total_bytes,
            },
            chunks,
            bytes,
            loops: vec![],
            leased: true,
            pinned: true,
        };
        Ok((Some(definition), Some(artifact)))
    }
    fn artifact_bytes(&self) -> u32 {
        self.artifacts.values().map(Artifact::total_bytes).sum()
    }
    fn session(&self, session: &SessionId) -> Domain<()> {
        if session == &self.session_id {
            Ok(())
        } else {
            Err(stale())
        }
    }
    fn base(&self, session: &SessionId, revision: SceneRevision) -> Domain<()> {
        self.session(session)?;
        if revision != self.revision {
            return Err(stale());
        }
        if self.active.as_ref().is_some_and(|active| {
            active.deciding
                || matches!(
                    active.purpose,
                    Purpose::Open | Purpose::Save | Purpose::StorageMaintenance
                )
        }) {
            return Err(busy());
        }
        Ok(())
    }
    // Core replaces or copy-on-writes immutable snapshots on every semantic edit.
    // A Weak identity cache cannot retain a part or authorize another snapshot;
    // arbitrary/changed snapshots still pass Core's complete context validation.
    fn status_context_hash(
        &self,
        snapshot: &Arc<spiling_core::Snapshot>,
    ) -> Result<SourceHash, ProjectError> {
        if let Some(cached) = self.status_context.borrow().as_ref()
            && std::sync::Weak::ptr_eq(&cached.snapshot, &Arc::downgrade(snapshot))
        {
            return Ok(cached.hash.clone());
        }
        let hash = spiling_core::context_hash(snapshot)?;
        *self.status_context.borrow_mut() = Some(StatusContext {
            snapshot: Arc::downgrade(snapshot),
            hash: hash.clone(),
        });
        Ok(hash)
    }
    fn synchronize_native_pins(&mut self) {
        if self
            .rejected_import_artifact
            .is_some_and(|(_, scene, project)| {
                scene != self.revision || project != self.project.info().revision
            })
        {
            self.clear_import_preview();
        }
        let sources = self.project.retained_sources();
        let ids: std::collections::BTreeSet<_> = sources
            .iter()
            .map(|source| source.record.definition_id.clone())
            .collect();
        for source in &sources {
            if let Some(definition) = self.definitions.get_mut(&source.record.definition_id) {
                definition.record.provenance = source.record.provenance.clone();
            }
        }
        let removed: Vec<_> = self
            .definitions
            .iter()
            .filter(|(id, _)| !ids.contains(*id))
            .filter_map(|(_, definition)| match &definition.record.display {
                DefinitionDisplay::Mesh { artifact_id } => Some(*artifact_id),
                DefinitionDisplay::Unavailable { .. } | DefinitionDisplay::NotRequested => None,
            })
            .collect();
        self.definitions.retain(|id, _| ids.contains(id));
        for id in removed {
            if let Some(artifact) = self.artifacts.get_mut(&id) {
                artifact.pinned = false;
            }
            self.collect_artifact(id);
        }
        self.worker.live.lock().replace(ids);
    }
    fn summary(&self) -> SceneSummary {
        let snapshot = self.project.snapshot();
        let mut bounds: Option<AabbMm> = None;
        for occurrence in snapshot.occurrences.values() {
            let definition = &self.definitions[&occurrence.definition_id];
            let placed = placement::scene_bounds(occurrence.pose, definition.record.bounds_mm)
                .expect("validated placed bounds");
            if let Some(bounds) = &mut bounds {
                bounds.include(placed.min).expect("finite bounds");
                bounds.include(placed.max).expect("finite bounds");
            } else {
                bounds = Some(placed);
            }
        }
        SceneSummary {
            layout_id: snapshot.layout_id.clone(),
            session_id: self.session_id.clone(),
            revision: self.revision,
            definition_count: snapshot.active_sources().count() as u32,
            occurrence_count: snapshot.occurrences.len() as u32,
            bounds_mm: bounds,
            unique_mesh_bytes: snapshot
                .active_sources()
                .map(|a| self.definitions[&a.record.definition_id].bytes)
                .sum(),
        }
    }
    pub fn control(&mut self, command: GeometryCommand) -> Reply {
        match self.control_inner(command) {
            Ok(response) => response,
            Err(error) => Reply::Geometry(GeometryResponse::Error { error }),
        }
    }
    fn apply_edit(&mut self, edit: Edit) -> Reply {
        let prepared = match self.project.prepare(edit) {
            Ok(prepared) => prepared,
            Err(error) => return Reply::Geometry(GeometryResponse::ProjectError { error }),
        };
        let revision = match self.revision.next() {
            Ok(revision) => revision,
            Err(error) => return Reply::Geometry(GeometryResponse::Error { error }),
        };
        if let Err(error) = self.project.commit(prepared) {
            return Reply::Geometry(GeometryResponse::ProjectError { error });
        }
        self.revision = revision;
        self.synchronize_native_pins();
        Reply::Geometry(GeometryResponse::SceneChanged {
            summary: self.summary(),
        })
    }
    fn control_inner(&mut self, command: GeometryCommand) -> Domain<Reply> {
        match command {
            GeometryCommand::ImportPart {
                display,
                session_id,
                base_revision,
                source,
                options,
                initial_pose,
            } => {
                self.base(&session_id, base_revision)?;
                initial_pose.validate()?;
                source.validate()?;
                if self.active.is_some() {
                    return Err(busy());
                }
                if self.project.info().read_only {
                    return Ok(Reply::Geometry(GeometryResponse::ProjectError {
                        error: project_error(ProjectErrorCode::ReadOnly, "project is read-only"),
                    }));
                }
                if self.project.snapshot().occurrences.len() >= MAX_OCCURRENCES as usize {
                    return Err(resource("occurrence cap exceeded"));
                }
                let vertices = self.definitions.values().map(|d| d.vertices).sum::<u32>();
                let triangles = self.definitions.values().map(|d| d.triangles).sum::<u32>();
                let bytes = self.definitions.values().map(|d| d.bytes).sum::<u32>();
                let allowed_reuse = self.definitions.keys().cloned().collect();
                let retained_source_bytes = match self.project.retained_source_bytes() {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        return Ok(Reply::Geometry(GeometryResponse::ProjectError { error }));
                    }
                };
                self.clear_import_preview();
                self.start(
                    Purpose::Import { pose: initial_pose },
                    MAX_SCENE_MESH_BYTES,
                    move |_, _, _| {
                        Work::Import(worker::ImportRequest {
                            display,
                            source,
                            options,
                            allowed_reuse,
                            retained_source_bytes,
                            budget: worker::MeshBudget {
                                vertices: MAX_DISPLAY_VERTICES - vertices,
                                triangles: MAX_DISPLAY_TRIANGLES - triangles,
                                bytes: MAX_SCENE_MESH_BYTES - bytes,
                            },
                        })
                    },
                )
            }
            GeometryCommand::StartSection {
                session_id,
                base_revision,
                plane,
            } => {
                self.base(&session_id, base_revision)?;
                plane.validate()?;
                if self.active.is_some() {
                    return Err(busy());
                }
                let occurrences = self
                    .project
                    .snapshot()
                    .occurrences
                    .values()
                    .cloned()
                    .collect();
                let session = self.session_id.clone();
                let revision = self.revision;
                self.start(
                    Purpose::Section,
                    MAX_SECTION_BYTES,
                    move |_, artifact, _| Work::Section {
                        session,
                        artifact,
                        revision,
                        plane,
                        occurrences,
                    },
                )
            }
            GeometryCommand::PrepareLayout {
                session_id,
                base_revision,
                project_revision,
                request,
            } => {
                self.base(&session_id, base_revision)?;
                if self.active.is_some() {
                    return Err(busy());
                }
                if project_revision != self.project.info().revision {
                    return Err(stale());
                }
                request.validate()?;
                let snapshot = self.project.snapshot();
                let intent = snapshot.manufacturing_intent.clone().ok_or_else(|| {
                    error(
                        GeometryErrorCode::InvalidGeometry,
                        "Apply a printer and recipe before arranging",
                    )
                })?;
                let capture = self
                    .capture_compile_input(&snapshot, project_revision, intent, 0)
                    .map_err(|e| error(GeometryErrorCode::InvalidGeometry, e.message))?;
                let request = layout::Request {
                    session: self.session_id.clone(),
                    scene: self.revision,
                    request,
                    capture,
                    draft: self.project.placement_draft(),
                };
                self.layout_proposal = None;
                self.start(Purpose::PrepareLayout, 0, move |_, _, _| {
                    Work::PrepareLayout(request)
                })
            }
            GeometryCommand::ApplyLayout {
                session_id,
                base_revision,
                project_revision,
                proposal_id,
            } => {
                self.base(&session_id, base_revision)?;
                if self.active.is_some() {
                    return Err(busy());
                }
                if project_revision != self.project.info().revision {
                    return Err(stale());
                }
                let proposal = self
                    .layout_proposal
                    .as_ref()
                    .filter(|p| {
                        p.id == proposal_id
                            && p.session_id == session_id
                            && p.scene_revision == base_revision
                            && p.project_revision == project_revision
                    })
                    .ok_or_else(stale)?;
                if proposal.placements.is_empty() && proposal.additional_plates.is_empty() {
                    return Err(error(
                        GeometryErrorCode::InvalidGeometry,
                        "The proposal has no placement changes",
                    ));
                }
                let placements = proposal.placements.clone();
                let additional = proposal
                    .additional_plates
                    .iter()
                    .map(|p| p.placements.clone())
                    .collect();
                let reply = self.apply_edit(Edit::ApplyPlacement {
                    placements,
                    additional,
                });
                if matches!(
                    reply,
                    Reply::Geometry(GeometryResponse::SceneChanged { .. })
                ) {
                    self.layout_proposal = None;
                }
                Ok(reply)
            }
            GeometryCommand::PlaceOnBed {
                session_id,
                base_revision,
                project_revision,
                occurrence_id,
                center_xy,
                auto_orient,
                orientation_goal,
                load_axis_local,
                lay_flat_face,
            } => {
                self.base(&session_id, base_revision)?;
                if project_revision != self.project.info().revision {
                    return Err(stale());
                }
                if self.active.is_some() {
                    return Err(busy());
                }
                if self.project.info().read_only {
                    return Ok(Reply::Geometry(GeometryResponse::ProjectError {
                        error: project_error(ProjectErrorCode::ReadOnly, "project is read-only"),
                    }));
                }
                if lay_flat_face.is_some() && occurrence_id.is_none() {
                    return Err(error(
                        GeometryErrorCode::InvalidGeometry,
                        "Lay flat on face requires a specific part occurrence",
                    ));
                }
                if lay_flat_face.is_some() && (auto_orient || orientation_goal.is_some()) {
                    return Err(error(
                        GeometryErrorCode::InvalidGeometry,
                        "Lay flat on face cannot be combined with auto-orient",
                    ));
                }
                let snapshot = self.project.snapshot();
                let intent = snapshot.manufacturing_intent.clone().ok_or_else(|| {
                    error(
                        GeometryErrorCode::InvalidGeometry,
                        "Choose a printer before placing parts on the bed",
                    )
                })?;
                if snapshot.occurrences.is_empty() {
                    return Err(error(
                        GeometryErrorCode::InvalidGeometry,
                        "Add a part before placing parts on the bed",
                    ));
                }
                if let Some(id) = occurrence_id
                    && !snapshot.occurrences.contains_key(&id)
                {
                    return Err(unknown());
                }
                let effective_load_axis = load_axis_local.or_else(|| {
                    occurrence_id.and_then(|id| {
                        dominant_load_axis_from_analysis(
                            &snapshot.analysis,
                            &snapshot.layout_id,
                            id,
                        )
                    })
                });
                let envelope = intent.printer.build_envelope;
                // Each member's own resting brackets: a wide XY envelope at the
                // real bed height only gathers them; the group rule decides.
                let wide = AabbMm {
                    min: [-1.0e5, -1.0e5, envelope.min[2]],
                    max: [1.0e5, 1.0e5, 1.0e5],
                };
                let contact_tolerance_mm = intent.printer.motion_resolution.z_mm;
                let requests = snapshot
                    .occurrences
                    .values()
                    .filter(|occurrence| {
                        occurrence_id.is_none_or(|id| id == occurrence.occurrence_id)
                    })
                    .map(|occurrence| bed_pose::Request {
                        occurrence_id: occurrence.occurrence_id,
                        definition_id: occurrence.definition_id.clone(),
                        pose: occurrence.pose,
                        envelope_mm: wide,
                        contact_tolerance_mm,
                    })
                    .collect();
                let retained_source_bytes = self
                    .project
                    .retained_source_bytes()
                    .map_err(|cause| error(GeometryErrorCode::ResourceLimit, cause.message))?;
                let printer = Box::new(intent.printer.clone());
                let hardware = intent.hardware.clone();
                let layer_height_mm = intent.recipe.layer_height_mm;
                self.start(Purpose::PlaceOnBed, 0, move |_, _, _| Work::PlaceOnBed {
                    requests,
                    retained_source_bytes,
                    printer,
                    hardware,
                    layer_height_mm,
                    center_xy,
                    auto_orient,
                    orientation_goal,
                    load_axis_local: effective_load_axis,
                    lay_flat_face,
                })
            }
            GeometryCommand::ProposeOrientations {
                session_id,
                base_revision,
                project_revision,
                occurrence_id,
                load_axis_local,
            } => {
                self.base(&session_id, base_revision)?;
                if project_revision != self.project.info().revision {
                    return Err(stale());
                }
                if self.active.is_some() {
                    return Err(busy());
                }
                let snapshot = self.project.snapshot();
                let intent = snapshot.manufacturing_intent.clone().ok_or_else(|| {
                    error(
                        GeometryErrorCode::InvalidGeometry,
                        "Choose a printer before proposing print orientations",
                    )
                })?;
                let occurrence = snapshot
                    .occurrences
                    .get(&occurrence_id)
                    .ok_or_else(unknown)?;
                let effective_load_axis = load_axis_local.or_else(|| {
                    dominant_load_axis_from_analysis(
                        &snapshot.analysis,
                        &snapshot.layout_id,
                        occurrence_id,
                    )
                });
                let retained_source_bytes = self
                    .project
                    .retained_source_bytes()
                    .map_err(|cause| error(GeometryErrorCode::ResourceLimit, cause.message))?;
                let printer = Box::new(intent.printer.clone());
                let layer_height_mm = intent.recipe.layer_height_mm;
                let definition_id = occurrence.definition_id.clone();
                let current_pose = occurrence.pose;
                self.start(Purpose::ProposeOrientations, 0, move |_, _, _| {
                    Work::ProposeOrientations {
                        occurrence_id,
                        definition_id,
                        current_pose,
                        retained_source_bytes,
                        printer,
                        layer_height_mm,
                        load_axis_local: effective_load_axis,
                    }
                })
            }
            GeometryCommand::ReloadDefinition {
                session_id,
                base_revision,
                project_revision,
                definition_id,
                source,
                options,
                display,
                preview_only,
                confirm_ambiguous,
            } => {
                self.base(&session_id, base_revision)?;
                source.validate()?;
                if project_revision != self.project.info().revision {
                    return Err(stale());
                }
                if self.active.is_some() {
                    return Err(busy());
                }
                if !preview_only && self.project.info().read_only {
                    return Ok(Reply::Geometry(GeometryResponse::ProjectError {
                        error: project_error(ProjectErrorCode::ReadOnly, "project is read-only"),
                    }));
                }
                if !self.project.snapshot().sources.contains_key(&definition_id) {
                    return Err(unknown());
                }
                let vertices = self.definitions.values().map(|d| d.vertices).sum::<u32>();
                let triangles = self.definitions.values().map(|d| d.triangles).sum::<u32>();
                let bytes = self.definitions.values().map(|d| d.bytes).sum::<u32>();
                let allowed_reuse = self.definitions.keys().cloned().collect();
                let retained_source_bytes = match self.project.retained_source_bytes() {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        return Ok(Reply::Geometry(GeometryResponse::ProjectError { error }));
                    }
                };
                let effective_display = if preview_only {
                    SourceDisplayDemand::None
                } else {
                    display
                };
                self.start(
                    Purpose::ReloadDefinition,
                    if preview_only {
                        0
                    } else {
                        MAX_SCENE_MESH_BYTES
                    },
                    move |_, _, _| Work::ReloadDefinition {
                        old_definition_id: definition_id,
                        import: worker::ImportRequest {
                            display: effective_display,
                            source,
                            options,
                            allowed_reuse,
                            retained_source_bytes,
                            budget: worker::MeshBudget {
                                vertices: MAX_DISPLAY_VERTICES - vertices,
                                triangles: MAX_DISPLAY_TRIANGLES - triangles,
                                bytes: MAX_SCENE_MESH_BYTES - bytes,
                            },
                        },
                        preview_only,
                        confirm_ambiguous,
                    },
                )
            }
            GeometryCommand::AddInstance {
                session_id,
                base_revision,
                definition_id,
                pose,
            } => {
                self.base(&session_id, base_revision)?;
                pose.validate()?;
                let definition = self.definitions.get(&definition_id).ok_or_else(unknown)?;
                placement::scene_bounds(pose, definition.record.bounds_mm).map_err(|_| {
                    error(
                        GeometryErrorCode::InvalidPose,
                        "placed bounds overflow finite scene coordinates",
                    )
                })?;
                Ok(self.apply_edit(Edit::Add {
                    definition_id,
                    pose,
                }))
            }
            GeometryCommand::SetInstancePose {
                session_id,
                base_revision,
                project_revision,
                occurrence_id,
                pose,
            } => {
                self.base(&session_id, base_revision)?;
                if project_revision != self.project.info().revision {
                    return Err(stale());
                }
                pose.validate()?;
                let snapshot = self.project.snapshot();
                let occurrence = snapshot
                    .occurrences
                    .get(&occurrence_id)
                    .ok_or_else(unknown)?;
                placement::scene_bounds(
                    pose,
                    self.definitions[&occurrence.definition_id].record.bounds_mm,
                )
                .map_err(|_| {
                    error(
                        GeometryErrorCode::InvalidPose,
                        "placed bounds overflow finite scene coordinates",
                    )
                })?;
                Ok(self.apply_edit(Edit::SetPose {
                    occurrence_id,
                    pose,
                }))
            }
            GeometryCommand::RemoveInstance {
                session_id,
                base_revision,
                occurrence_id,
            } => {
                self.base(&session_id, base_revision)?;
                Ok(self.apply_edit(Edit::Remove { occurrence_id }))
            }
            GeometryCommand::GetLayoutOverview {
                session_id,
                scene_revision,
                project_revision,
            } => {
                self.session(&session_id)?;
                if scene_revision != self.revision
                    || project_revision != self.project.info().revision
                {
                    return Err(stale());
                }
                Ok(Reply::Geometry(GeometryResponse::LayoutOverview {
                    summary: self.layout_overview()?,
                }))
            }
            GeometryCommand::GetLayoutOverviewPage {
                session_id,
                scene_revision,
                project_revision,
                kind,
                offset,
            } => {
                self.session(&session_id)?;
                if scene_revision != self.revision
                    || project_revision != self.project.info().revision
                {
                    return Err(stale());
                }
                Ok(Reply::Geometry(self.layout_overview_page(kind, offset)?))
            }
            GeometryCommand::GetScene { session_id } => {
                self.session(&session_id)?;
                Ok(Reply::Geometry(GeometryResponse::Scene {
                    summary: self.summary(),
                }))
            }
            GeometryCommand::GetScenePage {
                session_id,
                revision,
                kind,
                offset,
            } => {
                self.session(&session_id)?;
                if revision != self.revision {
                    return Err(stale());
                }
                let snapshot = self.project.snapshot();
                let count = match kind {
                    ScenePageKind::Definitions => snapshot.active_sources().count(),
                    ScenePageKind::Occurrences => snapshot.occurrences.len(),
                };
                let (start, end, next_offset) = page(count, offset, SCENE_PAGE_SIZE)?;
                let definitions = if kind == ScenePageKind::Definitions {
                    snapshot
                        .active_sources()
                        .skip(start)
                        .take(end - start)
                        .map(|a| self.definitions[&a.record.definition_id].record.clone())
                        .collect()
                } else {
                    vec![]
                };
                let occurrences = if kind == ScenePageKind::Occurrences {
                    snapshot
                        .occurrences
                        .values()
                        .skip(start)
                        .take(end - start)
                        .cloned()
                        .collect()
                } else {
                    vec![]
                };
                Ok(Reply::Geometry(GeometryResponse::ScenePage {
                    definitions,
                    occurrences,
                    next_offset,
                }))
            }
            GeometryCommand::GetFaceIndexPage {
                session_id,
                definition_id,
                offset,
            } => {
                self.session(&session_id)?;
                if !self.project.snapshot().sources.contains_key(&definition_id) {
                    return Err(unknown());
                }
                let definition = self.definitions.get(&definition_id).ok_or_else(unknown)?;
                let (start, end, next_offset) =
                    page(definition.faces.len(), offset, FACE_PAGE_SIZE)?;
                let faces = definition
                    .faces
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(end - start)
                    .map(|(ordinal, f)| FaceIndexRow {
                        ordinal: ordinal as u32,
                        face_id: f.face_id.clone(),
                    })
                    .collect();
                Ok(Reply::Geometry(GeometryResponse::FaceIndexPage {
                    faces,
                    next_offset,
                }))
            }
            GeometryCommand::InspectFace { reference } => {
                self.session(&reference.session_id)?;
                if reference.scene_revision != self.revision {
                    return Err(stale());
                }
                let snapshot = self.project.snapshot();
                let occurrence = snapshot
                    .occurrences
                    .get(&reference.occurrence_id)
                    .ok_or_else(unknown)?;
                if occurrence.definition_id != reference.definition_id {
                    return Err(unknown());
                }
                let definition = self
                    .definitions
                    .get(&reference.definition_id)
                    .ok_or_else(unknown)?;
                let face = definition
                    .faces
                    .iter()
                    .find(|f| f.face_id == reference.face_id)
                    .ok_or_else(unknown)?
                    .clone();
                Ok(Reply::Geometry(GeometryResponse::FaceInspection {
                    inspection: FaceInspection {
                        reference,
                        face,
                        pose: occurrence.pose,
                        provenance: definition.record.provenance.clone(),
                    },
                }))
            }
            GeometryCommand::GetArtifactPage {
                session_id,
                artifact_id,
                kind,
                offset,
            } => {
                self.session(&session_id)?;
                let artifact = self.artifacts.get(&artifact_id).ok_or_else(unknown)?;
                let count = match kind {
                    ArtifactPageKind::Chunks => artifact.chunks.len(),
                    ArtifactPageKind::Loops => artifact.loops.len(),
                };
                let (start, end, next_offset) = page(count, offset, ARTIFACT_PAGE_SIZE)?;
                let chunks = if kind == ArtifactPageKind::Chunks {
                    artifact.chunks[start..end].to_vec()
                } else {
                    vec![]
                };
                let loops = if kind == ArtifactPageKind::Loops {
                    artifact.loops[start..end].to_vec()
                } else {
                    vec![]
                };
                Ok(Reply::Geometry(GeometryResponse::ArtifactPage {
                    summary: artifact.summary.clone(),
                    chunks,
                    loops,
                    resources: vec![],
                    next_offset,
                }))
            }
            GeometryCommand::ReleaseArtifact {
                session_id,
                artifact_id,
            } => {
                self.session(&session_id)?;
                if let Some(artifact) = self.artifacts.get_mut(&artifact_id) {
                    if self
                        .rejected_import_artifact
                        .is_some_and(|(id, _, _)| id == artifact_id)
                    {
                        self.rejected_import_artifact = None;
                    }
                    artifact.leased = false;
                    self.collect_artifact(artifact_id);
                } else if !self.released.contains(&artifact_id) {
                    return Err(unknown());
                }
                Ok(Reply::Geometry(GeometryResponse::Released {}))
            }
        }
    }
    pub fn project_control(&mut self, command: ProjectCommand) -> Reply {
        match self.project_control_inner(command) {
            Ok(response) => response,
            Err(error) => Reply::Project(ProjectResponse::Error { error }),
        }
    }
    fn project_base(&self, session: &SessionId, base: SceneRevision) -> Result<(), ProjectError> {
        if session != &self.session_id || base != self.revision {
            return Err(project_error(
                ProjectErrorCode::StaleRevision,
                "session or scene revision is stale",
            ));
        }
        if self.active.as_ref().is_some_and(|active| {
            active.deciding
                || matches!(
                    active.purpose,
                    Purpose::Open | Purpose::Save | Purpose::StorageMaintenance
                )
        }) {
            return Err(project_error(
                ProjectErrorCode::Busy,
                "a project job or promotion is active",
            ));
        }
        Ok(())
    }
    fn check_layout(
        &self,
        layout: &spiling_contracts::project::PrintLayoutId,
    ) -> Result<(), ProjectError> {
        if layout != &self.project.snapshot().layout_id {
            return Err(project_error(
                ProjectErrorCode::StaleRevision,
                "the addressed print layout is not the current scene",
            ));
        }
        Ok(())
    }
    fn metadata_base(
        &self,
        session: &SessionId,
        base: ProjectRevision,
    ) -> Result<(), ProjectError> {
        if session != &self.session_id || base != self.project.info().revision {
            return Err(project_error(
                ProjectErrorCode::StaleRevision,
                "session or project revision is stale",
            ));
        }
        if self.project.info().read_only {
            return Err(project_error(
                ProjectErrorCode::ReadOnly,
                "project is read-only",
            ));
        }
        if self.active.as_ref().is_some_and(|active| {
            active.deciding
                || matches!(
                    active.purpose,
                    Purpose::Open | Purpose::Save | Purpose::StorageMaintenance
                )
        }) {
            return Err(project_error(
                ProjectErrorCode::Busy,
                "a project job or promotion is active",
            ));
        }
        Ok(())
    }
    fn commit_metadata_edit(&mut self, edit: Edit) -> Result<Reply, ProjectError> {
        let edit = self.project.prepare(edit)?;
        self.project.commit(edit)?;
        self.synchronize_native_pins();
        Ok(Reply::Project(ProjectResponse::Status {
            info: self.project.info(),
        }))
    }
    fn replace_allowed(&self, discard: bool) -> Result<(), ProjectError> {
        if self.active.is_some() {
            return Err(project_error(
                ProjectErrorCode::Busy,
                "an engine job is active",
            ));
        }
        if self.project.info().dirty && !discard {
            return Err(project_error(
                ProjectErrorCode::DirtyProject,
                "replacement requires explicit discard of unsaved changes",
            ));
        }
        Ok(())
    }
    fn project_control_inner(&mut self, command: ProjectCommand) -> Result<Reply, ProjectError> {
        match command {
            ProjectCommand::MatchStock {
                session_id,
                base_revision,
                query,
            } => self.match_stock(&session_id, base_revision, query, false),
            ProjectCommand::PutRecipe {
                session_id,
                base_revision,
                transfer,
                expected,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::PutRecipe { transfer, expected })
            }
            ProjectCommand::LoadRecipeStudy {
                session_id,
                base_revision,
                reference,
                context,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::LoadRecipeStudy { reference, context })
            }
            ProjectCommand::CaptureRecipe {
                session_id,
                base_revision,
                id,
                name,
                ingredients,
                expected,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::CaptureRecipe {
                    id,
                    name,
                    ingredients,
                    expected,
                })
            }
            ProjectCommand::GetRecipe {
                session_id,
                base_revision,
                reference,
            } => {
                if session_id != self.session_id || base_revision != self.project.info().revision {
                    return Err(project_error(
                        ProjectErrorCode::StaleRevision,
                        "project recipe query is stale",
                    ));
                }
                let collection = self
                    .project
                    .snapshot()
                    .materials
                    .as_ref()
                    .map(|a| a.document())
                    .transpose()?
                    .unwrap_or_default();
                let transfer = collection
                    .recipe_transfer(&reference)
                    .map_err(|e| project_error(ProjectErrorCode::InvalidProject, &e))?;
                Ok(Reply::Project(ProjectResponse::Recipe { transfer }))
            }
            ProjectCommand::ListRecipes {
                session_id,
                base_revision,
                offset,
            } => {
                use spiling_contracts::library::*;
                if session_id != self.session_id || base_revision != self.project.info().revision {
                    return Err(project_error(
                        ProjectErrorCode::StaleRevision,
                        "project recipe query is stale",
                    ));
                }
                let collection = self
                    .project
                    .snapshot()
                    .materials
                    .as_ref()
                    .map(|a| a.document())
                    .transpose()?
                    .unwrap_or_default();
                let total = collection.recipes.len() as u32;
                if offset > total {
                    return Err(project_error(
                        ProjectErrorCode::InvalidProject,
                        "recipe offset exceeds collection",
                    ));
                }
                let entries = collection
                    .recipes
                    .iter()
                    .skip(offset as usize)
                    .take(MAX_LIBRARY_PAGE as usize)
                    .map(RecipeSummary::from)
                    .collect::<Vec<_>>();
                let end = offset + entries.len() as u32;
                Ok(Reply::Project(ProjectResponse::Recipes {
                    entries,
                    total,
                    next_offset: (end < total).then_some(end),
                }))
            }
            ProjectCommand::SelectPrintLayout {
                session_id,
                base_revision,
                layout_id,
            } => {
                if session_id != self.session_id || base_revision != self.project.info().revision {
                    return Err(project_error(
                        ProjectErrorCode::StaleRevision,
                        "print layout navigation is stale",
                    ));
                }
                if self.active.is_some() {
                    return Err(ProjectError::new(
                        ProjectErrorCode::Busy,
                        "an engine job is active",
                    ));
                }
                if self.project.snapshot().layout_id != layout_id {
                    let revision = project_scene_revision(self.revision)?;
                    self.project.select_layout(&layout_id)?;
                    self.revision = revision;
                    self.layout_proposal = None;
                }
                Ok(Reply::Project(ProjectResponse::SceneChanged {
                    info: self.project.info(),
                    summary: self.summary(),
                }))
            }
            ProjectCommand::EditPrintLayout {
                session_id,
                base_revision,
                edit,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                if self.active.is_some() {
                    return Err(ProjectError::new(
                        ProjectErrorCode::Busy,
                        "an engine job is active",
                    ));
                }
                let revision = project_scene_revision(self.revision)?;
                let prepared = self.project.prepare(Edit::PrintLayout { edit })?;
                self.project.commit(prepared)?;
                self.revision = revision;
                self.layout_proposal = None;
                self.synchronize_native_pins();
                Ok(Reply::Project(ProjectResponse::SceneChanged {
                    info: self.project.info(),
                    summary: self.summary(),
                }))
            }
            ProjectCommand::SetHardware {
                layout_id,
                session_id,
                base_revision,
                capture,
            } => {
                self.check_layout(&layout_id)?;
                self.metadata_base(&session_id, base_revision)?;
                if self.project.info().hardware == capture {
                    Ok(Reply::Project(ProjectResponse::Status {
                        info: self.project.info(),
                    }))
                } else {
                    self.commit_metadata_edit(Edit::SetHardware { capture })
                }
            }
            ProjectCommand::GetManufacturingOption {
                layout_id,
                session_id,
                base_revision,
                id,
            } => {
                self.check_layout(&layout_id)?;
                if session_id != self.session_id || base_revision != self.project.info().revision {
                    return Err(project_error(
                        ProjectErrorCode::StaleRevision,
                        "manufacturing option query is stale",
                    ));
                }
                let option = self
                    .project
                    .snapshot()
                    .manufacturing_options
                    .iter()
                    .find(|option| option.id == id)
                    .cloned()
                    .ok_or_else(|| {
                        project_error(
                            ProjectErrorCode::MissingAsset,
                            "manufacturing option is absent",
                        )
                    })?;
                Ok(Reply::Project(ProjectResponse::ManufacturingOption {
                    option,
                }))
            }
            ProjectCommand::RetainManufacturingOption {
                layout_id,
                session_id,
                base_revision,
                option,
            } => {
                self.check_layout(&layout_id)?;
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::RetainManufacturingOption { option })
            }
            ProjectCommand::RemoveManufacturingOption {
                layout_id,
                session_id,
                base_revision,
                id,
            } => {
                self.check_layout(&layout_id)?;
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::RemoveManufacturingOption { id })
            }
            ProjectCommand::ApplyManufacturingOption {
                layout_id,
                session_id,
                base_revision,
                id,
            } => {
                self.check_layout(&layout_id)?;
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::ApplyManufacturingOption { id })
            }
            ProjectCommand::PutFilament {
                session_id,
                base_revision,
                revision,
                origin,
                expected,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::PutFilament {
                    revision,
                    origin,
                    expected,
                })
            }
            ProjectCommand::GetFilament {
                session_id,
                base_revision,
                reference,
            } => {
                if session_id != self.session_id || base_revision != self.project.info().revision {
                    return Err(project_error(
                        ProjectErrorCode::StaleRevision,
                        "project material query is stale",
                    ));
                }
                let collection = self
                    .project
                    .snapshot()
                    .materials
                    .as_ref()
                    .map(|a| a.document())
                    .transpose()?
                    .unwrap_or_default();
                let revision = collection
                    .revisions
                    .into_iter()
                    .find(|r| r.reference == reference)
                    .ok_or_else(|| {
                        project_error(
                            ProjectErrorCode::MissingAsset,
                            "project filament revision is absent",
                        )
                    })?;
                Ok(Reply::Project(ProjectResponse::Filament { revision }))
            }
            ProjectCommand::ListFilaments {
                session_id,
                base_revision,
                offset,
            } => {
                use spiling_contracts::library::*;
                if session_id != self.session_id || base_revision != self.project.info().revision {
                    return Err(project_error(
                        ProjectErrorCode::StaleRevision,
                        "project material query is stale",
                    ));
                }
                let collection = self
                    .project
                    .snapshot()
                    .materials
                    .as_ref()
                    .map(|a| a.document())
                    .transpose()?
                    .unwrap_or_default();
                if offset as usize > collection.entries.len() {
                    return Err(project_error(
                        ProjectErrorCode::InvalidProject,
                        "project material page offset is invalid",
                    ));
                }
                let total = collection.entries.len() as u32;
                let entries = collection
                    .entries
                    .iter()
                    .skip(offset as usize)
                    .take(MAX_LIBRARY_PAGE as usize)
                    .map(|entry| {
                        let definition = collection
                            .resolve(&entry.current)
                            .expect("validated collection closure");
                        LibraryFilamentSummary {
                            declaration: definition.declaration.clone(),
                            entry: entry.clone(),
                            name: definition.name.clone(),
                            material: definition.material.clone(),
                            color_name: definition.color_name.clone(),
                            appearance: definition.appearance.clone(),
                            profile_count: definition.profiles.len() as u32,
                            on_hand_spools: 0,
                            earlier_spools: 0,
                        }
                    })
                    .collect::<Vec<_>>();
                let end = offset + entries.len() as u32;
                Ok(Reply::Project(ProjectResponse::Filaments {
                    entries,
                    total,
                    next_offset: (end < total).then_some(end),
                }))
            }
            ProjectCommand::StorageMaintenance {
                session_id,
                base_revision,
                action,
                target,
            } => self.maintain_storage(&session_id, base_revision, action, target),
            ProjectCommand::ImportAppearancePalette {
                session_id,
                base_revision,
                source,
            } => self.import_appearance_palette(&session_id, base_revision, source),
            ProjectCommand::SetAppearanceTarget {
                session_id,
                base_revision,
                target,
                limits,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.appearance_comparison = None;
                self.commit_metadata_edit(Edit::SetAppearanceTarget { target, limits })
            }
            ProjectCommand::AttachAnalysisResult {
                session_id,
                base_revision,
                input_hash,
            } => self.attach_analysis_result(&session_id, base_revision, &input_hash),
            ProjectCommand::PrepareAnalysisFastener {
                session_id,
                base_revision,
                reference,
            } => self.prepare_analysis_fastener(&session_id, base_revision, reference),
            ProjectCommand::PrepareAnalysisFace {
                session_id,
                base_revision,
                reference,
            } => self.prepare_analysis_face(&session_id, base_revision, reference),
            ProjectCommand::GetAnalysisResult {
                session_id,
                base_revision,
                case_id,
            } => self.get_analysis_result(&session_id, base_revision, &case_id),
            ProjectCommand::RunAnalysis {
                session_id,
                base_revision,
                case_id,
                settings,
            } => self.run_analysis(&session_id, base_revision, &case_id, settings),
            ProjectCommand::CompareAppearance {
                session_id,
                base_revision,
            } => self.compare_appearance(&session_id, base_revision),
            ProjectCommand::GetAppearanceReport {
                session_id,
                base_revision,
            } => self.get_appearance_report(&session_id, base_revision),
            ProjectCommand::AcceptAppearanceReport {
                session_id,
                base_revision,
                report_hash,
                selection,
            } => self.accept_appearance_report(&session_id, base_revision, &report_hash, selection),
            ProjectCommand::ApplyOpticalConstruction {
                session_id,
                base_revision,
                application,
            } => self.apply_optical_construction(&session_id, base_revision, application, false),
            ProjectCommand::SetOpticalStudy {
                session_id,
                base_revision,
                request,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.optical_comparison = None;
                self.commit_metadata_edit(Edit::SetOpticalStudy { request })
            }
            ProjectCommand::CompareOptical {
                session_id,
                base_revision,
            } => self.compare_optical(&session_id, base_revision),
            ProjectCommand::GetOpticalReport {
                session_id,
                base_revision,
            } => self.get_optical_report(&session_id, base_revision),
            ProjectCommand::AcceptOpticalReport {
                session_id,
                base_revision,
                report_hash,
                selection,
            } => self.accept_optical_report(&session_id, base_revision, &report_hash, selection),
            ProjectCommand::Get { session_id } => {
                if session_id != self.session_id {
                    return Err(project_error(
                        ProjectErrorCode::StaleRevision,
                        "session is stale",
                    ));
                }
                Ok(Reply::Project(ProjectResponse::Status {
                    info: self.project.info(),
                }))
            }
            ProjectCommand::EditProcess {
                session_id,
                base_revision,
                edit,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::Process { edit })
            }
            ProjectCommand::EditAnalysis {
                session_id,
                base_revision,
                edit,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                edit.validate()?;
                if let spiling_contracts::analysis::AnalysisEdit::Put { case } = &edit {
                    if case.layout_id != self.project.snapshot().focused_layout {
                        return Err(project_error(
                            ProjectErrorCode::InvalidProject,
                            "select the analysis case's print layout before editing",
                        ));
                    }
                    for face_id in case.patch_faces() {
                        self.live_surface_target(&FaceRef {
                            session_id: session_id.clone(),
                            scene_revision: self.revision,
                            occurrence_id: case.occurrence_id,
                            definition_id: case.definition_id.clone(),
                            face_id: face_id.clone(),
                        })?;
                    }
                    for load in &case.loads {
                        if matches!(
                            load.footprint,
                            spiling_contracts::analysis::load::ForceFootprint::WholeFace {}
                        ) {
                            continue;
                        }
                        let retained =
                            self.project.snapshot().analysis.cases.iter().any(|record| {
                                record.case.definition_id == case.definition_id
                                    && record.case.source_hash == case.source_hash
                                    && record.case.loads.iter().any(|old| {
                                        old.face_id == load.face_id
                                            && old.footprint == load.footprint
                                    })
                            });
                        if retained {
                            continue;
                        }
                        let prepared = self.prepared_analysis_faces.iter().find(|face| face.project_id == self.project.info().project_id && face.source_hash == case.source_hash && face.reference.session_id == self.session_id && face.reference.scene_revision == self.revision && face.reference.definition_id == case.definition_id && face.reference.occurrence_id == case.occurrence_id && face.reference.face_id == load.face_id)
                            .ok_or_else(|| project_error(ProjectErrorCode::InvalidProject, "prepare the native analysis face before assigning a new contact footprint"))?;
                        prepared.contact(&load.footprint)?;
                    }
                    for fastener in &case.fasteners {
                        let prepared =
                            self.prepared_analysis_fasteners.iter().find(|preparation| {
                                preparation.project_id == self.project.info().project_id
                                    && preparation.source_hash == case.source_hash
                                    && preparation.reference.session_id == self.session_id
                                    && preparation.reference.scene_revision == self.revision
                                    && preparation.reference.definition_id == case.definition_id
                                    && preparation.reference.occurrence_id == case.occurrence_id
                                    && preparation.hole == fastener.hole
                            });
                        let retained =
                            self.project.snapshot().analysis.cases.iter().any(|record| {
                                record.case.definition_id == case.definition_id
                                    && record.case.source_hash == case.source_hash
                                    && record
                                        .case
                                        .fasteners
                                        .iter()
                                        .any(|old| old.hole == fastener.hole)
                            });
                        if prepared.is_none() && !retained {
                            return Err(project_error(
                                ProjectErrorCode::InvalidProject,
                                "select and prepare the complete native mounting hole before attaching a fastener",
                            ));
                        }
                        if let Some(preparation) = prepared {
                            if let spiling_contracts::analysis::fastener::FastenerAttachment::Clamp { washer_diameter_mm, .. } = fastener.attachment
                                && washer_diameter_mm > preparation.washer_limit_mm() {
                                return Err(project_error(ProjectErrorCode::InvalidProject, "washer extends beyond the mounting face; reduce its diameter"));
                            }
                        } else if let spiling_contracts::analysis::fastener::FastenerAttachment::Clamp { washer_diameter_mm, .. } = fastener.attachment {
                            let old_limit = self.project.snapshot().analysis.cases.iter().flat_map(|record| &record.case.fasteners).find(|old| old.hole == fastener.hole).and_then(|old| match old.attachment {spiling_contracts::analysis::fastener::FastenerAttachment::Clamp {washer_diameter_mm, ..} => Some(washer_diameter_mm), _ => None});
                            if old_limit.is_none_or(|limit| washer_diameter_mm > limit) {
                                return Err(project_error(ProjectErrorCode::InvalidProject, "prepare the native hole again before enlarging its washer"));
                            }
                        }
                    }
                }
                self.commit_metadata_edit(Edit::Analysis { edit })
            }
            ProjectCommand::ImportSurfaceImageFinish {
                session_id,
                base_revision,
                reference,
                scope,
                source,
                parameters,
            } => self.import_surface_image(
                &session_id,
                base_revision,
                reference,
                scope,
                source,
                parameters,
            ),
            ProjectCommand::GetSurfaceImage {
                session_id,
                base_revision,
                image_hash,
            } => self.get_surface_image(&session_id, base_revision, &image_hash),
            ProjectCommand::AddSurfaceFinish {
                session_id,
                base_revision,
                face_ref,
                scope,
                finish,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.live_surface_target(&face_ref)?;
                let scope = match scope {
                    SurfaceScopeKind::Definition => SurfaceScope::Definition {
                        definition_id: face_ref.definition_id,
                    },
                    SurfaceScopeKind::Occurrence => SurfaceScope::Occurrence {
                        occurrence_id: face_ref.occurrence_id,
                        expected_definition_id: face_ref.definition_id,
                    },
                };
                self.commit_metadata_edit(Edit::AddSurfaceFinish {
                    scope,
                    face_id: face_ref.face_id,
                    finish,
                })
            }
            ProjectCommand::RemoveSurfaceFinish {
                session_id,
                base_revision,
                layer_id,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::RemoveSurfaceFinish { layer_id })
            }
            ProjectCommand::SetSurfaceFinishEnabled {
                session_id,
                base_revision,
                layer_id,
                enabled,
            } => {
                self.metadata_base(&session_id, base_revision)?;
                self.commit_metadata_edit(Edit::SetSurfaceFinishEnabled { layer_id, enabled })
            }
            ProjectCommand::New {
                session_id,
                base_revision,
                discard_changes,
            } => {
                self.project_base(&session_id, base_revision)?;
                self.replace_allowed(discard_changes)?;
                let revision = project_scene_revision(self.revision)?;
                self.project = crate::resources::observed_project(Project::new());
                self.revision = revision;
                self.synchronize_native_pins();
                Ok(Reply::Project(ProjectResponse::SceneChanged {
                    info: self.project.info(),
                    summary: self.summary(),
                }))
            }
            ProjectCommand::Open {
                display,
                session_id,
                base_revision,
                path,
                read_only,
                recover_previous,
                discard_changes,
            } => {
                self.project_base(&session_id, base_revision)?;
                self.replace_allowed(discard_changes)?;
                path.validate()
                    .map_err(|e| project_error(ProjectErrorCode::InvalidProject, &e.message))?;
                project_scene_revision(self.revision)?;
                let existing = self.project.storage();
                let allowed_reuse = self.definitions.keys().cloned().collect();
                let retained_source_bytes = self.project.retained_source_bytes()?;
                let reuse_sources = self.project.retained_sources();
                let retained_manufacturing_bytes = self.manufacturing_bytes();
                let retained_surface_image_bytes = self.surface_image_bytes()?;
                let retained_appearance_bytes = self.project.retained_appearance_bytes()?;
                let retained_material_bytes = self.project.retained_material_bytes()?;
                let analysis_field_budget = self.project.remaining_analysis_field_bytes()?;
                let budget = worker::MeshBudget {
                    vertices: MAX_DISPLAY_VERTICES
                        - self.definitions.values().map(|d| d.vertices).sum::<u32>(),
                    triangles: MAX_DISPLAY_TRIANGLES
                        - self.definitions.values().map(|d| d.triangles).sum::<u32>(),
                    bytes: MAX_SCENE_MESH_BYTES
                        - self.definitions.values().map(|d| d.bytes).sum::<u32>(),
                };
                let response = self
                    .start(Purpose::Open, 0, move |_, _, _| {
                        Work::Open(worker::OpenRequest {
                            display,
                            path,
                            reuse_sources,
                            read_only,
                            recover_previous,
                            existing,
                            allowed_reuse,
                            budget,
                            retained_source_bytes,
                            retained_manufacturing_bytes,
                            retained_surface_image_bytes,
                            retained_appearance_bytes,
                            retained_material_bytes,
                            analysis_field_budget,
                        })
                    })
                    .map_err(project_geometry_error)?;
                Ok(response)
            }
            ProjectCommand::Save {
                session_id,
                base_revision,
                target,
                copy_only,
            } => {
                self.project_base(&session_id, base_revision)?;
                if self.active.is_some() {
                    return Err(project_error(
                        ProjectErrorCode::Busy,
                        "an engine job is active",
                    ));
                }
                if self.project.info().read_only {
                    return Err(project_error(
                        ProjectErrorCode::ReadOnly,
                        "project is read-only",
                    ));
                }
                if let Some(target) = &target {
                    target
                        .validate()
                        .map_err(|e| project_error(ProjectErrorCode::InvalidProject, &e.message))?;
                } else if copy_only {
                    return Err(project_error(
                        ProjectErrorCode::InvalidProject,
                        "copy-only save requires an explicit target path",
                    ));
                } else if self.project.storage().is_none() {
                    return Err(project_error(
                        ProjectErrorCode::NoSavedPath,
                        "first save requires a new target",
                    ));
                }
                let snapshot = self.project.capture();
                let retained_source_bytes = self.project.retained_source_bytes()?;
                let existing = if copy_only {
                    None
                } else {
                    self.project.storage()
                };
                let fault = self.fault;
                let response = self
                    .start(Purpose::Save, 0, move |job, _, watchdog| Work::Save {
                        snapshot,
                        retained_source_bytes,
                        existing,
                        target,
                        copy_only,
                        fault,
                        commit: watchdog.commit_token(job),
                    })
                    .map_err(project_geometry_error)?;
                Ok(response)
            }
            ProjectCommand::Undo {
                session_id,
                base_revision,
            } => {
                self.project_base(&session_id, base_revision)?;
                let revision = project_scene_revision(self.revision)?;
                let before = self.project.snapshot();
                self.project.undo()?;
                self.synchronize_native_pins();
                if same_geometry(&before, &self.project.snapshot()) {
                    return Ok(Reply::Project(ProjectResponse::Status {
                        info: self.project.info(),
                    }));
                }
                self.revision = revision;
                Ok(Reply::Project(ProjectResponse::SceneChanged {
                    info: self.project.info(),
                    summary: self.summary(),
                }))
            }
            ProjectCommand::Redo {
                session_id,
                base_revision,
            } => {
                self.project_base(&session_id, base_revision)?;
                let revision = project_scene_revision(self.revision)?;
                let before = self.project.snapshot();
                self.project.redo()?;
                self.synchronize_native_pins();
                if same_geometry(&before, &self.project.snapshot()) {
                    return Ok(Reply::Project(ProjectResponse::Status {
                        info: self.project.info(),
                    }));
                }
                self.revision = revision;
                Ok(Reply::Project(ProjectResponse::SceneChanged {
                    info: self.project.info(),
                    summary: self.summary(),
                }))
            }
        }
    }
    fn start(
        &mut self,
        purpose: Purpose,
        reservation: u32,
        work: impl FnOnce(JobId, ArtifactId, &Watchdog) -> Work,
    ) -> Domain<Reply> {
        self.start_with_cancel(purpose, reservation, false, work)
    }
    fn start_with_cancel(
        &mut self,
        purpose: Purpose,
        reservation: u32,
        initially_cancelled: bool,
        work: impl FnOnce(JobId, ArtifactId, &Watchdog) -> Work,
    ) -> Domain<Reply> {
        if reservation > MAX_ENGINE_ARTIFACT_BYTES - self.artifact_bytes() {
            return Err(resource(
                "encoded artifact staging reservation exceeds budget; release unused artifacts",
            ));
        }
        // Byte limits do not bound empty section handle metadata. Keep a lease
        // table that scales with the resident scene: each pinned definition
        // mesh, one superseded lease per definition and the terminal jobs.
        let pinned = self.artifacts.values().filter(|a| a.pinned).count();
        if matches!(purpose, Purpose::Import { .. } | Purpose::Section)
            && self.artifacts.len() >= 2 * pinned + MAX_TERMINAL_JOBS as usize
        {
            return Err(resource(
                "encoded artifact handle cap exceeded; release unused artifacts",
            ));
        }
        let job = JobId::new(allocate(&mut self.next_job, "job ID")?)?;
        let artifact = ArtifactId::new(allocate(&mut self.next_artifact, "artifact ID")?)?;
        let cancel = Arc::new(AtomicBool::new(initially_cancelled));
        let stage = match &purpose {
            Purpose::RunAnalysis { .. } => "solving_assumed_printed_equilibrium",
            Purpose::PrepareAnalysisFace => "preparing_native_load_face",
            Purpose::PrepareAnalysisFastener => "preparing_native_mounting_hole",
            Purpose::GetAnalysisResult => "reading_portable_analysis_fields",
            Purpose::Import { .. } => "importing",
            Purpose::Section => "sectioning",
            Purpose::PrepareLayout => "finding_and_verifying_layout",
            Purpose::PlaceOnBed => "placing_parts_on_bed",
            Purpose::ReloadDefinition => "reloading_cad_definition",
            Purpose::ProposeOrientations => "proposing_orientations",
            Purpose::Open => "opening",
            Purpose::Save => "saving",
            Purpose::StorageMaintenance => "maintaining_storage",
            Purpose::Compile => "compiling_manufacturing",
            Purpose::EvaluateAlternative => "evaluating_manufacturing_alternative",
            Purpose::Preflight => "preflighting_manufacturing",
            Purpose::Verify => "verifying_manufacturing",
            Purpose::ImportSurfaceImage { .. } => "importing_surface_image",
            Purpose::GetSurfaceImage => "preparing_surface_image",
            Purpose::ImportAppearancePalette => "importing_appearance_palette",
            Purpose::CompareAppearance => "comparing_appearance",
            Purpose::GetAppearanceReport => "preparing_appearance_report",
            Purpose::MatchStock => "matching_stock",
            Purpose::CompareOptical => "comparing_optical",
            Purpose::GetOpticalReport => "preparing_optical_report",
            Purpose::ApplyOpticalConstruction => "applying_optical_construction",
        };
        if let Purpose::RunAnalysis { maximum_seconds } = purpose {
            self.watchdog.start_with_limit(
                job,
                cancel.clone(),
                Some(std::time::Duration::from_secs(maximum_seconds.into())),
            );
        } else {
            self.watchdog.start(job, cancel.clone());
        }
        let work = work(job, artifact, &self.watchdog);
        if self
            .worker
            .command
            .try_send(Command::run(job, cancel.clone(), work))
            .is_err()
        {
            crate::diagnostic(
                "error",
                "geometry_worker_disconnect",
                "native worker command slot failed",
            );
            std::process::exit(70);
        }
        self.jobs.insert(
            job,
            EngineJob {
                job_id: job,
                status: JobStatus::Running,
                stage: stage.into(),
                result: None,
                error: None,
            },
        );
        self.active = Some(Active {
            id: job,
            base: self.revision,
            project_base: self.project.info().revision,
            artifact,
            purpose,
            cancel,
            deciding: false,
            promote: false,
            publication: None,
            failure: None,
        });
        Ok(Reply::Accepted(job))
    }
    fn collect_artifact(&mut self, id: ArtifactId) {
        if self
            .artifacts
            .get(&id)
            .is_some_and(|a| !a.pinned && !a.leased)
        {
            self.artifacts.remove(&id);
            self.released.push_back(id);
            while self.released.len() > MAX_TERMINAL_JOBS as usize {
                self.released.pop_front();
            }
        }
    }
    pub fn shutdown(&mut self) -> Result<(), String> {
        if let Some(active) = &self.active {
            self.watchdog.cancel(active.id);
        }
        while self.active.is_some() {
            self.poll()?;
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        self.definitions.clear();
        self.project = crate::resources::observed_project(Project::new());
        self.artifacts.clear();
        self.synchronize_native_pins();
        self.worker.stop()
    }
}
fn project_geometry_error(error: GeometryError) -> ProjectError {
    let code = match error.code {
        GeometryErrorCode::Busy => ProjectErrorCode::Busy,
        GeometryErrorCode::StaleRevision => ProjectErrorCode::StaleRevision,
        GeometryErrorCode::ResourceLimit => ProjectErrorCode::ResourceLimit,
        GeometryErrorCode::Cancelled => ProjectErrorCode::Cancelled,
        GeometryErrorCode::SourceIo | GeometryErrorCode::SourceChanged => ProjectErrorCode::Io,
        _ => ProjectErrorCode::InvalidProject,
    };
    ProjectError::new(code, error.message)
}
fn project_scene_revision(revision: SceneRevision) -> Result<SceneRevision, ProjectError> {
    revision.next().map_err(project_geometry_error)
}
fn project_error(code: ProjectErrorCode, message: &str) -> ProjectError {
    ProjectError::new(code, message)
}
fn is_cancelled(error: &JobError) -> bool {
    match error {
        JobError::Geometry { error } => error.code == GeometryErrorCode::Cancelled,
        JobError::Project { error } => error.code == ProjectErrorCode::Cancelled,
        JobError::Manufacturing { error } => error.code == ManufacturingErrorCode::Cancelled,
    }
}
fn cancelled(purpose: &Purpose) -> JobError {
    match purpose {
        Purpose::Compile | Purpose::EvaluateAlternative | Purpose::Preflight | Purpose::Verify => {
            ManufacturingError::new(
                ManufacturingErrorCode::Cancelled,
                "manufacturing job cancelled before publication",
            )
            .into()
        }
        Purpose::Open
        | Purpose::Save
        | Purpose::StorageMaintenance
        | Purpose::ImportSurfaceImage { .. }
        | Purpose::ImportAppearancePalette
        | Purpose::CompareAppearance
        | Purpose::GetAppearanceReport
        | Purpose::CompareOptical
        | Purpose::MatchStock
        | Purpose::GetOpticalReport
        | Purpose::GetSurfaceImage
        | Purpose::GetAnalysisResult
        | Purpose::PrepareAnalysisFace
        | Purpose::PrepareAnalysisFastener
        | Purpose::ApplyOpticalConstruction => project_error(
            ProjectErrorCode::Cancelled,
            "project job cancelled before publication",
        )
        .into(),
        _ => error(
            GeometryErrorCode::Cancelled,
            "geometry job cancelled before publication",
        )
        .into(),
    }
}
fn allocate(counter: &mut u32, name: &str) -> Domain<u32> {
    *counter = counter
        .checked_add(1)
        .ok_or_else(|| resource(&format!("{name} exhausted")))?;
    Ok(*counter)
}
fn page(count: usize, offset: u32, size: u32) -> Domain<(usize, usize, Option<u32>)> {
    let start = offset as usize;
    if start > count {
        return Err(unknown());
    }
    let end = (start + size as usize).min(count);
    Ok((start, end, (end < count).then_some(end as u32)))
}

fn dominant_load_axis_from_analysis(
    analysis: &spiling_contracts::analysis::AnalysisDocument,
    layout_id: &PrintLayoutId,
    occurrence_id: OccurrenceId,
) -> Option<[f64; 3]> {
    let mut best: Option<([f64; 3], f64)> = None;
    for rec in &analysis.cases {
        if rec.case.layout_id != *layout_id || rec.case.occurrence_id != occurrence_id {
            continue;
        }
        for load in &rec.case.loads {
            let f = load.force_n;
            let mag2 = f[0] * f[0] + f[1] * f[1] + f[2] * f[2];
            if mag2.is_finite() && mag2 > 1e-12 && best.is_none_or(|(_, best_m)| mag2 > best_m) {
                best = Some((f, mag2));
            }
        }
    }
    best.map(|(f, _)| f)
}

fn same_geometry(left: &spiling_core::Snapshot, right: &spiling_core::Snapshot) -> bool {
    left.layout_id == right.layout_id
        && left.occurrences == right.occurrences
        && left.sources.len() == right.sources.len()
        && left
            .sources
            .iter()
            .zip(&right.sources)
            .all(|((left_id, left), (right_id, right))| {
                left_id == right_id && left.record == right.record
            })
}

#[cfg(test)]
mod status_context_tests {
    use super::*;
    #[test]
    fn status_cache_never_admits_a_changed_or_invalid_snapshot() {
        let runtime = Runtime::new(None);
        let mut snapshot = runtime.project.snapshot();
        let hash = runtime.status_context_hash(&snapshot).unwrap();
        assert_eq!(runtime.status_context_hash(&snapshot).unwrap(), hash);
        let changed = Arc::make_mut(&mut snapshot);
        let layout = PrintLayoutId::new();
        changed.focused_layout = layout.clone();
        changed.layouts[0].layout_id = layout;
        let changed_hash = runtime.status_context_hash(&snapshot).unwrap();
        assert_ne!(changed_hash, hash);
        // A new source-less occurrence is corrupt. A successful context cached
        // for the previous immutable snapshot cannot mask it.
        Arc::make_mut(&mut snapshot).occurrences.insert(
            OccurrenceId::new(1).unwrap(),
            OccurrenceRecord {
                occurrence_id: OccurrenceId::new(1).unwrap(),
                definition_id: DefinitionId::from_source_sha256(&[7; 32]),
                pose: RigidPoseMm::IDENTITY,
            },
        );
        assert!(runtime.status_context_hash(&snapshot).is_err());
        assert_eq!(
            runtime
                .status_context_hash(&runtime.project.snapshot())
                .unwrap(),
            hash
        );
    }
}
