// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use super::{JobError, JobId, check_cancel, error, source};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use spiling_contracts::hardware::ProjectHardwareCapture;
use spiling_contracts::{
    display::{EncodedSection, SectionChunkBuilder},
    geometry::*,
    manufacturing::*,
    project::{ProjectError, ProjectErrorCode, StorageMaintenanceAction, StoredDefinition},
    surface::{SurfaceOverlays, SurfaceScope},
};
use spiling_core::{
    ManufacturingAsset, Project, SaveSnapshot, SourceAsset, SurfaceImageAsset,
    storage::{self, SaveReceipt, SaveStage, Storage},
};
use spiling_geometry::source::SourceDefinition as Definition;
use spiling_geometry::{
    GeometryWorkBudget, MAX_PREPARED_SECTION_BYTES, MAX_PREPARED_SECTION_SOURCE_BYTES,
    MeshArtifact, PreparedSectionSource,
};
use spiling_manufacturing::{CapturedInspection, CompileVerification, ManufacturingInspection};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::Duration,
};

pub use spiling_contracts::display::MeshBudget;
struct Resident {
    // Created and retained only inside run(). The compiler borrows cheap shared
    // handles on this same worker; concurrent native queries are not qualified.
    definition: Arc<Definition>,
    record: StoredDefinition,
    vertices: u32,
    triangles: u32,
    mesh_bytes: u32,
    display_requested: bool,
}
#[derive(Default)]
pub struct LiveSnapshot {
    ids: BTreeSet<DefinitionId>,
    epoch: u64,
}
impl LiveSnapshot {
    pub fn reserve(&mut self, id: DefinitionId) {
        if self.ids.insert(id) {
            self.epoch += 1;
        }
    }
    pub fn replace(&mut self, ids: BTreeSet<DefinitionId>) {
        if self.ids != ids {
            self.ids = ids;
            self.epoch += 1;
        }
    }
}
pub type Live = Arc<Mutex<LiveSnapshot>>;

struct ImportReports<'a> {
    progress: &'a dyn Fn(String),
    rejected: &'a mut dyn FnMut(spiling_contracts::display::EncodedMesh),
}
pub struct ImportRequest {
    pub display: SourceDisplayDemand,
    pub options: ModelImportOptions,
    pub source: NativePath,
    pub allowed_reuse: BTreeSet<DefinitionId>,
    pub budget: MeshBudget,
    pub retained_source_bytes: usize,
}

pub struct OpenRequest {
    pub display: SourceDisplayDemand,
    pub path: NativePath,
    pub reuse_sources: Vec<Arc<SourceAsset>>,
    pub read_only: bool,
    pub recover_previous: bool,
    pub existing: Option<Arc<Storage>>,
    pub allowed_reuse: BTreeSet<DefinitionId>,
    pub retained_source_bytes: usize,
    pub retained_manufacturing_bytes: u64,
    pub budget: MeshBudget,
    pub retained_surface_image_bytes: usize,
    pub retained_appearance_bytes: usize,
    pub retained_material_bytes: usize,
    pub analysis_field_budget: usize,
}
struct Opened {
    project: Project,
    imports: Vec<Imported>,
    residents: BTreeMap<DefinitionId, Resident>,
    receipts: Vec<CompileVerification>,
}
#[derive(Clone)]
pub struct CompileRequest {
    pub project_id: spiling_contracts::project::ProjectId,
    pub revision: spiling_contracts::project::ProjectRevision,
    pub definition_ids: BTreeSet<DefinitionId>,
    pub stored_definitions: Vec<StoredDefinition>,
    pub occurrences: Vec<OccurrenceRecord>,
    pub intent: Arc<ManufacturingIntent>,
    pub surface_overlays: Arc<SurfaceOverlays>,
    pub process_document: Arc<spiling_contracts::process::ProcessDocument>,
    pub byte_budget: u32,
    pub surface_images: BTreeMap<SourceHash, Arc<spiling_surface_fields::HeightImage>>,
}
#[expect(
    clippy::large_enum_variant,
    reason = "One bounded worker slot retains the captured save snapshot inline without per-job boxing"
)]
pub enum Work {
    PrepareAnalysisFastener(super::analysis::FaceRequest),
    PrepareAnalysisFace(super::analysis::FaceRequest),
    RunAnalysis(spiling_analysis::run::RunCapture),
    GetAnalysisResult(Arc<spiling_core::AnalysisResultAsset>),
    StorageMaintenance {
        storage: Arc<Storage>,
        action: StorageMaintenanceAction,
        target: Option<NativePath>,
        commit: crate::session::CommitToken,
    },
    ApplyOpticalConstruction {
        snapshot: Arc<spiling_core::Snapshot>,
        base: spiling_contracts::project::ProjectRevision,
        application: spiling_contracts::manufacturing::ApplyOpticalConstruction,
    },
    Import(ImportRequest),
    ImportSurfaceImage {
        source: NativePath,
        canonical_budget: usize,
    },
    ImportAppearancePalette {
        source: NativePath,
        retained_budget: usize,
    },
    CompareAppearance {
        asset: Arc<spiling_core::PaletteAsset>,
        target: spiling_contracts::appearance::AppearanceTarget,
        limits: spiling_contracts::appearance::SearchLimits,
    },
    GetAppearanceReport {
        report: Arc<spiling_contracts::appearance::AppearanceReport>,
    },
    MatchStock {
        materials: Option<Arc<spiling_core::materials::MaterialAsset>>,
        library: Option<PathBuf>,
        query: spiling_contracts::stock::StockQuery,
    },
    CompareOptical {
        asset: Arc<spiling_core::PaletteAsset>,
        request: Arc<spiling_contracts::optical::OpticalRequest>,
    },
    GetOpticalReport {
        report: Arc<spiling_contracts::optical::OpticalReport>,
    },
    GetSurfaceImage {
        asset: Arc<SurfaceImageAsset>,
    },
    Open(OpenRequest),
    Save {
        snapshot: SaveSnapshot,
        retained_source_bytes: usize,
        existing: Option<Arc<Storage>>,
        target: Option<NativePath>,
        copy_only: bool,
        commit: crate::session::CommitToken,
        fault: Option<crate::ProjectFault>,
    },
    Compile(CompileRequest),
    EvaluateAlternative {
        interior_opportunity: Option<InteriorPolicyOpportunity>,
        request: CompileRequest,
        context_hash: SourceHash,
        changed_inputs: Vec<ManufacturingInputChange>,
        changed_inputs_complete: bool,
    },
    Preflight(CompileRequest),
    Verify {
        asset: Arc<ManufacturingAsset>,
        output: VerificationOutput,
    },
    Section {
        session: SessionId,
        artifact: ArtifactId,
        revision: SceneRevision,
        plane: PlaneMm,
        occurrences: Vec<OccurrenceRecord>,
    },
    PlaceOnBed {
        requests: Vec<super::bed_pose::Request>,
        retained_source_bytes: usize,
        printer: Box<PrinterSpecification>,
        hardware: Option<Arc<ProjectHardwareCapture>>,
        layer_height_mm: f64,
        center_xy: bool,
        auto_orient: bool,
        orientation_goal: Option<OrientationGoal>,
        load_axis_local: Option<[f64; 3]>,
        lay_flat_face: Option<FaceId>,
    },
    ProposeOrientations {
        occurrence_id: OccurrenceId,
        definition_id: DefinitionId,
        current_pose: RigidPoseMm,
        retained_source_bytes: usize,
        printer: Box<PrinterSpecification>,
        layer_height_mm: f64,
        load_axis_local: Option<[f64; 3]>,
    },
    ReloadDefinition {
        old_definition_id: DefinitionId,
        import: ImportRequest,
        preview_only: bool,
        confirm_ambiguous: bool,
    },
    PrepareLayout(super::layout::Request),
}
/// The single bounded control slot keeps owned work inline, without per-job boxing.
/// Private fields and constructors enforce that only Run carries work.
pub struct Command {
    kind: CommandKind,
    work: Option<Work>,
}
enum CommandKind {
    Run { job: JobId, cancel: Arc<AtomicBool> },
    Decide { job: JobId, promote: bool },
    Stop,
}
impl Command {
    pub fn run(job: JobId, cancel: Arc<AtomicBool>, work: Work) -> Self {
        Self {
            kind: CommandKind::Run { job, cancel },
            work: Some(work),
        }
    }
    pub fn decide(job: JobId, promote: bool) -> Self {
        Self {
            kind: CommandKind::Decide { job, promote },
            work: None,
        }
    }
    pub fn stop() -> Self {
        Self {
            kind: CommandKind::Stop,
            work: None,
        }
    }
}
pub enum ImportedDisplay {
    NotRequested,
    Reused,
    Mesh(MeshArtifact),
    Unavailable(GeometryError),
}
pub struct Imported {
    pub definition_id: DefinitionId,
    pub provenance: SourceProvenance,
    pub source: Arc<SourceAsset>,
    pub bounds: AabbMm,
    pub faces: Vec<FaceInfo>,
    pub display: ImportedDisplay,
}
#[expect(
    clippy::large_enum_variant,
    reason = "The single native worker returns bounded products without extra heap indirection"
)]
pub enum Product {
    AnalysisFastenerPrepared(spiling_contracts::analysis::fastener::AnalysisFastenerPreparation),
    AnalysisFacePrepared(spiling_contracts::analysis::load::AnalysisFacePreparation),
    AnalysisCompleted(Arc<spiling_analysis::run::RunProduct>),
    StorageMaintained(super::storage::MaintenanceProduct),
    OpticalConstruction(spiling_core::OpticalConstructionCandidate),
    /// Every placed solid of one source, each with its source placements.
    Import(Vec<(Imported, Vec<RigidPoseMm>)>),
    Open {
        project: Project,
        imports: Vec<Imported>,
    },
    Saved {
        receipt: SaveReceipt,
        copy_only: bool,
    },
    SurfaceImage(Arc<SurfaceImageAsset>),
    AppearancePalette(Arc<spiling_core::PaletteAsset>),
    AppearanceReport(Arc<super::appearance::ReportPublication>),
    OpticalReport(Arc<super::optical::OpticalReportPublication>),
    StockReport(Arc<super::stock::StockPublication>),
    Section(EncodedSection),
    Compiled(Arc<ManufacturingAsset>),
    AlternativeEvaluated {
        evaluation: ManufacturingAlternativeEvaluation,
        asset: Arc<ManufacturingAsset>,
        replay: spiling_manufacturing::EncodedReplayDisplay,
    },
    Preflight(PreflightReport),
    BedPlaced {
        moves: Vec<LayoutPlacement>,
        placement: BedGroupPlacement,
    },
    Reloaded {
        imported: Option<Imported>,
        diff: CadRevisionDiff,
        preview_only: bool,
        confirm_ambiguous: bool,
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
pub enum Transition {
    Staged,
    Acknowledged { promoted: bool },
}
/// One bounded result slot keeps its optional staged payload inline, without a
/// per-job box. ACKs carry no product; the dispatcher checks that invariant.
pub struct Event {
    pub job: JobId,
    pub transition: Transition,
    pub staged: Option<Result<Product, JobError>>,
}
pub struct Worker {
    pub command: SyncSender<Command>,
    pub result: Receiver<Event>,
    pub live: Live,
    pub progress: Arc<Mutex<Option<(JobId, String)>>>,
    pub rejected_import: Arc<Mutex<Option<(JobId, spiling_contracts::display::EncodedMesh)>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Worker {
    pub fn new() -> Self {
        let (command, commands) = mpsc::sync_channel(1);
        let (results, result) = mpsc::sync_channel(1);
        let live = Arc::new(Mutex::new(LiveSnapshot::default()));
        let snapshot = live.clone();
        let progress = Arc::new(Mutex::new(None));
        let worker_progress = progress.clone();
        let rejected_import = Arc::new(Mutex::new(None));
        let worker_rejection = rejected_import.clone();
        let thread = std::thread::spawn(move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(
                    commands,
                    results,
                    snapshot,
                    worker_progress,
                    worker_rejection,
                )
            }))
            .is_err()
            {
                crate::diagnostic(
                    "error",
                    "geometry_worker_panic",
                    "native worker panicked; session interrupted",
                );
                std::process::exit(70);
            }
        });
        Self {
            command,
            result,
            live,
            progress,
            rejected_import,
            thread: Some(thread),
        }
    }
    pub fn stop(&mut self) -> Result<(), String> {
        self.command
            .send(Command::stop())
            .map_err(|_| "native worker disconnected".to_owned())?;
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| "native worker panicked".to_owned())?;
        }
        Ok(())
    }
}
fn reclaim(definitions: &mut BTreeMap<DefinitionId, Resident>, live: &Live, epoch: &mut u64) {
    let ids = {
        let snapshot = live.lock();
        if snapshot.epoch == *epoch {
            return;
        }
        *epoch = snapshot.epoch;
        snapshot.ids.clone()
    };
    // Destruction of kernel graphs can be expensive. Never hold the dispatcher's
    // snapshot mutex during it; unchanged snapshots allocate/copy nothing.
    definitions.retain(|id, _| ids.contains(id));
}
fn run(
    commands: Receiver<Command>,
    results: SyncSender<Event>,
    live: Live,
    progress: Arc<Mutex<Option<(JobId, String)>>>,
    rejected_import: Arc<Mutex<Option<(JobId, spiling_contracts::display::EncodedMesh)>>>,
) {
    let mut definitions = BTreeMap::<DefinitionId, Resident>::new();
    let mut analysis_operator: Option<spiling_analysis::run::CachedOperator> = None;
    let mut verified_receipts: Vec<CompileVerification> = Vec::new();
    let mut epoch = 0;
    loop {
        reclaim(&mut definitions, &live, &mut epoch);
        if analysis_operator
            .as_ref()
            .is_some_and(|operator| !definitions.contains_key(operator.definition_id()))
        {
            analysis_operator = None;
        }
        let command = match commands.recv_timeout(Duration::from_millis(25)) {
            Ok(c) => c,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        let Command {
            kind: CommandKind::Run { job, cancel },
            work: Some(work),
        } = command
        else {
            if matches!(command.kind, CommandKind::Stop) {
                return;
            }
            panic!("unexpected native promotion command");
        };
        // The snapshot may have changed while the command slot was idle.
        reclaim(&mut definitions, &live, &mut epoch);
        let mut pending = BTreeMap::new();
        let mut pending_records = BTreeMap::new();
        let report = |stage: String| *progress.lock() = Some((job, stage));
        let mut display_work = GeometryWorkBudget::query();
        let phase = match &work {
            Work::Import(_) => "import",
            Work::Open(_) => "open",
            Work::Save { .. } => "save",
            Work::Compile(_) => "compile",
            Work::Verify { .. } => "verify_or_export",
            Work::PlaceOnBed { .. } => "place_on_bed",
            Work::ReloadDefinition { .. } => "reload_definition",
            Work::ProposeOrientations { .. } => "propose_orientations",
            _ => "other",
        };
        let started = std::env::var_os("SPILING_TRACE_SLICE_PHASES")
            .is_some()
            .then(std::time::Instant::now);
        let result = match work {
            Work::PrepareAnalysisFastener(request) => definitions
                .get(&request.reference.definition_id)
                .ok_or_else(|| JobError::from(super::unknown()))
                .and_then(|resident| {
                    super::analysis::prepare_fastener(
                        resident.definition.native()?,
                        request,
                        &cancel,
                    )
                })
                .map(Product::AnalysisFastenerPrepared),
            Work::PrepareAnalysisFace(request) => definitions
                .get(&request.reference.definition_id)
                .ok_or_else(|| JobError::from(super::unknown()))
                .and_then(|resident| {
                    super::analysis::prepare_face(resident.definition.native()?, request, &cancel)
                })
                .map(Product::AnalysisFacePrepared),
            Work::GetAnalysisResult(asset) => Ok(Product::AnalysisCompleted(Arc::new(
                spiling_analysis::run::RunProduct {
                    summary: asset.summary.clone(),
                    bytes: (*asset.bytes).clone(),
                },
            ))),
            Work::RunAnalysis(capture) => definitions
                .get(&capture.case.case.definition_id)
                .ok_or_else(|| {
                    super::project_error(
                        ProjectErrorCode::MissingAsset,
                        "analysis native definition absent",
                    )
                    .into()
                })
                .and_then(|resident| {
                    spiling_analysis::run::execute(
                        resident.definition.native()?,
                        &capture,
                        &mut analysis_operator,
                        &cancel,
                    )
                    .map(|product| Product::AnalysisCompleted(Arc::new(product)))
                    .map_err(|message| super::analysis::mechanical_error(message, &cancel).into())
                }),
            Work::StorageMaintenance {
                storage,
                action,
                target,
                commit,
            } => super::storage::maintain(storage, action, target, commit, &cancel)
                .map(Product::StorageMaintained),
            Work::ApplyOpticalConstruction {
                snapshot,
                base,
                application,
            } => spiling_core::prepare_optical_construction(snapshot, base, application, &|| {
                cancel.load(Ordering::Acquire)
            })
            .map(Product::OpticalConstruction)
            .map_err(JobError::from),
            Work::ImportAppearancePalette {
                source,
                retained_budget,
            } => super::appearance::import_palette(source, retained_budget, &cancel)
                .map(Product::AppearancePalette)
                .map_err(JobError::from),
            Work::CompareAppearance {
                asset,
                target,
                limits,
            } => super::appearance::compare_palette(asset, target, limits, &cancel)
                .map(Product::AppearanceReport)
                .map_err(JobError::from),
            Work::GetAppearanceReport { report } => check_cancel(&cancel)
                .map_err(super::project_geometry_error)
                .and_then(|()| super::appearance::ReportPublication::new(report))
                .map(Arc::new)
                .map(Product::AppearanceReport)
                .map_err(JobError::from),
            Work::MatchStock {
                materials,
                library,
                query,
            } => super::stock::compare(materials, library, query, &cancel)
                .map(Arc::new)
                .map(Product::StockReport)
                .map_err(JobError::from),
            Work::CompareOptical { asset, request } => {
                super::optical::compare_palette(asset, request, &cancel)
                    .map(Product::OpticalReport)
                    .map_err(JobError::from)
            }
            Work::GetOpticalReport { report } => check_cancel(&cancel)
                .map_err(super::project_geometry_error)
                .and_then(|()| super::optical::OpticalReportPublication::new(report))
                .map(Arc::new)
                .map(Product::OpticalReport)
                .map_err(JobError::from),
            Work::ImportSurfaceImage {
                source,
                canonical_budget,
            } => import_surface_image(source, canonical_budget, &cancel).map(Product::SurfaceImage),
            Work::GetSurfaceImage { asset } => check_cancel(&cancel)
                .map_err(super::project_geometry_error)
                .and_then(|()| {
                    asset
                        .record()
                        .validate_content(asset.bytes().as_slice())
                        .map(|_| ())
                })
                .and_then(|()| check_cancel(&cancel).map_err(super::project_geometry_error))
                .map(|()| Product::SurfaceImage(asset))
                .map_err(JobError::from),
            Work::Import(request) => {
                rejected_import.lock().take();
                import(
                    request,
                    &definitions,
                    &cancel,
                    &mut display_work,
                    &report,
                    &mut |mesh| {
                        *rejected_import.lock() = Some((job, mesh));
                    },
                )
                .map(|(parts, residents)| {
                    for resident in residents {
                        pending.insert(resident.definition.id().clone(), resident);
                    }
                    Product::Import(parts)
                })
            }
            Work::Open(request) => {
                verified_receipts.clear();
                open(request, &definitions, &cancel, &mut display_work, &report).map(
                    |Opened {
                         project,
                         imports,
                         residents,
                         receipts,
                     }| {
                        for imported in &imports {
                            if matches!(imported.display, ImportedDisplay::Reused) {
                                pending_records.insert(
                                    imported.definition_id.clone(),
                                    imported.source.record.clone(),
                                );
                            }
                        }
                        pending = residents;
                        verified_receipts = receipts;
                        Product::Open { project, imports }
                    },
                )
            }
            Work::Save {
                snapshot,
                retained_source_bytes,
                existing,
                target,
                copy_only,
                commit,
                fault,
            } => source_retention(retained_source_bytes, &definitions)
                .map_err(JobError::from)
                .and_then(|retained| {
                    save(snapshot, existing, target, commit, fault, retained, &cancel)
                })
                .map(|receipt| Product::Saved { receipt, copy_only }),
            Work::Compile(request) => {
                compile(&request, &definitions, false, &cancel).map(|compiled| {
                    verified_receipts.clear();
                    verified_receipts.push(compiled.receipt);
                    Product::Compiled(compiled.asset)
                })
            }
            Work::EvaluateAlternative {
                interior_opportunity,
                request,
                context_hash,
                changed_inputs,
                changed_inputs_complete,
            } => {
                let project_id = request.project_id.clone();
                let captured_revision = request.revision;
                let intent = request.intent.clone();
                compile(&request, &definitions, true, &cancel).and_then(|compiled| {
                    let asset = compiled.asset;
                    let CapturedInspection {
                        inspection,
                        interior_selection,
                    } = compiled.inspection.ok_or_else(|| {
                        ManufacturingError::new(
                            ManufacturingErrorCode::CorruptArtifact,
                            "candidate compile omitted its inspection",
                        )
                    })?;
                    let inspection = assess_inspection(inspection, &request.occurrences, &cancel)?;
                    let replay = inspection.replay.ok_or_else(|| {
                        ManufacturingError::new(
                            ManufacturingErrorCode::CorruptArtifact,
                            "candidate inspection omitted actual replay",
                        )
                    })?;
                    let interior_policy = interior_opportunity
                        .map(|opportunity| {
                            let selection = interior_selection.as_deref().ok_or_else(|| {
                                ManufacturingError::new(
                                    ManufacturingErrorCode::VerificationFailed,
                                    "policy evaluation omitted construction assessment",
                                )
                            })?;
                            InteriorPolicyAssessment::from_selection(opportunity, selection)
                                .map(Arc::new)
                        })
                        .transpose()?;
                    let evaluation = ManufacturingAlternativeEvaluation {
                        interior_policy,
                        project_id,
                        captured_revision,
                        context_hash,
                        intent,
                        changed_inputs,
                        changed_inputs_complete,
                        record: asset.record.clone(),
                        report: inspection.report,
                        provenance: inspection.provenance,
                        resource: spiling_contracts::ArtifactView {
                            name: format!("artifacts/{}", asset.record.hash.as_str()),
                            size_bytes: asset.record.byte_count.to_string(),
                            sha256: asset.record.hash.as_str().into(),
                            media_type: "application/x-spiling-manufacturing-bundle".into(),
                        },
                        replay_display: ReplayDisplayDescriptor {
                            info: replay.info.clone(),
                            pages: replay.pages.clone(),
                            resource: {
                                let hash = SourceHash::from_digest(replay.bytes.digest());
                                spiling_contracts::ArtifactView {
                                    name: format!("artifacts/{}", hash.as_str()),
                                    sha256: hash.as_str().into(),
                                    size_bytes: replay.bytes.len().to_string(),
                                    media_type: REPLAY_MEDIA_TYPE.into(),
                                }
                            },
                        },
                    };
                    // Checked wire conversion before publication. A receipt
                    // larger than one control frame is published as the
                    // operation's staged native-result artifact.
                    spiling_contracts::rpc::ManufacturingAlternativeEvaluation::try_from(
                        evaluation.clone(),
                    )
                    .map_err(|message| {
                        ManufacturingError::new(ManufacturingErrorCode::CorruptArtifact, message)
                    })?;
                    verified_receipts.push(compiled.receipt);
                    Ok(Product::AlternativeEvaluated {
                        evaluation,
                        asset,
                        replay,
                    })
                })
            }
            Work::Preflight(request) => {
                preflight(request, &definitions, &cancel).map(Product::Preflight)
            }
            Work::PrepareLayout(request) => {
                let natives = definitions
                    .iter()
                    .map(|(id, r)| (id.clone(), r.definition.clone()))
                    .collect();
                super::layout::prepare(request, &natives, &cancel, &report)
                    .map(Product::LayoutPrepared)
            }
            Work::PlaceOnBed {
                requests,
                retained_source_bytes,
                printer,
                hardware,
                layer_height_mm,
                center_xy,
                auto_orient,
                orientation_goal,
                load_axis_local,
                lay_flat_face,
            } => (|| {
                let additional = crate::resources::source_growth(source_retention(
                    retained_source_bytes,
                    &definitions,
                )?)?;
                let mut members = Vec::with_capacity(requests.len());
                for mut request in requests {
                    let resident = definitions.get(&request.definition_id).ok_or_else(|| {
                        error(
                            GeometryErrorCode::StaleRevision,
                            "native contact definition was reclaimed",
                        )
                    })?;
                    let occurrence_id = request.occurrence_id;
                    let mut rotated = false;
                    if let Some(face_id) = lay_flat_face.as_ref() {
                        let oriented = super::auto_orient::lay_flat_pose(
                            &resident.definition,
                            request.pose,
                            face_id,
                        )?;
                        rotated = oriented.rotation_xyzw != request.pose.rotation_xyzw;
                        request.pose = oriented;
                    } else if auto_orient {
                        let oriented = super::auto_orient::choose_pose(
                            &resident.definition,
                            request.pose,
                            &printer,
                            layer_height_mm,
                            orientation_goal,
                            load_axis_local,
                            additional,
                            &cancel,
                        )?;
                        rotated = oriented.rotation_xyzw != request.pose.rotation_xyzw;
                        request.pose = oriented;
                    }
                    let preparation = super::bed_pose::prepare_with_budget(
                        &resident.definition,
                        request,
                        additional,
                        &cancel,
                    )?;
                    members.push(super::bed_group::Member {
                        occurrence_id,
                        pose: preparation.original_pose,
                        lower_mm: preparation.minimum_lower_mm,
                        upper_mm: preparation.maximum_upper_mm,
                        drop_mm: preparation.pose.translation_mm[2]
                            - preparation.original_pose.translation_mm[2],
                        rotated,
                    });
                }
                let decision =
                    super::bed_group::decide(&members, &printer, hardware.as_deref(), center_xy)?;
                Ok(Product::BedPlaced {
                    moves: decision.moves,
                    placement: decision.placement,
                })
            })()
            .map_err(|error: GeometryError| JobError::from(error)),
            Work::ProposeOrientations {
                occurrence_id,
                definition_id,
                current_pose,
                retained_source_bytes,
                printer,
                layer_height_mm,
                load_axis_local,
            } => (|| {
                let additional = crate::resources::source_growth(source_retention(
                    retained_source_bytes,
                    &definitions,
                )?)?;
                let resident = definitions.get(&definition_id).ok_or_else(|| {
                    error(
                        GeometryErrorCode::StaleRevision,
                        "native orientation definition was reclaimed",
                    )
                })?;
                let proposals = super::auto_orient::propose_orientations(
                    &resident.definition,
                    current_pose,
                    &printer,
                    layer_height_mm,
                    load_axis_local,
                    additional,
                    &cancel,
                )?;
                Ok(Product::OrientationsProposed {
                    occurrence_id,
                    proposals,
                })
            })()
            .map_err(|error: GeometryError| JobError::from(error)),
            Work::ReloadDefinition {
                old_definition_id,
                import: import_request,
                preview_only,
                confirm_ambiguous,
            } => (|| {
                let old_resident = definitions.get(&old_definition_id).ok_or_else(|| {
                    JobError::from(error(
                        GeometryErrorCode::StaleRevision,
                        "definition to reload is not resident",
                    ))
                })?;
                let (mut parts, residents) = import(
                    import_request,
                    &definitions,
                    &cancel,
                    &mut display_work,
                    &report,
                    &mut |mesh| {
                        *rejected_import.lock() = Some((job, mesh));
                    },
                )?;
                if parts.len() != 1 {
                    return Err(JobError::from(error(
                        GeometryErrorCode::InvalidGeometry,
                        format!(
                            "CAD revision reload requires a single-part source file (found {} parts)",
                            parts.len()
                        ),
                    )));
                }
                let (imported, _) = parts.remove(0);
                let new_def = residents
                    .iter()
                    .find(|r| *r.definition.id() == imported.definition_id)
                    .or_else(|| definitions.get(&imported.definition_id))
                    .ok_or_else(|| {
                        JobError::from(error(
                            GeometryErrorCode::KernelFailure,
                            "reloaded source definition was not materialized",
                        ))
                    })?;
                let diff = spiling_geometry::correspondence::match_faces(
                    old_definition_id,
                    imported.definition_id.clone(),
                    old_resident.definition.faces(),
                    new_def.definition.faces(),
                );
                if !preview_only {
                    for resident in residents {
                        pending.insert(resident.definition.id().clone(), resident);
                    }
                }
                Ok(Product::Reloaded {
                    imported: (!preview_only).then_some(imported),
                    diff,
                    preview_only,
                    confirm_ambiguous,
                })
            })(),
            Work::Verify { asset, output } => {
                inspect_asset(&asset, output, &verified_receipts, &cancel).and_then(|inspection| {
                    let package = if output.delivery_package()
                        && spiling_manufacturing::delivery::package_format_for_workflow(
                            &inspection.provenance.workflow,
                        )
                        .is_some()
                    {
                        package_asset(&asset, &inspection.report, &definitions, &cancel)?
                    } else {
                        None
                    };
                    Ok(Product::Verified {
                        record: asset.record.clone(),
                        inspection,
                        package,
                    })
                })
            }
            Work::Section {
                session,
                artifact,
                revision,
                plane,
                occurrences,
            } => section(
                session,
                artifact,
                revision,
                plane,
                occurrences,
                &definitions,
                &cancel,
            )
            .map(Product::Section)
            .map_err(JobError::from),
        };
        if let Some(started) = started {
            eprintln!(
                "{}",
                serde_json::json!({
                    "event": "slice_phase", "scope": "engine.worker",
                    "phase": phase, "seconds": started.elapsed().as_secs_f64(),
                })
            );
        }
        let succeeded = result.is_ok();
        if results
            .send(Event {
                job,
                transition: Transition::Staged,
                staged: Some(result),
            })
            .is_err()
        {
            return;
        }
        let promote = match commands.recv() {
            Ok(Command {
                kind:
                    CommandKind::Decide {
                        job: decision_job,
                        promote,
                    },
                work: None,
            }) if decision_job == job => promote,
            Err(_)
            | Ok(Command {
                kind: CommandKind::Stop,
                work: None,
            }) => return,
            _ => panic!("native promotion correlation failure"),
        };
        if promote && !succeeded {
            panic!("cannot promote a failed native stage");
        }
        if promote {
            definitions.append(&mut pending);
            for (id, record) in pending_records {
                definitions
                    .get_mut(&id)
                    .expect("reused native definition")
                    .record = record;
            }
        }
        drop(pending);
        // The dispatcher reserves the native live pin before its commit decision.
        // Only the ACK publishes public scene metadata; no kernel object crosses it.
        if results
            .send(Event {
                job,
                transition: Transition::Acknowledged { promoted: promote },
                staged: None,
            })
            .is_err()
        {
            return;
        }
    }
}
/// Remaining capacity counts every old/history resident until the promotion ACK,
/// including an old copy of an ID that cannot use the dispatcher's cache.
struct Capacity {
    display_demand: SourceDisplayDemand,
    definitions: u32,
    source_bytes: usize,
    /// Count live allocations, not hashes: a recapture of identical bytes is
    /// another allocation, but several bodies of one capture share its Arc.
    charged_sources: BTreeSet<*const Vec<u8>>,
    faces: u32,
    mesh: MeshBudget,
}
impl Capacity {
    fn new(
        definitions: &BTreeMap<DefinitionId, Resident>,
        budget: MeshBudget,
        source_bytes: usize,
        display_demand: SourceDisplayDemand,
    ) -> Self {
        Self {
            display_demand,
            definitions: MAX_DEFINITIONS - definitions.len() as u32,
            source_bytes,
            charged_sources: BTreeSet::new(),
            faces: MAX_NATIVE_FACES
                - definitions
                    .values()
                    .map(|r| r.definition.faces().len() as u32)
                    .sum::<u32>(),
            mesh: MeshBudget {
                vertices: budget.vertices.min(
                    MAX_DISPLAY_VERTICES - definitions.values().map(|r| r.vertices).sum::<u32>(),
                ),
                triangles: budget.triangles.min(
                    MAX_DISPLAY_TRIANGLES - definitions.values().map(|r| r.triangles).sum::<u32>(),
                ),
                bytes: budget.bytes.min(
                    MAX_SCENE_MESH_BYTES - definitions.values().map(|r| r.mesh_bytes).sum::<u32>(),
                ),
            },
        }
    }
    fn charge_source(&mut self, bytes: &Arc<Vec<u8>>) -> Result<(), GeometryError> {
        let pointer = Arc::as_ptr(bytes);
        if !self.charged_sources.contains(&pointer) {
            let remaining = self
                .source_bytes
                .checked_sub(bytes.capacity())
                .ok_or_else(|| {
                    error(
                        GeometryErrorCode::ResourceLimit,
                        "captured source exceeds current memory admission",
                    )
                })?;
            self.charged_sources.insert(pointer);
            self.source_bytes = remaining;
        }
        Ok(())
    }
    fn admit(
        &mut self,
        source: &spiling_geometry::PreparedStepSource<'_>,
        solid: Option<&SourceSolidId>,
        cancel: &AtomicBool,
        session: Option<&mut spiling_geometry::StepImportSession<'_, '_>>,
        retain_for_next: bool,
    ) -> Result<Definition, GeometryError> {
        check_cancel(cancel)?;
        if self.definitions == 0 {
            return Err(error(
                GeometryErrorCode::ResourceLimit,
                "resident/staged native definition cap exceeded",
            ));
        }
        let query_bytes = self
            .source_bytes
            .checked_sub(source.retained_bytes())
            .ok_or_else(|| {
                error(
                    GeometryErrorCode::ResourceLimit,
                    "prepared STEP source exceeds coexisting admission",
                )
            })?;
        let definition = match session {
            Some(session) => session.read_solid_with_reuse(
                solid,
                cancel,
                self.faces,
                query_bytes,
                retain_for_next,
            ),
            None => source.read_solid(solid, cancel, self.faces, query_bytes),
        }?;
        self.retain_definition(definition.into(), cancel)
    }
    fn retain_definition(
        &mut self,
        definition: Definition,
        cancel: &AtomicBool,
    ) -> Result<Definition, GeometryError> {
        if self.definitions == 0 {
            return Err(error(
                GeometryErrorCode::ResourceLimit,
                "resident/staged source definition cap exceeded",
            ));
        }
        let query_proof_bytes = definition.retained_query_proof_bytes();
        let remaining_bytes = self
            .source_bytes
            .checked_sub(query_proof_bytes)
            .ok_or_else(|| {
                error(
                    GeometryErrorCode::ResourceLimit,
                    "native query proof exceeds current memory admission",
                )
            })?;
        let faces = definition.faces().len() as u32;
        if faces > self.faces {
            return Err(error(
                GeometryErrorCode::ResourceLimit,
                "live/staged native face budget exceeded",
            ));
        }
        self.definitions -= 1;
        self.source_bytes = remaining_bytes;
        self.faces -= faces;
        check_cancel(cancel)?;
        Ok(definition)
    }
    fn tessellate(
        &mut self,
        definition: &Definition,
        cancel: &AtomicBool,
        work: &mut GeometryWorkBudget,
        progress: &dyn Fn(String),
    ) -> Result<MeshArtifact, GeometryError> {
        // Select the finest tolerant preview that fits the remaining unique
        // scene capacity. A coarser level is the same source-mapped display
        // at a larger recorded allowance, never a dropped face or part; only
        // when the coarsest level does not fit is the part display-unavailable.
        let mut refusal = None;
        for profile in DisplayProfile::TOLERANT_LADDER {
            match self.tessellate_profile(definition, profile, cancel, work, progress) {
                Ok(mesh) => return Ok(mesh),
                Err(failure)
                    if matches!(
                        failure.code,
                        GeometryErrorCode::ResourceLimit | GeometryErrorCode::ShapeErrorExceeded
                    ) =>
                {
                    check_cancel(cancel)?;
                    refusal = Some(failure);
                }
                Err(failure) => return Err(failure),
            }
        }
        let failure = refusal.expect("the tolerant ladder is nonempty");
        Err(error(
            GeometryErrorCode::ResourceLimit,
            format!(
                "no display level up to the coarsest ({} mm) fits the remaining scene display capacity: {}",
                DisplayProfile::MeshTolerantMm1V1.surface_tolerance_mm(),
                failure.message
            ),
        ))
    }
    fn tessellate_profile(
        &mut self,
        definition: &Definition,
        profile: DisplayProfile,
        cancel: &AtomicBool,
        work: &mut GeometryWorkBudget,
        progress: &dyn Fn(String),
    ) -> Result<MeshArtifact, GeometryError> {
        let mesh = definition.display(profile, cancel, self.mesh, work, &mut |update| {
            use spiling_geometry::DisplayStage;
            let stage = match update.stage {
                DisplayStage::PreparingEdges => "preparing_edges",
                DisplayStage::TessellatingFace => "tessellating",
                DisplayStage::AuditingFace => "auditing",
                DisplayStage::FaceComplete => "face_complete",
                DisplayStage::Complete => "complete",
            };
            progress(format!(
                "display_{stage}_faces_{}_of_{}_attempt_{}",
                update.completed_faces, update.total_faces, update.attempt,
            ));
        })?;
        if mesh.vertex_count > self.mesh.vertices
            || mesh.triangle_count > self.mesh.triangles
            || mesh.total_bytes > self.mesh.bytes
        {
            return Err(error(
                GeometryErrorCode::ResourceLimit,
                "live/staged unique mesh budget exceeded",
            ));
        }
        self.mesh.vertices -= mesh.vertex_count;
        self.mesh.triangles -= mesh.triangle_count;
        self.mesh.bytes -= mesh.total_bytes;
        Ok(mesh)
    }
    fn display(
        &mut self,
        definition: &Definition,
        cancel: &AtomicBool,
        work: &mut GeometryWorkBudget,
        progress: &dyn Fn(String),
    ) -> Result<ImportedDisplay, GeometryError> {
        if self.display_demand == SourceDisplayDemand::None {
            check_cancel(cancel)?;
            return Ok(ImportedDisplay::NotRequested);
        }
        match self.tessellate(definition, cancel, work, progress) {
            Ok(mesh) => Ok(ImportedDisplay::Mesh(mesh)),
            Err(failure) => {
                if failure.code == GeometryErrorCode::Cancelled {
                    return Err(failure);
                }
                check_cancel(cancel)?;
                Ok(ImportedDisplay::Unavailable(failure))
            }
        }
    }

    fn reuse_display(
        &mut self,
        resident: &Resident,
        source: &SourceAsset,
        cancel: &AtomicBool,
        work: &mut GeometryWorkBudget,
        progress: &dyn Fn(String),
    ) -> Result<(ImportedDisplay, Option<Resident>), GeometryError> {
        check_cancel(cancel)?;
        if self.display_demand == SourceDisplayDemand::None || resident.display_requested {
            return Ok((ImportedDisplay::Reused, None));
        }
        let display = self.display(&resident.definition, cancel, work, progress)?;
        let replacement = shared_resident(Arc::clone(&resident.definition), source, &display);
        Ok((display, Some(replacement)))
    }
}
fn validate_provenance(definition: &Definition, source: &SourceAsset) -> Result<(), ProjectError> {
    let mut provenance = definition.provenance().clone();
    // Labels belong to the persistent source record, not a reopened path or the
    // STEP adapter's default label. All other provenance is derived again.
    provenance
        .source_name
        .clone_from(&source.record.provenance.source_name);
    if definition.id() != &source.record.definition_id || provenance != source.record.provenance {
        return Err(ProjectError::new(
            ProjectErrorCode::InvalidProject,
            "stored source identity/provenance disagrees with native admission",
        ));
    }
    Ok(())
}
fn imported(
    definition: &Definition,
    source: Arc<SourceAsset>,
    display: ImportedDisplay,
) -> Imported {
    Imported {
        definition_id: definition.id().clone(),
        provenance: source.record.provenance.clone(),
        source,
        bounds: definition.bounds_mm(),
        faces: definition.faces().to_vec(),
        display,
    }
}
fn resident(definition: Definition, source: &SourceAsset, display: &ImportedDisplay) -> Resident {
    shared_resident(Arc::new(definition), source, display)
}
fn shared_resident(
    definition: Arc<Definition>,
    source: &SourceAsset,
    display: &ImportedDisplay,
) -> Resident {
    let (vertices, triangles, mesh_bytes) = match display {
        ImportedDisplay::Mesh(mesh) => (mesh.vertex_count, mesh.triangle_count, mesh.total_bytes),
        ImportedDisplay::Unavailable(_) | ImportedDisplay::NotRequested => (0, 0, 0),
        ImportedDisplay::Reused => {
            unreachable!("reused captures keep their existing native resident")
        }
    };
    Resident {
        definition,
        record: source.record.clone(),
        vertices,
        triangles,
        mesh_bytes,
        display_requested: !matches!(display, ImportedDisplay::NotRequested),
    }
}
type ImportedParts = (Vec<(Imported, Vec<RigidPoseMm>)>, Vec<Resident>);
fn source_retention(
    retained_source_bytes: usize,
    definitions: &BTreeMap<DefinitionId, Resident>,
) -> Result<usize, GeometryError> {
    definitions
        .values()
        .try_fold(retained_source_bytes, |bytes, resident| {
            bytes
                .checked_add(resident.definition.retained_query_proof_bytes())
                .ok_or_else(|| {
                    error(
                        GeometryErrorCode::ResourceLimit,
                        "retained native allocation accounting overflow",
                    )
                })
        })
}

fn import(
    request: ImportRequest,
    definitions: &BTreeMap<DefinitionId, Resident>,
    cancel: &AtomicBool,
    work: &mut GeometryWorkBudget,
    progress: &dyn Fn(String),
    rejected: &mut dyn FnMut(spiling_contracts::display::EncodedMesh),
) -> Result<ImportedParts, JobError> {
    let ImportRequest {
        display,
        source,
        options,
        allowed_reuse: reuse,
        budget,
        retained_source_bytes,
    } = request;
    check_cancel(cancel)?;
    let growth =
        crate::resources::source_growth(source_retention(retained_source_bytes, definitions)?)?;
    let mut capacity = Capacity::new(definitions, budget, growth, display);
    let captured = {
        let _span = crate::performance::span("import_capture");
        source::capture(source, capacity.source_bytes, cancel)?
    };
    // A source that places one solid keeps its whole-source identity; each
    // solid of a multi-solid source is its own definition of the same bytes.
    if captured.mesh_format.is_some() {
        return import_mesh(
            captured,
            capacity,
            &options,
            (definitions, &reuse),
            cancel,
            work,
            ImportReports { progress, rejected },
        );
    }
    if options != ModelImportOptions::default() {
        return Err(error(
            GeometryErrorCode::UnsupportedGeometry,
            "STL units, source plates and mesh repair apply only to STL/3MF imports",
        )
        .into());
    }
    let bytes = Arc::new(captured.bytes);
    capacity.charge_source(&bytes)?;
    let (prepared, measurements) = {
        let _span = crate::performance::span("import_step_prepare");
        spiling_geometry::PreparedStepSource::new_metered(&bytes, capacity.source_bytes, cancel)?
    };
    let mut session = prepared.try_session(capacity.source_bytes, measurements);
    let digest = session.as_ref().map_or_else(
        || Sha256::digest(bytes.as_slice()).into(),
        spiling_geometry::StepImportSession::digest,
    );
    let bodies = prepared.bodies();
    if bodies.is_empty() {
        return Err(error(
            GeometryErrorCode::UnsupportedGeometry,
            "source places no MANIFOLD_SOLID_BREP; there is no solid to print",
        )
        .into());
    }
    let selects = bodies.len() > 1;
    let mut parts = Vec::with_capacity(bodies.len());
    let mut residents = Vec::new();
    for (index, body) in bodies.iter().enumerate() {
        check_cancel(cancel)?;
        let solid = selects.then(|| body.solid.clone());
        let id = DefinitionId::for_source(&digest, solid.as_ref());
        if reuse.contains(&id)
            && let Some(resident) = definitions.get(&id)
        {
            // Share the captured allocation, but preserve the first admitted
            // source's label and immutable record on an exact-byte reimport.
            let source = {
                let _span = crate::performance::span("import_step_asset_validate");
                Arc::new(SourceAsset::shared(resident.record.clone(), bytes.clone())?)
            };
            validate_provenance(&resident.definition, &source)?;
            let (display, replacement) =
                capacity.reuse_display(resident, &source, cancel, work, progress)?;
            residents.extend(replacement);
            parts.push((
                imported(&resident.definition, source, display),
                body.placements.clone(),
            ));
            continue;
        }
        progress("preparing_native_geometry".into());
        let definition = {
            let _span = crate::performance::span("import_step_solid");
            capacity.admit(
                &prepared,
                solid.as_ref(),
                cancel,
                session.as_mut(),
                index + 1 < bodies.len(),
            )?
        };
        let mut provenance = definition.provenance().clone();
        provenance.source_name = captured.label.clone();
        let source = {
            let _span = crate::performance::span("import_step_asset_validate");
            Arc::new(SourceAsset::shared(
                StoredDefinition {
                    definition_id: definition.id().clone(),
                    provenance,
                },
                bytes.clone(),
            )?)
        };
        let display = capacity.display(&definition, cancel, work, progress)?;
        let resident = resident(definition, &source, &display);
        parts.push((
            imported(&resident.definition, source, display),
            body.placements.clone(),
        ));
        residents.push(resident);
    }
    check_cancel(cancel)?;
    if let Some(session) = session {
        crate::performance::step_import(session.measurements(), bytes.len(), bodies.len());
    }
    Ok((parts, residents))
}
fn import_mesh(
    captured: source::Captured,
    mut capacity: Capacity,
    options: &ModelImportOptions,
    reuse: (&BTreeMap<DefinitionId, Resident>, &BTreeSet<DefinitionId>),
    cancel: &AtomicBool,
    work: &mut GeometryWorkBudget,
    reports: ImportReports<'_>,
) -> Result<ImportedParts, JobError> {
    let ImportReports { progress, rejected } = reports;
    use spiling_geometry::source::{HybridDefinition, SourceDefinition};
    progress("preparing_source_geometry".into());
    let decode_span = crate::performance::span("import_decode_normalize");
    let decoded = spiling_geometry::source::decode_container_report(
        &captured.bytes,
        &captured.label,
        captured
            .mesh_format
            .expect("mesh dispatch carries a selected decoder"),
        capacity.source_bytes,
        options,
        cancel,
    )
    .map_err(|failure| {
        let diagnostic = super::import_diagnostic::encode(
            failure.mesh.as_deref(),
            &captured.bytes,
            capacity.mesh,
            cancel,
        );
        if let Some(mesh) = diagnostic {
            rejected(mesh);
        }
        failure.error
    })?;
    drop(decode_span);
    let bytes = Arc::new(captured.bytes);
    capacity.charge_source(&bytes)?;
    let source_hash = SourceHash::from_digest(&Sha256::digest(bytes.as_slice()).into());
    let mut parts = Vec::new();
    let mut residents = Vec::new();
    for decoded in decoded {
        check_cancel(cancel)?;
        let encode_span = crate::performance::span("import_pack");
        let normalized = Arc::new(decoded.complex.encode()?);
        drop(encode_span);
        capacity.charge_source(&normalized)?;
        let provenance = SourceProvenance {
            findings: Vec::new(),
            source_hash: source_hash.clone(),
            source_name: captured.label.clone(),
            source_unit: decoded.source_unit,
            uncertainty_mm: None,
            source_solid: None,
            normalized: Some(NormalizedSource {
                hash: SourceHash::from_digest(&Sha256::digest(normalized.as_slice()).into()),
                format: decoded.format,
                selector: decoded.selector,
                object_name: bounded_text(&decoded.name, MAX_DISPLAY_LABEL_BYTES as usize),
                findings: decoded.findings,
            }),
        };
        let id = provenance.definition_id();
        if reuse.1.contains(&id)
            && let Some(resident) = reuse.0.get(&id)
        {
            let source = Arc::new(SourceAsset::with_normalized(
                resident.record.clone(),
                bytes.clone(),
                Some(normalized),
            )?);
            validate_provenance(&resident.definition, &source)?;
            let (display, replacement) =
                capacity.reuse_display(resident, &source, cancel, work, progress)?;
            residents.extend(replacement);
            parts.push((
                imported(&resident.definition, source, display),
                decoded.placements,
            ));
            continue;
        }
        if capacity.definitions == 0 || decoded.complex.faces.len() > capacity.faces as usize {
            return Err(error(
                GeometryErrorCode::ResourceLimit,
                "source definition/region capacity exceeded",
            )
            .into());
        }
        let definition = SourceDefinition::Hybrid(HybridDefinition::new(
            provenance.definition_id(),
            provenance.clone(),
            decoded.complex.bounds()?,
            decoded.complex,
        ));
        let definition = capacity.retain_definition(definition, cancel)?;
        let source = Arc::new(SourceAsset::with_normalized(
            StoredDefinition {
                definition_id: definition.id().clone(),
                provenance,
            },
            bytes.clone(),
            Some(normalized),
        )?);
        let display = {
            let _span = crate::performance::span("import_display");
            capacity.display(&definition, cancel, work, progress)?
        };
        let resident = resident(definition, &source, &display);
        parts.push((
            imported(&resident.definition, source, display),
            decoded.placements,
        ));
        residents.push(resident);
    }
    Ok((parts, residents))
}
fn import_surface_image(
    source: NativePath,
    canonical_budget: usize,
    cancel: &AtomicBool,
) -> Result<Arc<SurfaceImageAsset>, JobError> {
    let captured =
        source::capture(source, 1024 * 1024, cancel).map_err(super::project_geometry_error)?;
    let (record, bytes) = spiling_surface_fields::normalize(
        &captured.bytes,
        captured.label,
        canonical_budget,
        cancel,
    )?;
    check_cancel(cancel).map_err(super::project_geometry_error)?;
    SurfaceImageAsset::new(record, bytes)
        .map(Arc::new)
        .map_err(JobError::from)
}
pub(super) fn project_path(path: NativePath) -> Result<PathBuf, ProjectError> {
    path.to_os_string()
        .map(PathBuf::from)
        .map_err(|e| ProjectError::new(ProjectErrorCode::Io, e.message))
}
fn open(
    request: OpenRequest,
    definitions: &BTreeMap<DefinitionId, Resident>,
    cancel: &AtomicBool,
    work: &mut GeometryWorkBudget,
    progress: &dyn Fn(String),
) -> Result<Opened, JobError> {
    let _opening = crate::performance::span("open_prepare");
    crate::performance::mark("open_started");
    let OpenRequest {
        display,
        path,
        reuse_sources,
        read_only,
        recover_previous,
        existing,
        allowed_reuse,
        retained_source_bytes,
        retained_manufacturing_bytes,
        budget,
        retained_surface_image_bytes,
        retained_appearance_bytes,
        retained_material_bytes,
        analysis_field_budget,
    } = request;
    let path = project_path(path)?;
    // Old current/history allocations survive until ACK, even for identical IDs.
    // Enforce their remaining budget before the loader allocates incoming bytes.
    let source_budget =
        crate::resources::source_growth(source_retention(retained_source_bytes, definitions)?)?;
    let loading = crate::performance::span("open_storage");
    let loaded = storage::open_reusing(
        &path,
        read_only,
        recover_previous,
        cancel,
        existing,
        storage::LoadBudgets {
            analysis_bytes: analysis_field_budget,
            source_bytes: source_budget,
            material_bytes: spiling_core::materials::MAX_RETAINED_MATERIAL_BYTES
                .checked_sub(retained_material_bytes)
                .ok_or_else(|| {
                    ProjectError::new(
                        ProjectErrorCode::ResourceLimit,
                        "retained project material budget exceeded",
                    )
                })?,
            manufacturing_bytes: (MAX_MANUFACTURING_RETAINED_BYTES - retained_manufacturing_bytes)
                as usize,
            image_bytes: spiling_contracts::surface::MAX_SURFACE_IMAGE_RETAINED_BYTES
                .checked_sub(retained_surface_image_bytes)
                .ok_or_else(|| {
                    ProjectError::new(
                        ProjectErrorCode::ResourceLimit,
                        "retained surface image budget exceeded",
                    )
                })?,
            appearance_bytes: spiling_core::MAX_APPEARANCE_RETAINED_BYTES
                .checked_sub(retained_appearance_bytes)
                .ok_or_else(|| {
                    ProjectError::new(
                        ProjectErrorCode::ResourceLimit,
                        "retained appearance palette budget exceeded",
                    )
                })?,
        },
        &reuse_sources,
    )?;
    drop(loading);
    let mut capacity = Capacity::new(definitions, budget, source_budget, display);
    capacity
        .charged_sources
        .extend(reuse_sources.iter().flat_map(|source| {
            std::iter::once(Arc::as_ptr(&source.bytes))
                .chain(source.normalized.as_ref().map(Arc::as_ptr))
        }));
    for source in loaded.sources.values() {
        capacity.charge_source(&source.bytes)?;
        if let Some(bytes) = &source.normalized {
            capacity.charge_source(bytes)?;
        }
    }
    let manufacturing_assets: Vec<Arc<ManufacturingAsset>> = loaded
        .layouts
        .iter()
        .filter_map(|layout| layout.manufacturing_artifact.clone())
        .collect();
    let (native_result, replay_results) = std::thread::scope(|scope| {
        let replay_handle = (!manufacturing_assets.is_empty()).then(|| {
            scope.spawn(|| {
                let mut results = Vec::with_capacity(manufacturing_assets.len());
                for asset in &manufacturing_assets {
                    let _replay = crate::performance::span("open_replay");
                    let result = (|| -> Result<CompileVerification, JobError> {
                        let bundle = asset.validate()?;
                        let working_set = crate::resources::manufacturing_working_set()?;
                        let inspection =
                            spiling_manufacturing::working_set::scope(working_set, || {
                                spiling_manufacturing::inspect_decoded_bundle(
                                    &bundle,
                                    &asset.program,
                                    &asset.record.hash,
                                    VerificationOutput::ReportOnly,
                                    cancel,
                                )
                            })?;
                        let inspection =
                            assess_inspection(inspection, &bundle.provenance.occurrences, cancel)?;
                        Ok(CompileVerification::from_fresh_inspection(
                            &asset.bundle,
                            &asset.program,
                            inspection.report,
                            inspection.provenance,
                            bundle.provenance.occurrences.clone(),
                        ))
                    })();
                    let failed = result.is_err();
                    results.push(result);
                    if failed {
                        break;
                    }
                }
                results
            })
        });
        let native_result = (|| -> Result<_, JobError> {
            let mut pending = BTreeMap::new();
            let mut imports: Vec<Option<Imported>> =
                (0..loaded.sources.len()).map(|_| None).collect();
            // Group sources by source_hash in order of first appearance so all
            // solids belonging to the same STEP file share one PreparedStepSource
            // and StepImportSession instead of re-parsing the STEP file per solid.
            let mut group_hashes: Vec<&spiling_contracts::geometry::SourceHash> = Vec::new();
            let mut groups: Vec<Vec<(usize, &DefinitionId, &Arc<SourceAsset>)>> = Vec::new();
            for (idx, (id, source)) in loaded.sources.iter().enumerate() {
                if let Some(pos) = group_hashes
                    .iter()
                    .position(|hash| *hash == &source.record.provenance.source_hash)
                {
                    groups[pos].push((idx, id, source));
                } else {
                    group_hashes.push(&source.record.provenance.source_hash);
                    groups.push(vec![(idx, id, source)]);
                }
            }
            for group in groups {
                let mut remaining_step = group
                    .iter()
                    .filter(|(_, id, source)| {
                        !(allowed_reuse.contains(*id) && definitions.contains_key(*id))
                            && source.normalized.is_none()
                    })
                    .count();
                let mut prepared_step: Option<spiling_geometry::PreparedStepSource<'_>> = None;
                let mut step_session: Option<spiling_geometry::StepImportSession<'_, '_>> = None;
                for (idx, id, source) in group {
                    check_cancel(cancel)?;
                    if allowed_reuse.contains(id)
                        && let Some(resident) = definitions.get(id)
                    {
                        validate_provenance(&resident.definition, source)?;
                        validate_surface_targets(
                            &resident.definition,
                            &loaded.manifest.surface_overlays,
                        )?;
                        validate_analysis_targets(&resident.definition, &loaded, cancel)?;
                        let (display, replacement) =
                            capacity.reuse_display(resident, source, cancel, work, progress)?;
                        if let Some(replacement) = replacement {
                            pending.insert(id.clone(), replacement);
                        }
                        imports[idx] =
                            Some(imported(&resident.definition, source.clone(), display));
                    } else {
                        progress("preparing_native_geometry".into());
                        let native = crate::performance::span("open_native");
                        let definition = match &source.normalized {
                            Some(bytes) => capacity.retain_definition(
                                Definition::restore(
                                    source.record.provenance.clone(),
                                    bytes,
                                    cancel,
                                )?,
                                cancel,
                            )?,
                            None => {
                                remaining_step = remaining_step.saturating_sub(1);
                                let needs_prepare = prepared_step
                                    .as_ref()
                                    .is_none_or(|prepared| !prepared.matches_bytes(&source.bytes));
                                if needs_prepare {
                                    drop(step_session.take());
                                    drop(prepared_step.take());
                                    let (prepared, measurements) =
                                        spiling_geometry::PreparedStepSource::new_metered(
                                            &source.bytes,
                                            capacity.source_bytes,
                                            cancel,
                                        )?;
                                    prepared_step = Some(prepared);
                                    step_session = prepared_step
                                        .as_ref()
                                        .expect("source prepared above")
                                        .try_session(capacity.source_bytes, measurements);
                                }
                                capacity.admit(
                                    prepared_step.as_ref().expect("source prepared above"),
                                    source.record.provenance.source_solid.as_ref(),
                                    cancel,
                                    step_session.as_mut(),
                                    remaining_step > 0,
                                )?
                            }
                        };
                        validate_provenance(&definition, source)?;
                        validate_surface_targets(&definition, &loaded.manifest.surface_overlays)?;
                        validate_analysis_targets(&definition, &loaded, cancel)?;
                        drop(native);
                        let tessellation = (display == SourceDisplayDemand::Preview)
                            .then(|| crate::performance::span("open_tessellate"));
                        let display = capacity.display(&definition, cancel, work, progress)?;
                        drop(tessellation);
                        let resident = resident(definition, source, &display);
                        imports[idx] =
                            Some(imported(&resident.definition, source.clone(), display));
                        pending.insert(id.clone(), resident);
                    }
                }
                drop(step_session);
                drop(prepared_step);
            }
            let imports = imports
                .into_iter()
                .map(|item| item.expect("every loaded source produces an import"))
                .collect();
            Ok((imports, pending))
        })();
        let replay_results = match replay_handle {
            Some(handle) => handle.join().expect("open_replay worker thread"),
            None => Vec::new(),
        };
        (native_result, replay_results)
    });
    let (imports, pending) = native_result?;
    check_cancel(cancel)?;
    let project = Project::from_loaded(loaded)?;
    let mut receipts = Vec::with_capacity(replay_results.len());
    for receipt in replay_results {
        receipts.push(receipt?);
    }
    let project = crate::resources::observed_project(project);
    check_cancel(cancel)?;
    crate::performance::mark("open_prepared");
    Ok(Opened {
        project,
        imports,
        residents: pending,
        receipts,
    })
}
fn validate_analysis_targets(
    definition: &Definition,
    loaded: &storage::LoadedProject,
    cancel: &AtomicBool,
) -> Result<(), ProjectError> {
    for record in loaded.manifest.analysis.cases.iter().chain(
        loaded
            .analysis_results
            .values()
            .map(|asset| &asset.summary.case),
    ) {
        if &record.case.definition_id == definition.id()
            && record.case.patch_faces().any(|face_id| {
                !definition
                    .faces()
                    .iter()
                    .any(|face| &face.face_id == face_id)
            })
        {
            return Err(ProjectError::new(
                ProjectErrorCode::InvalidProject,
                "stored analysis patch is absent from the authoritative native source face table",
            ));
        }
        if &record.case.definition_id == definition.id() {
            for load in &record.case.loads {
                super::analysis::validate_contact(
                    definition.native().map_err(super::project_geometry_error)?,
                    load,
                    cancel,
                )?;
            }
            for fastener in &record.case.fasteners {
                super::analysis::validate_fastener(
                    definition.native().map_err(super::project_geometry_error)?,
                    fastener,
                    cancel,
                )?;
            }
        }
    }
    for asset in loaded.analysis_results.values() {
        if &asset.summary.case.case.definition_id == definition.id() {
            super::analysis::validate_mesh_profile(
                definition.native().map_err(super::project_geometry_error)?,
                &asset.summary.mesh_geometry,
                cancel,
            )?;
        }
    }
    Ok(())
}
fn validate_surface_targets(
    definition: &Definition,
    overlays: &SurfaceOverlays,
) -> Result<(), ProjectError> {
    for layer in &overlays.layers {
        let target = match &layer.scope {
            SurfaceScope::Definition { definition_id } => definition_id,
            SurfaceScope::Occurrence {
                expected_definition_id,
                ..
            } => expected_definition_id,
        };
        if target == definition.id()
            && !definition
                .faces()
                .iter()
                .any(|face| face.face_id == layer.face_id)
        {
            return Err(ProjectError::new(
                ProjectErrorCode::InvalidProject,
                "stored surface target is absent from the authoritative native source face table",
            ));
        }
    }
    Ok(())
}
fn save(
    mut snapshot: SaveSnapshot,
    existing: Option<Arc<Storage>>,
    target: Option<NativePath>,
    commit: crate::session::CommitToken,
    fault: Option<crate::ProjectFault>,
    retained_source_bytes: usize,
    cancel: &AtomicBool,
) -> Result<SaveReceipt, JobError> {
    snapshot.limit_source_growth(crate::resources::source_growth(retained_source_bytes)?)?;
    let target = target.map(project_path).transpose()?;
    let receipt = storage::save(snapshot, existing, target, cancel, |stage| {
        if matches!(stage, SaveStage::BeforeCommit) && !commit.begin_commit() {
            cancel.store(true, Ordering::Release);
            return;
        }
        if fault.as_ref().is_some_and(|fault| fault.matches(stage)) {
            std::process::exit(86);
        }
    })?;
    Ok(receipt)
}
fn section(
    session: SessionId,
    artifact: ArtifactId,
    revision: SceneRevision,
    plane: PlaneMm,
    occurrences: Vec<OccurrenceRecord>,
    definitions: &BTreeMap<DefinitionId, Resident>,
    cancel: &AtomicBool,
) -> Result<EncodedSection, GeometryError> {
    // Derive publication metadata and native-query input from the same raw
    // request. Re-normalizing the first result can change its f64 coefficients
    // and break the consumer's exact normalized-request identity.
    let mut builder = SectionChunkBuilder::new(session, artifact, revision, plane)?;
    let plane = plane.normalized()?;
    let mut work = GeometryWorkBudget::query();
    let source_limit = MAX_PREPARED_SECTION_SOURCE_BYTES;
    let mut sources = BTreeMap::<DefinitionId, (usize, Option<PreparedSectionSource<'_>>)>::new();
    for occurrence in &occurrences {
        sources
            .entry(occurrence.definition_id.clone())
            .or_insert((0, None))
            .0 += 1;
    }
    let mut prepared_bytes = 0usize;
    for occurrence in occurrences {
        check_cancel(cancel)?;
        let definition = definitions.get(&occurrence.definition_id).ok_or_else(|| {
            error(
                GeometryErrorCode::StaleRevision,
                "section definition was reclaimed",
            )
        })?;
        let (remaining_uses, source) = sources
            .get_mut(&occurrence.definition_id)
            .expect("section occurrence was counted");
        let loops = if matches!(definition.definition.as_ref(), Definition::Hybrid(_)) {
            let (loops, outcome) = definition.definition.section_placed_with_budget(
                occurrence.pose,
                plane,
                remaining_section_capacity(prepared_bytes, builder.retained_bytes())?,
                cancel,
            )?;
            prepared_bytes = prepared_bytes.saturating_add(outcome.allocated_bytes());
            loops
        } else {
            if source.is_none() {
                // Raw sections need native coefficient correspondence, not material
                // charts/vertex plans or their independent manufacturing admission.
                let prepared = spiling_geometry::prepare_section_source(
                    definition.definition.native()?,
                    (source_limit - prepared_bytes).min(
                        remaining_section_capacity(prepared_bytes, builder.retained_bytes())?
                            .checked_sub(MAX_PREPARED_SECTION_BYTES - source_limit)
                            .ok_or_else(|| {
                                error(
                                    GeometryErrorCode::ResourceLimit,
                                    "native section has no query headroom",
                                )
                            })?,
                    ),
                    cancel,
                    &mut work,
                )?;
                prepared_bytes = prepared_bytes
                    .checked_add(prepared.retained_bytes())
                    .filter(|bytes| *bytes <= source_limit)
                    .ok_or_else(|| {
                        error(
                            GeometryErrorCode::ResourceLimit,
                            "prepared native section sources exceed shared job capacity",
                        )
                    })?;
                *source = Some(prepared);
            }
            // Geometry owns the actual stored pose, plane pullback, metric error and
            // canonical world loops. Only immutable source preparation is reused;
            // sampled loops are consumed before another occurrence is queried.
            let native = source
                .as_ref()
                .expect("native section source was prepared")
                .section_placed_with_work(
                    occurrence.pose,
                    plane,
                    remaining_section_capacity(prepared_bytes, builder.retained_bytes())? as u32,
                    &mut work,
                    cancel,
                )?;
            native.into_loops()
        };
        let mut live_loop_bytes = loops
            .capacity()
            .saturating_mul(std::mem::size_of::<spiling_geometry::SectionLoopMm>())
            .saturating_add(
                loops
                    .iter()
                    .map(|boundary| {
                        boundary
                            .points_mm
                            .capacity()
                            .saturating_mul(std::mem::size_of::<[f64; 3]>())
                    })
                    .sum::<usize>(),
            );
        for boundary in loops {
            check_cancel(cancel)?;
            builder.set_retained_byte_limit(remaining_section_capacity(
                prepared_bytes,
                live_loop_bytes,
            )?)?;
            builder.push_loop(
                occurrence.occurrence_id,
                occurrence.definition_id.clone(),
                boundary.is_hole,
                &boundary.points_mm,
            )?;
            live_loop_bytes -= boundary
                .points_mm
                .capacity()
                .saturating_mul(std::mem::size_of::<[f64; 3]>());
        }
        *remaining_uses -= 1;
        if *remaining_uses == 0
            && let Some(source) = source.take()
        {
            prepared_bytes -= source.retained_bytes();
        }
    }
    check_cancel(cancel)?;
    builder.set_retained_byte_limit(remaining_section_capacity(prepared_bytes, 0)?)?;
    builder.finish()
}

fn remaining_section_capacity(prepared: usize, other_live: usize) -> Result<usize, GeometryError> {
    MAX_PREPARED_SECTION_BYTES
        .checked_sub(prepared)
        .and_then(|bytes| bytes.checked_sub(other_live))
        .ok_or_else(|| {
            error(
                GeometryErrorCode::ResourceLimit,
                "native section coexisting owned capacity exhausted",
            )
        })
}

/// The delivery package around a freshly verified program, carrying each
/// plate occurrence's coarse display mesh posed on the bed. `None` when the
/// printer takes a plain program.
fn package_asset(
    asset: &ManufacturingAsset,
    report: &spiling_contracts::manufacturing::VerificationReport,
    definitions: &BTreeMap<DefinitionId, Resident>,
    cancel: &AtomicBool,
) -> Result<Option<spiling_manufacturing::delivery::EncodedDeliveryPackage>, JobError> {
    let bundle = asset.decode().map_err(JobError::from)?;
    if spiling_manufacturing::delivery::package_format(&bundle.provenance.intent).is_none() {
        return Ok(None);
    }
    let mut objects = Vec::new();
    // A part without any display mesh is left out of the package's 3D model
    // (the program is the printer's authority) and named in its checks.
    let mut omitted = Vec::new();
    for occurrence in &bundle.provenance.occurrences {
        let resident = definitions.get(&occurrence.definition_id).ok_or_else(|| {
            JobError::from(GeometryError::new(
                GeometryErrorCode::StaleRevision,
                "packaged occurrence definition is not resident",
            ))
        })?;
        match posed_mesh(&resident.definition, occurrence, cancel) {
            Ok(object) => objects.push(object),
            Err(JobError::Geometry { error }) if error.code != GeometryErrorCode::Cancelled => {
                omitted.push((occurrence.occurrence_id.get(), error.message));
            }
            Err(error) => return Err(error),
        }
    }
    let result = spiling_manufacturing::ManufacturingResult::new(bundle, asset.program.clone())
        .map_err(JobError::from)?;
    let working_set = crate::resources::manufacturing_working_set()?;
    spiling_manufacturing::working_set::scope(working_set, || {
        spiling_manufacturing::delivery_package(
            &result,
            &asset.record.hash,
            report,
            &objects,
            cancel,
        )
    })
    .map_err(JobError::from)
    .map(|package| {
        package.map(|mut package| {
            if let Some((_, reason)) = omitted.first() {
                let ids: Vec<String> = omitted.iter().map(|(id, _)| id.to_string()).collect();
                let mut note = format!(
                    "3D model omits {} occurrence(s) without a display mesh ({}): {reason}",
                    omitted.len(),
                    ids.join(", ")
                );
                note = note.replace(|c: char| !(' '..='~').contains(&c), "?");
                note.truncate(256);
                package.info.checks.push(note);
            }
            package
        })
    })
}

/// One occurrence's coarse (0.2 mm) display tessellation in printer
/// coordinates: the stored pose applied to every reconstructed vertex.
fn posed_mesh(
    definition: &Definition,
    occurrence: &OccurrenceRecord,
    cancel: &AtomicBool,
) -> Result<spiling_manufacturing::delivery::PackageObject, JobError> {
    // Coarse display first (small package); the finest level last, since a
    // part's tessellation work can fit at one level and not another.
    let mut failure = None;
    let mut mesh = None;
    for profile in [
        DisplayProfile::MeshTolerantMm02V1,
        DisplayProfile::MeshTolerantMm1V1,
    ] {
        match definition.display(
            profile,
            cancel,
            spiling_contracts::display::MeshBudget::FROZEN,
            &mut GeometryWorkBudget::query(),
            &mut |_| {},
        ) {
            Ok(m) => {
                mesh = Some(m);
                break;
            }
            Err(e) if e.code == GeometryErrorCode::Cancelled => return Err(e.into()),
            Err(e) => failure = Some(e),
        }
    }
    let pose = occurrence.pose;
    let [x, y, z, w] = pose.rotation_xyzw;
    let rotate = |v: [f64; 3]| {
        // q * v * q^-1 for a unit quaternion.
        let t = [
            2.0 * (y * v[2] - z * v[1]),
            2.0 * (z * v[0] - x * v[2]),
            2.0 * (x * v[1] - y * v[0]),
        ];
        [
            v[0] + w * t[0] + (y * t[2] - z * t[1]),
            v[1] + w * t[1] + (z * t[0] - x * t[2]),
            v[2] + w * t[2] + (x * t[1] - y * t[0]),
        ]
    };
    let Some(mesh) = mesh else {
        // When coarse display chunks hit their candidate work budget (e.g. dense
        // STEP parts like Part 26), fall back to the already-admitted tolerant
        // model used by the slicer so Bambu Studio still receives a 3D model.
        let additional = crate::resources::source_growth(0)?;
        let (model, _) = definition
            .prepare_with_budget(
                spiling_geometry::tolerant::TolerantPolicy::default(),
                additional,
                cancel,
            )
            .map_err(|_| {
                let e = failure.expect("a display level was attempted");
                JobError::from(GeometryError::new(
                    e.code,
                    format!("no display mesh for the delivery package: {}", e.message),
                ))
            })?;
        let vertices = model
            .positions()
            .iter()
            .map(|&local| {
                let r = rotate(local);
                std::array::from_fn(|a| (r[a] + pose.translation_mm[a]) as f32)
            })
            .collect();
        let triangles = model.triangles().to_vec();
        return Ok(spiling_manufacturing::delivery::PackageObject {
            name: format!("occurrence {}", occurrence.occurrence_id.get()),
            vertices,
            triangles,
        });
    };
    let session = spiling_contracts::geometry::SessionId::new();
    let artifact = spiling_contracts::geometry::ArtifactId::new(1).expect("nonzero");
    let mut vertices = Vec::new();
    let mut triangles = Vec::new();
    for (index, chunk) in mesh.chunks.iter().enumerate() {
        let metadata = chunk
            .descriptor
            .clone()
            .into_metadata(session.clone(), artifact);
        let view = spiling_contracts::display::validate_mesh_chunk(
            &chunk.bytes,
            &metadata,
            &session,
            artifact,
            &occurrence.definition_id,
            index as u32,
        )
        .map_err(JobError::from)?;
        let base = u32::try_from(vertices.len()).map_err(|_| {
            JobError::from(GeometryError::new(
                GeometryErrorCode::ResourceLimit,
                "packaged mesh exceeds u32 vertices",
            ))
        })?;
        for p in view.positions.iter() {
            let local = std::array::from_fn(|a| view.local_origin_mm[a] + f64::from(p[a]));
            let r = rotate(local);
            vertices.push(std::array::from_fn(|a| {
                (r[a] + pose.translation_mm[a]) as f32
            }));
        }
        let indices: Vec<u32> = view.indices.iter().collect();
        for t in indices.as_chunks::<3>().0 {
            triangles.push([base + t[0], base + t[1], base + t[2]]);
        }
    }
    Ok(spiling_manufacturing::delivery::PackageObject {
        name: format!("occurrence {}", occurrence.occurrence_id.get()),
        vertices,
        triangles,
    })
}

fn inspect_asset(
    asset: &ManufacturingAsset,
    output: VerificationOutput,
    receipts: &[CompileVerification],
    cancel: &AtomicBool,
) -> Result<ManufacturingInspection, JobError> {
    if !output.motion() {
        for receipt in receipts {
            if let Some((inspection, occurrences)) =
                receipt.inspect_report(&asset.bundle, &asset.program, cancel)?
            {
                return assess_inspection(inspection, &occurrences, cancel);
            }
        }
    }
    let bundle = asset.decode().map_err(JobError::from)?;
    let result = spiling_manufacturing::ManufacturingResult::new(bundle, asset.program.clone())
        .map_err(JobError::from)?;
    let working_set = crate::resources::manufacturing_working_set()?;
    let inspection = spiling_manufacturing::working_set::scope(working_set, || {
        spiling_manufacturing::inspect_bundle(&result, &asset.record.hash, output, cancel)
    })
    .map_err(JobError::from)?;
    assess_inspection(inspection, &result.bundle.provenance.occurrences, cancel)
}

fn assess_inspection(
    mut inspection: ManufacturingInspection,
    occurrences: &[OccurrenceRecord],
    cancel: &AtomicBool,
) -> Result<ManufacturingInspection, JobError> {
    if let JobWorkflow::FixedDualMarlin { job } = &inspection.provenance.workflow {
        for face in &mut inspection.provenance.surface_color {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(ManufacturingError::new(
                    ManufacturingErrorCode::Cancelled,
                    "surface reassessment cancelled",
                )
                .into());
            }
            let construction = &job.surface_constructions[usize::from(face.construction_index)];
            if let Some(origin) = &construction.optical_origin {
                let mut exposure = [0.0; 2];
                for (i, material) in origin.materials.iter().enumerate() {
                    exposure[i] = face.exposed_height_by_tool_mm[usize::from(
                        job.tool_for_material(&material.loaded_material.id)
                            .map_err(JobError::from)?,
                    )];
                }
                let pose_matches = occurrences
                    .iter()
                    .find(|o| o.occurrence_id == construction.occurrence_id)
                    .is_some_and(|o| o.pose == origin.applied_pose);
                face.reference = Some(
                    spiling_appearance::optical::assess_construction(
                        origin,
                        &face.realized_patch,
                        exposure,
                        pose_matches,
                    )
                    .map_err(JobError::from)?,
                );
            }
        }
    }
    inspection.provenance.validate().map_err(JobError::from)?;
    Ok(inspection)
}

fn preflight(
    request: CompileRequest,
    residents: &BTreeMap<DefinitionId, Resident>,
    cancel: &AtomicBool,
) -> Result<PreflightReport, JobError> {
    let definitions = request
        .definition_ids
        .iter()
        .map(|id| {
            residents
                .get(id)
                .map(|resident| (id.clone(), resident.definition.clone()))
                .ok_or_else(|| {
                    ManufacturingError::new(
                        ManufacturingErrorCode::StaleRevision,
                        "manufacturing definition was reclaimed",
                    )
                })
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    Ok(spiling_manufacturing::preflight(
        &spiling_manufacturing::CompilerInput {
            project_id: &request.project_id,
            revision: request.revision,
            definitions: &definitions,
            stored_definitions: &request.stored_definitions,
            occurrences: &request.occurrences,
            intent: &request.intent,
            surface_overlays: &request.surface_overlays,
            process_document: &request.process_document,
            surface_images: &request.surface_images,
            working_set: crate::resources::manufacturing_working_set()?,
        },
        cancel,
    )?)
}

struct CompiledAsset {
    asset: Arc<ManufacturingAsset>,
    receipt: CompileVerification,
    inspection: Option<CapturedInspection>,
}

fn compile(
    request: &CompileRequest,
    residents: &BTreeMap<DefinitionId, Resident>,
    capture_motion: bool,
    cancel: &AtomicBool,
) -> Result<CompiledAsset, JobError> {
    let started = std::time::Instant::now();
    let CompileRequest {
        project_id,
        revision,
        definition_ids,
        stored_definitions,
        occurrences,
        intent,
        surface_overlays,
        process_document,
        surface_images,
        byte_budget,
    } = request;
    let definitions = definition_ids
        .iter()
        .map(|id| {
            residents
                .get(id)
                .map(|resident| (id.clone(), resident.definition.clone()))
                .ok_or_else(|| {
                    ManufacturingError::new(
                        ManufacturingErrorCode::StaleRevision,
                        "manufacturing definition was reclaimed",
                    )
                })
        })
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let spiling_manufacturing::CompiledArtifact {
        record,
        bundle,
        program,
        receipt,
        inspection,
    } = spiling_manufacturing::compile_artifact(
        spiling_manufacturing::CompilerInput {
            project_id,
            revision: *revision,
            definitions: &definitions,
            stored_definitions,
            occurrences,
            intent,
            surface_overlays,
            process_document,
            surface_images,
            working_set: crate::resources::manufacturing_working_set()?,
        },
        *byte_budget,
        capture_motion,
        cancel,
    )?;
    let encoded_at = std::time::Instant::now();
    let asset = ManufacturingAsset::sealed(record, bundle, program)
        .map_err(super::manufacturing::project_error)
        .map_err(JobError::from)?;
    if std::env::var_os("SPILING_TRACE_SLICE_PHASES").is_some() {
        eprintln!(
            "{}",
            serde_json::json!({
                "event": "slice_phase", "scope": "engine.compile",
                "phase": "asset_construction", "seconds": encoded_at.elapsed().as_secs_f64(),
                "total_seconds": started.elapsed().as_secs_f64(),
            })
        );
    }
    Ok(CompiledAsset {
        asset: Arc::new(asset),
        receipt,
        inspection,
    })
}

#[cfg(test)]
mod image_import_tests {
    use super::*;

    #[test]
    fn captured_canonical_budget_rejects_before_retained_asset_admission() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("budget.pgm");
        let canonical = b"P5\n2 2\n255\n\x00\x40\x80\xff";
        std::fs::write(&path, canonical).unwrap();
        let native = NativePath::from_os_str(path.as_os_str()).unwrap();
        let cancel = AtomicBool::new(false);
        // The canonical copy is separate from the bounded encoded-source
        // allocation, including when those bytes happen to be identical PGM.
        let rejected = import_surface_image(native.clone(), canonical.len() - 1, &cancel);
        assert!(
            matches!(rejected, Err(JobError::Project { error }) if error.code == ProjectErrorCode::ResourceLimit)
        );
        let admitted = import_surface_image(native, canonical.len(), &cancel).unwrap();
        assert_eq!(admitted.bytes().as_slice(), canonical);
        assert!(admitted.bytes().capacity() <= canonical.len());

        let mut png_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_bytes, 2, 2);
            encoder.set_color(png::ColorType::Grayscale);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&canonical[11..])
                .unwrap();
        }
        let path = directory.path().join("budget.png");
        std::fs::write(&path, png_bytes).unwrap();
        let native = NativePath::from_os_str(path.as_os_str()).unwrap();
        let rejected = import_surface_image(native.clone(), canonical.len() - 1, &cancel);
        assert!(
            matches!(rejected, Err(JobError::Project { error }) if error.code == ProjectErrorCode::ResourceLimit)
        );
        let admitted = import_surface_image(native, canonical.len(), &cancel).unwrap();
        assert_eq!(admitted.bytes().as_slice(), canonical);
        assert!(admitted.bytes().capacity() <= canonical.len());
    }
}

#[cfg(test)]
mod geometry_only_tests {
    use super::*;
    use spiling_geometry::{BoundsPolicy, GeometryWorkBudget};

    #[test]
    fn step_session_declines_at_prepared_source_boundary_without_changing_first_refusal() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/geometry/box-mm.step");
        let source = std::fs::read_to_string(path).unwrap().replace(
            "#10 = SHAPE_REPRESENTATION('', (#16), #11);",
            "#10 = SHAPE_REPRESENTATION('', (#16,#9500), #11);",
        );
        let end = source.rfind("ENDSEC;").unwrap();
        let source = format!(
            "{}#9500=MANIFOLD_SOLID_BREP('broken',#999999);\n{}",
            &source[..end],
            &source[end..]
        );
        let cancel = AtomicBool::new(false);
        let (prepared, measurements) = spiling_geometry::PreparedStepSource::new_metered(
            source.as_bytes(),
            usize::MAX,
            &cancel,
        )
        .unwrap();
        let malformed = SourceSolidId::parse("step:9500").unwrap();
        let expected = prepared
            .read_solid(Some(&malformed), &cancel, MAX_NATIVE_FACES, 0)
            .unwrap_err();
        assert_eq!(expected.code, GeometryErrorCode::InvalidGeometry);
        let mut capacity = Capacity::new(
            &BTreeMap::new(),
            MeshBudget {
                vertices: 0,
                triangles: 0,
                bytes: 0,
            },
            prepared.retained_bytes(),
            SourceDisplayDemand::None,
        );
        let mut session = prepared.try_session(capacity.source_bytes, measurements);
        assert!(session.is_none());
        let actual =
            match capacity.admit(&prepared, Some(&malformed), &cancel, session.as_mut(), true) {
                Ok(_) => panic!("malformed STEP solid admitted"),
                Err(error) => error,
            };
        assert_eq!(actual, expected);
    }

    #[test]
    fn headless_import_avoids_display_and_later_preview_reuses_the_source() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/geometry/through-hole.step");
        let cancel = AtomicBool::new(false);
        let mut work = GeometryWorkBudget::query();
        let (parts, residents) = import(
            ImportRequest {
                display: SourceDisplayDemand::None,
                options: ModelImportOptions::default(),
                source: NativePath::from_os_str(path.as_os_str()).unwrap(),
                allowed_reuse: BTreeSet::new(),
                retained_source_bytes: 0,
                budget: MeshBudget {
                    vertices: 0,
                    triangles: 0,
                    bytes: 0,
                },
            },
            &BTreeMap::new(),
            &cancel,
            &mut work,
            &|phase| assert!(!phase.contains("display")),
            &mut |_| {},
        )
        .unwrap();
        assert!(matches!(parts[0].0.display, ImportedDisplay::NotRequested));
        assert_eq!(work.consumed(), 0);
        let resident = &residents[0];
        assert_eq!(
            (resident.vertices, resident.triangles, resident.mesh_bytes),
            (0, 0, 0)
        );
        let base = resident
            .definition
            .prepare(Default::default(), &cancel)
            .unwrap();
        let mut capacity = Capacity::new(
            &BTreeMap::new(),
            MeshBudget::FROZEN,
            0,
            SourceDisplayDemand::Preview,
        );
        let (display, upgraded) = capacity
            .reuse_display(resident, &parts[0].0.source, &cancel, &mut work, &|_| {})
            .unwrap();
        assert!(matches!(display, ImportedDisplay::Mesh(_)));
        let upgraded = upgraded.unwrap();
        assert!(Arc::ptr_eq(&resident.definition, &upgraded.definition));
        assert!(Arc::ptr_eq(
            &base,
            &upgraded
                .definition
                .prepare(Default::default(), &cancel)
                .unwrap()
        ));
        assert!(upgraded.mesh_bytes > 0);
        let (display, replacement) = capacity
            .reuse_display(&upgraded, &parts[0].0.source, &cancel, &mut work, &|_| {})
            .unwrap();
        assert!(matches!(display, ImportedDisplay::Reused));
        assert!(replacement.is_none());
    }

    fn import_through_hole(budget: MeshBudget) -> ImportedDisplay {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/geometry/through-hole.step");
        let (mut parts, _) = import(
            ImportRequest {
                display: SourceDisplayDemand::Preview,
                options: ModelImportOptions::default(),
                source: NativePath::from_os_str(path.as_os_str()).unwrap(),
                allowed_reuse: BTreeSet::new(),
                retained_source_bytes: 0,
                budget,
            },
            &BTreeMap::new(),
            &AtomicBool::new(false),
            &mut GeometryWorkBudget::query(),
            &|_| {},
            &mut |_| {},
        )
        .unwrap();
        parts.pop().unwrap().0.display
    }

    #[test]
    fn display_selects_a_coarser_profile_when_the_fine_preview_does_not_fit() {
        let ImportedDisplay::Mesh(fine) = import_through_hole(MeshBudget::FROZEN) else {
            panic!("fine display")
        };
        assert!(
            fine.chunks
                .iter()
                .all(|c| c.descriptor.mesh_profile == DisplayProfile::MeshTolerantMm005V1)
        );
        // Remaining scene capacity one byte short of the fine preview.
        let ImportedDisplay::Mesh(coarse) = import_through_hole(MeshBudget {
            bytes: fine.total_bytes - 1,
            ..MeshBudget::FROZEN
        }) else {
            panic!("coarser display")
        };
        let profile = coarse.chunks[0].descriptor.mesh_profile;
        assert_ne!(profile, DisplayProfile::MeshTolerantMm005V1);
        assert!(
            coarse
                .chunks
                .iter()
                .all(|c| c.descriptor.mesh_profile == profile)
        );
        assert!(coarse.total_bytes < fine.total_bytes);
        assert_eq!(
            coarse.chunks[0].descriptor.face_count,
            fine.chunks[0].descriptor.face_count
        );
        // Nothing fits: the part is explicitly display-unavailable.
        let ImportedDisplay::Unavailable(error) = import_through_hole(MeshBudget {
            bytes: 152,
            ..MeshBudget::FROZEN
        }) else {
            panic!("unavailable")
        };
        assert_eq!(error.code, GeometryErrorCode::ResourceLimit);
        assert!(error.message.contains("coarsest"), "{}", error.message);
    }

    #[test]
    fn display_budget_refusal_preserves_native_queries_but_never_masks_cancellation() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/geometry/box-mm.step");
        let cancel = AtomicBool::new(false);
        let (mut parts, mut residents) = import(
            ImportRequest {
                display: SourceDisplayDemand::Preview,
                options: ModelImportOptions::default(),
                source: NativePath::from_os_str(path.as_os_str()).unwrap(),
                allowed_reuse: BTreeSet::new(),
                retained_source_bytes: 0,
                budget: MeshBudget {
                    vertices: 0,
                    triangles: 0,
                    bytes: 0,
                },
            },
            &BTreeMap::new(),
            &cancel,
            &mut GeometryWorkBudget::query(),
            &|_| {},
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((parts.len(), residents.len()), (1, 1));
        let (imported, placements) = parts.pop().unwrap();
        assert_eq!(placements, vec![RigidPoseMm::IDENTITY]);
        assert!(matches!(
            imported.display,
            ImportedDisplay::Unavailable(GeometryError {
                code: GeometryErrorCode::ResourceLimit,
                ..
            })
        ));
        let resident = residents.pop().unwrap();
        assert_eq!(resident.definition.faces().len(), 6);
        let mut work = GeometryWorkBudget::new(20_000_000);
        for (axis, expected_maximum) in [20.0, 10.0, 8.0].into_iter().enumerate() {
            let mut direction = [0.0; 3];
            direction[axis] = 1.0;
            let bounds = spiling_geometry::placed_bounds(
                resident.definition.native().unwrap(),
                RigidPoseMm::IDENTITY,
                direction,
                BoundsPolicy {
                    maximum_endpoint_uncertainty_mm: 1.0e-4,
                },
                &mut work,
                &cancel,
            )
            .unwrap();
            assert!(bounds.minimum[0] <= 0.0 && bounds.minimum[1] >= 0.0);
            assert!(bounds.maximum[0] <= expected_maximum && bounds.maximum[1] >= expected_maximum);
            assert!(bounds.achieved_uncertainty_mm <= 1.0e-4);
        }
        cancel.store(true, Ordering::Release);
        let mut capacity = Capacity::new(
            &BTreeMap::new(),
            MeshBudget {
                vertices: 0,
                triangles: 0,
                bytes: 0,
            },
            0,
            SourceDisplayDemand::Preview,
        );
        assert!(matches!(
            capacity.display(
                &resident.definition,
                &cancel,
                &mut GeometryWorkBudget::query(),
                &|_| {},
            ),
            Err(GeometryError {
                code: GeometryErrorCode::Cancelled,
                ..
            })
        ));
    }
}

#[cfg(test)]
mod source_admission_tests {
    use super::*;

    #[test]
    fn shared_sources_charge_once_but_recaptures_and_repeated_refusals_do_not_escape_admission() {
        let first = Arc::new(vec![1u8; 64]);
        let recapture = Arc::new(first.as_ref().clone());
        let mut capacity = Capacity::new(
            &BTreeMap::new(),
            MeshBudget {
                vertices: 0,
                triangles: 0,
                bytes: 0,
            },
            first.capacity(),
            SourceDisplayDemand::Preview,
        );
        capacity.charge_source(&first).unwrap();
        capacity.charge_source(&Arc::clone(&first)).unwrap();
        for _ in 0..2 {
            assert_eq!(
                capacity.charge_source(&recapture).unwrap_err().code,
                GeometryErrorCode::ResourceLimit
            );
        }
        assert_eq!(capacity.source_bytes, 0);
    }
}
